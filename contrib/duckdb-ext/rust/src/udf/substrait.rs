//! Validate the producer ExtendedExpression and lower it directly to L2S1.
use super::{LOOM_UDF_MAX_BYTES, LOOM_UDF_MAX_OPS};
use loom_runtime::{
    builder::{self, PlanBuilder},
    proto::r#type::I64,
    MAX_PLAN_BYTES,
};
use prost::Message;
use std::collections::HashMap;
use substrait_prost::{
    expression::{
        field_reference::{ReferenceType::DirectReference, RootType::RootReference},
        literal::LiteralType,
        reference_segment::ReferenceType::StructField,
        RexType,
    },
    expression_reference::ExprType,
    extensions::simple_extension_declaration::MappingType,
    function_argument::ArgType,
    r#type::{Kind, Nullability},
    Expression, ExtendedExpression, FunctionArgument, Type,
};

const ARITHMETIC: &str = "extension:io.substrait:functions_arithmetic";
const COMPARISON: &str = "extension:io.substrait:functions_comparison";

#[derive(Clone, Copy)]
enum ScalarOp {
    Add,
    Subtract,
    Multiply,
    Least,
    Greatest,
}

// Resolve anchors locally. URNs are identifiers, never locations to fetch.
fn functions(program: &ExtendedExpression) -> Option<HashMap<u32, ScalarOp>> {
    let mut libraries = HashMap::new();
    for ext in &program.extension_urns {
        let name = ext.urn.as_str();
        if !matches!(name, ARITHMETIC | COMPARISON)
            || libraries.insert(ext.extension_urn_anchor, name).is_some()
        {
            return None;
        }
    }
    let mut functions = HashMap::new();
    for decl in &program.extensions {
        let MappingType::ExtensionFunction(f) = decl.mapping_type.as_ref()? else {
            return None;
        };
        let library = *libraries.get(&f.extension_urn_reference)?;
        let op = match (library, f.name.as_str()) {
            (ARITHMETIC, "add:i64_i64") => ScalarOp::Add,
            (ARITHMETIC, "subtract:i64_i64") => ScalarOp::Subtract,
            (ARITHMETIC, "multiply:i64_i64") => ScalarOp::Multiply,
            (COMPARISON, "least:any") => ScalarOp::Least,
            (COMPARISON, "greatest:any") => ScalarOp::Greatest,
            _ => return None,
        };
        if functions.insert(f.function_anchor, op).is_some() {
            return None;
        }
    }
    Some(functions)
}

fn nullable_i64(ty: &Type) -> bool {
    matches!(&ty.kind, Some(Kind::I64(t)) if t.type_variation_reference == 0
        && t.nullability == Nullability::Nullable as i32)
}

fn value(arg: &FunctionArgument) -> Option<&Expression> {
    match arg.arg_type.as_ref()? {
        ArgType::Value(expr) => Some(expr),
        _ => None,
    }
}

fn required_i64() -> Type {
    Type {
        kind: Some(Kind::I64(I64 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn call_expr(
    builder: &mut PlanBuilder,
    op: ScalarOp,
    left: Expression,
    right: Expression,
    ty: Type,
) -> Expression {
    let operand = match &ty.kind {
        Some(Kind::Fp32(_)) => "fp32",
        Some(Kind::Fp64(_)) => "fp64",
        _ => "i64",
    };
    let (library, signature) = match op {
        ScalarOp::Add => ("arithmetic", format!("add:{operand}_{operand}")),
        ScalarOp::Subtract => ("arithmetic", format!("subtract:{operand}_{operand}")),
        ScalarOp::Multiply => ("arithmetic", format!("multiply:{operand}_{operand}")),
        ScalarOp::Least => ("comparison", "least:any".to_owned()),
        ScalarOp::Greatest => ("comparison", "greatest:any".to_owned()),
    };
    builder.function(library, &signature, vec![left, right], ty)
}

// Only the DuckDB adapter's private expression bridge reaches this code.
// Input ordinals, signatures and literals must agree with the SQL declaration.
#[cfg(feature = "jit")]
pub(super) fn from_duckdb(bytes: &[u8], arity: usize, float_bits: u8) -> Option<Vec<u8>> {
    use crate::audit::{Expr, ExprOp};
    use substrait_prost::r#type::{Fp32, Fp64};
    if !(1..=super::LOOM_UDF_MAX_ARGS).contains(&arity) {
        return None;
    }
    let nullability = Nullability::Required as i32;
    let (name, output) = match float_bits {
        0 => ("BIGINT", required_i64()),
        32 => (
            "FLOAT",
            Type {
                kind: Some(Kind::Fp32(Fp32 {
                    nullability,
                    ..Default::default()
                })),
            },
        ),
        64 => (
            "DOUBLE",
            Type {
                kind: Some(Kind::Fp64(Fp64 {
                    nullability,
                    ..Default::default()
                })),
            },
        ),
        _ => return None,
    };
    fn literal(ty: &str, value: &str) -> Option<LiteralType> {
        match ty {
            "BIGINT" => Some(LiteralType::I64(value.parse().ok()?)),
            "FLOAT" => {
                let n = value.parse::<f32>().ok()?;
                n.is_finite().then_some(LiteralType::Fp32(n))
            }
            "DOUBLE" => {
                let n = value.parse::<f64>().ok()?;
                n.is_finite().then_some(LiteralType::Fp64(n))
            }
            _ => None,
        }
    }
    fn predicate(
        e: &Expr,
        builder: &mut PlanBuilder,
        calls: &mut usize,
        arity: usize,
        output: &Type,
    ) -> Option<Expression> {
        let ExprOp::Call { name, ty, args } = &e.0 else {
            return None;
        };
        if ty != "BOOLEAN" || args.len() < 2 {
            return None;
        }
        // DuckDB flattens AND/OR. Charge each binary operation before descending.
        *calls += args.len() - 1;
        if *calls > LOOM_UDF_MAX_OPS {
            return None;
        }
        let boolean = Type {
            kind: Some(Kind::Bool(substrait_prost::r#type::Boolean {
                nullability: Nullability::Required as i32,
                ..Default::default()
            })),
        };
        if matches!(name.as_str(), "and" | "or") {
            let signature = if name == "and" { "and:bool" } else { "or:bool" };
            let mut result = predicate(&args[0], builder, calls, arity, output)?;
            for next in &args[1..] {
                let rhs = predicate(next, builder, calls, arity, output)?;
                result = builder.function("boolean", signature, vec![result, rhs], boolean.clone());
            }
            return Some(result);
        }
        let [left, right] = args.as_slice() else {
            return None;
        };
        let signature = match name.as_str() {
            "equal" => "equal:any_any",
            "not_equal" => "not_equal:any_any",
            "lt" => "lt:any_any",
            "lte" => "lte:any_any",
            "gt" => "gt:any_any",
            "gte" => "gte:any_any",
            _ => return None,
        };
        let (left, a) = visit(left, builder, calls, arity, "BIGINT", output)?;
        let (right, b) = visit(right, builder, calls, arity, "BIGINT", output)?;
        (a || b).then(|| builder.function("comparison", signature, vec![left, right], boolean))
    }
    fn visit(
        e: &Expr,
        builder: &mut PlanBuilder,
        calls: &mut usize,
        arity: usize,
        dtype: &str,
        output: &Type,
    ) -> Option<(Expression, bool)> {
        match &e.0 {
            ExprOp::Col { index } if *index < arity => Some((builder::field(*index), true)),
            ExprOp::Lit { ty, value } if ty == dtype => {
                Some((builder::literal(literal(ty, value)?), false))
            }
            ExprOp::Call { name, ty, args } if ty == dtype && *calls < LOOM_UDF_MAX_OPS => {
                if name == "if_then" && dtype == "BIGINT" {
                    let (fallback, pairs) = args.split_last()?;
                    if pairs.is_empty() || pairs.len() % 2 != 0 {
                        return None;
                    }
                    *calls += 1;
                    let mut arms = Vec::new();
                    for pair in pairs.chunks_exact(2) {
                        let test = predicate(&pair[0], builder, calls, arity, output)?;
                        let (value, _) = visit(&pair[1], builder, calls, arity, dtype, output)?;
                        arms.push((test, value));
                    }
                    let (fallback, _) = visit(fallback, builder, calls, arity, dtype, output)?;
                    return Some((builder::if_then(arms, fallback), true));
                }
                let op = match name.as_str() {
                    "+" => ScalarOp::Add,
                    "-" => ScalarOp::Subtract,
                    "*" => ScalarOp::Multiply,
                    "least" => ScalarOp::Least,
                    "greatest" => ScalarOp::Greatest,
                    _ => return None,
                };
                *calls += 1;
                let [left, right] = args.as_slice() else {
                    return None;
                };
                let (left, a) = visit(left, builder, calls, arity, dtype, output)?;
                let (right, b) = visit(right, builder, calls, arity, dtype, output)?;
                (a || b)
                    .then(|| call_expr(builder, op, left, right, output.clone()))
                    .map(|e| (e, true))
            }
            _ => None,
        }
    }
    let mut builder = PlanBuilder::new();
    let root = serde_json::from_slice(bytes).ok()?;
    let (expression, depends) = visit(&root, &mut builder, &mut 0, arity, name, &output)?;
    if !depends {
        return None;
    }
    finish(
        builder,
        expression,
        (0..arity).map(|i| format!("arg{i}")).collect(),
        output,
        literal(name, "0")?,
        vec!["result".into()],
    )
}

fn normalize_expression(
    expression: &Expression,
    functions: &HashMap<u32, ScalarOp>,
    builder: &mut PlanBuilder,
    operations: &mut usize,
    depth: usize,
) -> Option<(Expression, bool)> {
    match expression.rex_type.as_ref()? {
        RexType::Selection(field) if matches!(field.root_type, Some(RootReference(_))) => {
            let DirectReference(segment) = field.reference_type.as_ref()? else {
                return None;
            };
            let StructField(s) = segment.reference_type.as_ref()? else {
                return None;
            };
            (s.field == 0 && s.child.is_none()).then_some((builder::field(0), true))
        }
        RexType::Literal(literal) if literal.type_variation_reference == 0 => {
            let LiteralType::I64(value) = literal.literal_type.as_ref()? else {
                return None;
            };
            Some((builder::literal(LiteralType::I64(*value)), false))
        }
        RexType::ScalarFunction(call) if depth < LOOM_UDF_MAX_OPS => {
            let op = *functions.get(&call.function_reference)?;
            let [left, right] = call.arguments.as_slice() else {
                return None;
            };
            let options_ok = match op {
                ScalarOp::Least | ScalarOp::Greatest => call.options.is_empty(),
                _ => matches!(call.options.as_slice(), [opt] if opt.name == "overflow"
                    && opt.preference == ["ERROR"]),
            };
            if !options_ok || !nullable_i64(call.output_type.as_ref()?) {
                return None;
            }
            let (left, left_depends) =
                normalize_expression(value(left)?, functions, builder, operations, depth + 1)?;
            let (right, right_depends) =
                normalize_expression(value(right)?, functions, builder, operations, depth + 1)?;
            if !left_depends && !right_depends {
                return None;
            }
            *operations += 1;
            if *operations > LOOM_UDF_MAX_OPS {
                return None;
            }
            Some((call_expr(builder, op, left, right, required_i64()), true))
        }
        _ => None,
    }
}

pub(super) fn normalize(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() > LOOM_UDF_MAX_BYTES {
        return None;
    }
    let program = ExtendedExpression::decode(bytes).ok()?;
    let version = program.version.as_ref()?;
    // Prost discards unknown fields. Require minimal wire size for this
    // subset, allowing different protobuf field orders across producers.
    if program.encoded_len() != bytes.len()
        || (
            version.major_number,
            version.minor_number,
            version.patch_number,
        ) != (0, 110, 0)
        || !version.git_hash.is_empty()
        || program.advanced_extensions.is_some()
        || !program.expected_type_urls.is_empty()
        || !program.detached_expressions.is_empty()
        || !program.detached_rels.is_empty()
    {
        return None;
    }
    let schema = program.base_schema.as_ref()?;
    let row = schema.r#struct.as_ref()?;
    let [input] = row.types.as_slice() else {
        return None;
    };
    let [projection] = program.referred_expr.as_slice() else {
        return None;
    };
    if schema.names.len() != 1
        || row.type_variation_reference != 0
        || row.nullability != Nullability::Required as i32
        || !nullable_i64(input)
        || projection.output_names.len() != 1
    {
        return None;
    }
    let ExprType::Expression(root) = projection.expr_type.as_ref()? else {
        return None;
    };
    let functions = functions(&program)?;
    let mut builder = PlanBuilder::new();
    let mut operations = 0;
    let (expression, depends_on_input) =
        normalize_expression(root, &functions, &mut builder, &mut operations, 0)?;
    if !depends_on_input {
        return None;
    }
    finish(
        builder,
        expression,
        schema.names.clone(),
        required_i64(),
        LiteralType::I64(0),
        projection.output_names.clone(),
    )
}

fn finish(
    builder: PlanBuilder,
    expression: Expression,
    inputs: Vec<String>,
    ty: Type,
    zero: LiteralType,
    outputs: Vec<String>,
) -> Option<Vec<u8>> {
    let n = inputs.len();
    let schema = builder::schema(inputs, vec![ty; n]);
    let values = builder::values(schema, vec![vec![builder::literal(zero); n]]);
    let project = builder::project(values, vec![expression]).ok()?;
    let plan = builder.root(project, outputs);
    let bytes = plan.encode_to_vec();
    (bytes.len() <= MAX_PLAN_BYTES).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use substrait_prost::{
        expression::ScalarFunction, extensions::simple_extension_declaration::ExtensionFunction,
        plan_rel, read_rel::ReadType, rel::RelType, Plan,
    };

    const CLIP: &[u8] = include_bytes!("../../../../../assets/udf/clip.substrait");

    fn fixture() -> ExtendedExpression {
        ExtendedExpression::decode(CLIP).unwrap()
    }

    fn declaration(p: &mut ExtendedExpression, i: usize) -> &mut ExtensionFunction {
        match p.extensions[i].mapping_type.as_mut().unwrap() {
            MappingType::ExtensionFunction(f) => f,
            _ => unreachable!(),
        }
    }

    // Follow the first argument of the clip fixture down to a given node.
    fn node(p: &mut ExtendedExpression, depth: usize) -> &mut RexType {
        let Some(ExprType::Expression(mut_expr)) = &mut p.referred_expr[0].expr_type else {
            unreachable!()
        };
        let mut expr = mut_expr;
        for _ in 0..depth {
            let Some(RexType::ScalarFunction(f)) = &mut expr.rex_type else {
                unreachable!()
            };
            let Some(ArgType::Value(arg)) = &mut f.arguments[0].arg_type else {
                unreachable!()
            };
            expr = arg;
        }
        expr.rex_type.as_mut().unwrap()
    }

    fn call(p: &mut ExtendedExpression, depth: usize) -> &mut ScalarFunction {
        match node(p, depth) {
            RexType::ScalarFunction(f) => f,
            _ => unreachable!(),
        }
    }

    fn normalized_projection(bytes: &[u8]) -> (Plan, Expression) {
        let normalized = normalize(bytes).unwrap();
        let plan = Plan::decode(normalized.as_slice()).unwrap();
        let [relation] = plan.relations.as_slice() else {
            panic!("expected one root")
        };
        let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
            panic!("expected root")
        };
        let Some(RelType::Project(project)) = &root.input.as_ref().unwrap().rel_type else {
            panic!("expected projection")
        };
        let expression = project.expressions[0].clone();
        (plan, expression)
    }

    fn normalized_call(expression: &Expression, depth: usize) -> &ScalarFunction {
        let mut expression = expression;
        for _ in 0..depth {
            let Some(RexType::ScalarFunction(call)) = &expression.rex_type else {
                panic!("expected scalar call")
            };
            let Some(ArgType::Value(arg)) = &call.arguments[0].arg_type else {
                panic!("expected value argument")
            };
            expression = arg;
        }
        match &expression.rex_type {
            Some(RexType::ScalarFunction(call)) => call,
            _ => panic!("expected scalar call"),
        }
    }

    fn function_name<'a>(plan: &'a Plan, call: &ScalarFunction) -> &'a str {
        plan.extensions
            .iter()
            .find_map(|declaration| match declaration.mapping_type.as_ref() {
                Some(MappingType::ExtensionFunction(function))
                    if function.function_anchor == call.function_reference =>
                {
                    Some(function.name.as_str())
                }
                _ => None,
            })
            .unwrap()
    }

    fn rejects(change: impl FnOnce(&mut ExtendedExpression)) {
        let mut p = fixture();
        change(&mut p);
        assert!(normalize(&p.encode_to_vec()).is_none());
    }

    #[test]
    fn clip_and_double_normalize_checked_l2s1_calls() {
        let double = include_bytes!("../../../../../assets/udf/double.substrait");
        let (plan, root) = normalized_projection(double);
        let multiply = normalized_call(&root, 0);
        assert_eq!(function_name(&plan, multiply), "multiply:i64_i64");
        let Some(ArgType::Value(multiplier)) = &multiply.arguments[1].arg_type else {
            panic!("expected literal multiplier")
        };
        assert!(matches!(
            multiplier.rex_type,
            Some(RexType::Literal(substrait_prost::expression::Literal {
                literal_type: Some(LiteralType::I64(2)),
                ..
            }))
        ));

        let (plan, root) = normalized_projection(CLIP);
        for (depth, name) in [
            "least:any",
            "greatest:any",
            "add:i64_i64",
            "multiply:i64_i64",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(function_name(&plan, normalized_call(&root, depth)), name);
        }
    }

    #[test]
    fn normalized_plan_is_a_required_bigint_project_over_placeholder_values() {
        let bytes = normalize(CLIP).unwrap();
        assert!(bytes.len() <= MAX_PLAN_BYTES);
        let plan = Plan::decode(bytes.as_slice()).unwrap();
        let [relation] = plan.relations.as_slice() else {
            panic!("expected one root")
        };
        let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
            panic!("expected root")
        };
        let Some(RelType::Project(project)) = &root.input.as_ref().unwrap().rel_type else {
            panic!("expected projection")
        };
        let Some(RelType::Read(read)) = &project.input.as_ref().unwrap().rel_type else {
            panic!("expected VALUES")
        };
        let Some(ReadType::VirtualTable(table)) = &read.read_type else {
            panic!("expected VirtualTable")
        };
        assert_eq!(table.expressions.len(), 1);
        assert_eq!(table.expressions[0].fields.len(), 1);
        assert!(matches!(
            table.expressions[0].fields[0].rex_type,
            Some(RexType::Literal(_))
        ));
        assert_eq!(
            read.base_schema
                .as_ref()
                .unwrap()
                .r#struct
                .as_ref()
                .unwrap()
                .types,
            [required_i64()]
        );
        assert_eq!(bytes, normalize(CLIP).unwrap());
    }

    #[cfg(feature = "jit")]
    #[test]
    fn jit_handle_executes_normalized_plan_with_host_bigint_values() {
        use crate::udf::{loom_udf_jit_close, loom_udf_jit_load, loom_udf_jit_run};

        let double = include_bytes!("../../../../../assets/udf/double.substrait");
        let handle = unsafe { loom_udf_jit_load(double.as_ptr(), double.len()) };
        assert!(!handle.is_null());
        let input = [0, 1, -2, i64::MIN / 2];
        let mut output = [0; 4];
        assert_eq!(
            unsafe { loom_udf_jit_run(handle, input.as_ptr(), output.as_mut_ptr(), input.len()) },
            0
        );
        assert_eq!(output, [0, 2, -4, i64::MIN]);
        assert_eq!(
            unsafe { loom_udf_jit_run(handle, &i64::MAX, &mut output[0], 1) },
            1
        );
        unsafe { loom_udf_jit_close(handle) };
    }

    #[test]
    fn boundary_rejects_decoder_artifacts_and_oversized_protobufs() {
        assert!(normalize(CLIP).is_some());
        assert!(normalize(b"L2IR\x01\x00").is_none());
        assert!(normalize(include_bytes!("../../../../../assets/quickstart.substrait")).is_none());
        let mut p = fixture();
        p.version.as_mut().unwrap().producer = "x".repeat(LOOM_UDF_MAX_BYTES);
        assert!(normalize(&p.encode_to_vec()).is_none());
    }

    #[test]
    fn resolve_local_anchors_and_preserve_operand_order() {
        let normalized = normalize(CLIP).unwrap();
        let mut p = fixture();
        p.extensions.reverse();
        p.extension_urns.reverse();
        declaration(&mut p, 0).function_anchor = 0;
        call(&mut p, 0).function_reference = 0;
        assert_eq!(normalized, normalize(&p.encode_to_vec()).unwrap());

        // Vary both the opcode and argument order. No clip-specific dispatch.
        declaration(&mut p, 2).name = "subtract:i64_i64".into();
        call(&mut p, 2).arguments.reverse();
        let (plan, root) = normalized_projection(&p.encode_to_vec());
        let subtract = normalized_call(&root, 2);
        assert_eq!(function_name(&plan, subtract), "subtract:i64_i64");
        let Some(ArgType::Value(left)) = &subtract.arguments[0].arg_type else {
            panic!("expected left literal")
        };
        assert!(matches!(
            left.rex_type,
            Some(RexType::Literal(substrait_prost::expression::Literal {
                literal_type: Some(LiteralType::I64(7)),
                ..
            }))
        ));
    }

    #[test]
    fn reject_unknown_fields_versions_and_untrusted_bindings() {
        for n in 0..CLIP.len() {
            assert!(normalize(&CLIP[..n]).is_none());
        }
        // Unknown protobuf field 100, varint 1.
        assert!(normalize(&[CLIP, &[0xa0, 0x06, 1]].concat()).is_none());
        rejects(|p| p.version.as_mut().unwrap().minor_number += 1);
        rejects(|p| p.advanced_extensions = Some(Default::default()));
        rejects(|p| p.detached_expressions.push(Default::default()));
        rejects(|p| p.referred_expr.push(p.referred_expr[0].clone()));
        rejects(|p| p.extension_urns[0].urn = "extension:other:functions_arithmetic".into());
        rejects(|p| p.extension_urns.push(p.extension_urns[0].clone()));
        rejects(|p| p.extensions.push(p.extensions[0].clone()));
        rejects(|p| declaration(p, 0).extension_urn_reference = 2);
        rejects(|p| declaration(p, 3).name = "least_skip_null:any".into());
        rejects(|p| call(p, 0).function_reference = 999);
    }

    #[test]
    fn reject_incompatible_types_arguments_and_overflow_options() {
        rejects(|p| {
            p.base_schema
                .as_mut()
                .unwrap()
                .r#struct
                .as_mut()
                .unwrap()
                .types
                .clear()
        });
        rejects(|p| call(p, 1).output_type = None);
        rejects(|p| call(p, 0).arguments.truncate(1));
        rejects(|p| call(p, 0).options.push(Default::default()));
        rejects(|p| call(p, 3).options.clear());
        rejects(|p| call(p, 2).options[0].preference[0] = "SILENT".into());
        rejects(|p| call(p, 2).options[0].preference.push("SATURATE".into()));
        rejects(|p| {
            let RexType::Selection(s) = node(p, 4) else {
                unreachable!()
            };
            let Some(DirectReference(r)) = &mut s.reference_type else {
                unreachable!()
            };
            let Some(StructField(f)) = &mut r.reference_type else {
                unreachable!()
            };
            f.field = 1;
        });
        rejects(|p| {
            let f = call(p, 3);
            f.arguments[0] = f.arguments[1].clone();
        });
    }

    #[test]
    fn enforce_depth_limit_before_emitting_l2s1_calls() {
        let mut p = fixture();
        let template = call(&mut p, 0).clone();
        for count in 5..=LOOM_UDF_MAX_OPS + 1 {
            let mut layer = template.clone();
            let Some(ArgType::Value(arg)) = &mut layer.arguments[0].arg_type else {
                unreachable!()
            };
            std::mem::swap(node(&mut p, 0), arg.rex_type.as_mut().unwrap());
            *node(&mut p, 0) = RexType::ScalarFunction(layer);
            let bytes = p.encode_to_vec();
            assert!(bytes.len() < LOOM_UDF_MAX_BYTES);
            assert_eq!(normalize(&bytes).is_some(), count <= LOOM_UDF_MAX_OPS);
        }
    }

    #[cfg(feature = "jit")]
    #[test]
    fn duckdb_arguments_and_expression_budget_are_checked_again_at_the_bridge() {
        use serde_json::json;
        let x = json!({"op":"col","index":0});
        let one = json!({"op":"lit","ty":"BIGINT","value":"1"});
        let add = |a, b| json!({"op":"call","ty":"BIGINT","name":"+","args":[a,b]});
        let lower = |e: serde_json::Value| from_duckdb(&serde_json::to_vec(&e).unwrap(), 1, 0);
        for bad in [
            json!({"op":"col","index":1}),
            json!({"op":"col","index":0,"extra":true}),
            json!({"op":"call","ty":"BIGINT","name":"/","args":[x,one]}),
            add(one.clone(), one.clone()),
            add(
                x.clone(),
                json!({"op":"lit","ty":"BIGINT","value":"9223372036854775808"}),
            ),
        ] {
            assert!(lower(bad).is_none());
        }
        let mut tree = x.clone();
        for _ in 0..4 {
            tree = add(tree.clone(), tree);
        }
        let at_limit = add(tree, one.clone());
        let plan = lower(at_limit.clone()).unwrap();
        assert!(loom_runtime::Program::load(&plan).is_ok());
        assert!(lower(add(at_limit, one)).is_none());
    }

    #[cfg(feature = "jit")]
    #[test]
    fn duckdb_case_checks_all_arms_and_requires_boolean_grant() {
        use loom_runtime::{HostPolicy, ScalarProgram};
        use serde_json::json;
        let x = json!({"op":"col","index":0});
        let one = json!({"op":"lit","ty":"BIGINT","value":"1"});
        let eq = json!({"op":"call","name":"equal","ty":"BOOLEAN","args":[x,one]});
        let both = json!({"op":"call","name":"and","ty":"BOOLEAN","args":[eq,eq]});
        let lower = |args: serde_json::Value| {
            let tree = json!({"op":"call","name":"if_then","ty":"BIGINT","args":args});
            from_duckdb(&serde_json::to_vec(&tree).unwrap(), 1, 0)
        };
        for invalid in [
            json!([one]),
            json!([eq, one]),
            json!([x, one, x]),
            json!([eq, one, eq]),
            json!([eq,one,eq,{"op":"col","index":1},x]),
        ] {
            assert!(lower(invalid).is_none());
        }
        let plan = lower(json!([both, x, one])).unwrap();
        let deny = HostPolicy::only(&["arithmetic", "compare"]).unwrap();
        assert!(ScalarProgram::load_authorized(&plan, &deny).is_err());
        let allow = HostPolicy::only(&["arithmetic", "compare", "boolean"]).unwrap();
        ScalarProgram::load_authorized(&plan, &allow).unwrap();
    }

    #[test]
    fn enforce_total_op_count_on_a_shallow_tree() {
        let mut p = fixture();
        // Duplicate both subtrees per level, yielding 9, then 19 operations.
        for n in [9, 19] {
            let mut layer = call(&mut p, 0).clone();
            let Some(ExprType::Expression(root)) = &mut p.referred_expr[0].expr_type else {
                unreachable!()
            };
            for arg in &mut layer.arguments {
                arg.arg_type = Some(ArgType::Value(root.clone()));
            }
            root.rex_type = Some(RexType::ScalarFunction(layer));
            let bytes = p.encode_to_vec();
            assert!(bytes.len() <= LOOM_UDF_MAX_BYTES);
            assert_eq!(normalize(&bytes).is_some(), n <= LOOM_UDF_MAX_OPS);
        }
    }
}
