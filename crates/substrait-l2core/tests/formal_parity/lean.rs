use std::{
    io::Write,
    process::{Command, Stdio},
};
use substrait_l2core::{
    proto::{
        expression::{
            field_reference::{ReferenceType, RootType},
            literal::LiteralType,
            reference_segment::ReferenceType as SegmentType,
            RexType,
        },
        extensions::simple_extension_declaration::MappingType,
        function_argument::ArgType,
        plan_rel,
        r#type::{Kind, Nullability},
        read_rel::ReadType,
        rel::RelType,
        rel_common::EmitKind,
        Expression, Plan, Rel, Type,
    },
    Program, RunLimits,
};

use super::harness::{ktype, KType, Trace};

fn unsupported(message: impl Into<String>) -> String {
    format!("unsupported L2S1 Lean construct: {}", message.into())
}

fn lean_type(ty: KType) -> &'static str {
    match ty {
        KType::I32 => "int32",
        KType::I64 => "int64",
        KType::Bool => "bool",
    }
}

fn nullable(ty: &Type) -> Result<bool, String> {
    let nullability = match ty.kind.as_ref() {
        Some(Kind::I32(ty)) => ty.nullability,
        Some(Kind::I64(ty)) => ty.nullability,
        Some(Kind::Bool(ty)) => ty.nullability,
        Some(other) => return Err(unsupported(format!("type {other:?}"))),
        None => return Err(unsupported("missing type")),
    };
    match Nullability::try_from(nullability) {
        Ok(Nullability::Nullable) => Ok(true),
        Ok(Nullability::Required) => Ok(false),
        _ => Err(unsupported("unspecified nullability")),
    }
}

fn field(name: &str, ty: &Type) -> Result<String, String> {
    Ok(format!(
        "⟨{:?}, .{}, {}⟩",
        name,
        lean_type(ktype(Some(ty))?),
        nullable(ty)?
    ))
}

struct Serializer<'a> {
    plan: &'a Plan,
}

impl<'a> Serializer<'a> {
    fn signature(&self, anchor: u32) -> Result<&'a str, String> {
        let declaration = self
            .plan
            .extensions
            .get(anchor as usize)
            .ok_or_else(|| unsupported(format!("unknown function anchor {anchor}")))?;
        let Some(MappingType::ExtensionFunction(function)) = &declaration.mapping_type else {
            return Err(unsupported("non-function extension declaration"));
        };
        if function.function_anchor != anchor {
            return Err(unsupported("noncanonical function anchor"));
        }
        let urn = self
            .plan
            .extension_urns
            .get(function.extension_urn_reference as usize)
            .ok_or_else(|| unsupported("unknown extension URN"))?;
        let library = match function.name.split_once(':').map(|x| x.0) {
            Some("add" | "subtract" | "multiply") => "arithmetic",
            Some(
                "equal" | "not_equal" | "lt" | "lte" | "gt" | "gte" | "is_null" | "is_not_null",
            ) => "comparison",
            Some("not" | "and" | "or") => "boolean",
            _ => return Err(unsupported(format!("function {}", function.name))),
        };
        let expected = format!("extension:io.substrait:functions_{library}");
        if urn.urn != expected {
            return Err(unsupported(format!(
                "function {} has wrong extension URN {}",
                function.name, urn.urn
            )));
        }
        Ok(&function.name)
    }

    fn expression(
        &self,
        expression: &Expression,
        columns: &[KType],
    ) -> Result<(String, KType), String> {
        let rex = expression
            .rex_type
            .as_ref()
            .ok_or_else(|| unsupported("missing expression"))?;
        match rex {
            RexType::Literal(literal) => match literal.literal_type.as_ref() {
                Some(LiteralType::I32(value)) => Ok((
                    format!(".literal (.int32 (Int32.ofInt ({value})))"),
                    KType::I32,
                )),
                Some(LiteralType::I64(value)) => Ok((
                    format!(".literal (.int64 (Int64.ofInt ({value})))"),
                    KType::I64,
                )),
                Some(LiteralType::Boolean(value)) => {
                    Ok((format!(".literal (.bool {value})"), KType::Bool))
                }
                Some(LiteralType::Null(ty)) => {
                    let ty = ktype(Some(ty))?;
                    Ok((format!(".typedNull .{}", lean_type(ty)), ty))
                }
                Some(other) => Err(unsupported(format!("literal {other:?}"))),
                None => Err(unsupported("empty literal")),
            },
            RexType::Selection(selection) => {
                if !matches!(selection.root_type, Some(RootType::RootReference(_))) {
                    return Err(unsupported("non-root field reference"));
                }
                let Some(ReferenceType::DirectReference(segment)) = &selection.reference_type
                else {
                    return Err(unsupported("indirect field reference"));
                };
                let Some(SegmentType::StructField(field)) = &segment.reference_type else {
                    return Err(unsupported("non-struct field reference"));
                };
                if field.child.is_some() {
                    return Err(unsupported("nested field reference"));
                }
                let index = usize::try_from(field.field)
                    .map_err(|_| unsupported("negative field reference"))?;
                let ty = *columns
                    .get(index)
                    .ok_or_else(|| unsupported("field reference out of range"))?;
                Ok((format!(".field {index}"), ty))
            }
            RexType::Cast(cast) => {
                let input = cast
                    .input
                    .as_deref()
                    .ok_or_else(|| unsupported("missing cast input"))?;
                let (text, from) = self.expression(input, columns)?;
                let cast_type = cast
                    .r#type
                    .as_ref()
                    .ok_or_else(|| unsupported("missing cast type"))?;
                let to = ktype(Some(cast_type))?;
                let target_nullable = nullable(cast_type)?;
                if from != KType::I32 || to != KType::I64 {
                    return Err(unsupported(format!(
                        "cast {} to {}",
                        from.name(),
                        to.name()
                    )));
                }
                Ok((
                    format!(".castI32ToI64 ({text}) ({target_nullable})"),
                    KType::I64,
                ))
            }
            RexType::IfThen(if_then) => {
                let [branch] = if_then.ifs.as_slice() else {
                    return Err(unsupported("IF must have exactly one branch"));
                };
                let condition = branch
                    .r#if
                    .as_ref()
                    .ok_or_else(|| unsupported("missing IF condition"))?;
                let then = branch
                    .then
                    .as_ref()
                    .ok_or_else(|| unsupported("missing IF value"))?;
                let fallback = if_then
                    .r#else
                    .as_deref()
                    .ok_or_else(|| unsupported("missing IF fallback"))?;
                let (condition, condition_type) = self.expression(condition, columns)?;
                let (then, then_type) = self.expression(then, columns)?;
                let (fallback, fallback_type) = self.expression(fallback, columns)?;
                if condition_type != KType::Bool || then_type != fallback_type {
                    return Err(unsupported("ill-typed IF"));
                }
                Ok((
                    format!(".ite ({condition}) ({then}) ({fallback})"),
                    then_type,
                ))
            }
            RexType::ScalarFunction(function) => {
                let signature = self.signature(function.function_reference)?;
                let mut arguments = Vec::new();
                for argument in &function.arguments {
                    let Some(ArgType::Value(value)) = &argument.arg_type else {
                        return Err(unsupported("non-value function argument"));
                    };
                    arguments.push(self.expression(value, columns)?);
                }
                let unary = |name: &str, arguments: &[(String, KType)]| {
                    let [(text, _)] = arguments else {
                        return Err(unsupported(format!("{signature} arity")));
                    };
                    Ok((format!(".{name} ({text})"), KType::Bool))
                };
                let binary = |name: &str,
                              constructor: &str,
                              arguments: &[(String, KType)],
                              output: KType|
                 -> Result<(String, KType), String> {
                    let [(left, _), (right, _)] = arguments else {
                        return Err(unsupported(format!("{signature} arity")));
                    };
                    Ok((format!(".{constructor} .{name} ({left}) ({right})"), output))
                };
                let logical = |name: &str, arguments: &[(String, KType)]| {
                    let [(left, _), (right, _)] = arguments else {
                        return Err(unsupported(format!("{signature} arity")));
                    };
                    Ok((format!(".{name} ({left}) ({right})"), KType::Bool))
                };
                match signature {
                    "is_null:any" => unary("isNull", &arguments),
                    "is_not_null:any" => unary("isNotNull", &arguments),
                    "not:bool" => unary("not", &arguments),
                    "and:bool" => logical("and", &arguments),
                    "or:bool" => logical("or", &arguments),
                    "equal:any_any" => binary("eq", "compare", &arguments, KType::Bool),
                    "not_equal:any_any" => binary("ne", "compare", &arguments, KType::Bool),
                    "lt:any_any" => binary("lt", "compare", &arguments, KType::Bool),
                    "lte:any_any" => binary("le", "compare", &arguments, KType::Bool),
                    "gt:any_any" => binary("gt", "compare", &arguments, KType::Bool),
                    "gte:any_any" => binary("ge", "compare", &arguments, KType::Bool),
                    "add:i32_i32" => binary("add", "arith", &arguments, KType::I32),
                    "subtract:i32_i32" => binary("sub", "arith", &arguments, KType::I32),
                    "multiply:i32_i32" => binary("mul", "arith", &arguments, KType::I32),
                    "add:i64_i64" => binary("add", "arith", &arguments, KType::I64),
                    "subtract:i64_i64" => binary("sub", "arith", &arguments, KType::I64),
                    "multiply:i64_i64" => binary("mul", "arith", &arguments, KType::I64),
                    _ => Err(unsupported(format!("function {signature}"))),
                }
            }
            _ => Err(unsupported(format!("expression {rex:?}"))),
        }
    }

    fn relation(
        &self,
        relation: &Rel,
        root_names: Option<&[String]>,
    ) -> Result<(String, Vec<KType>), String> {
        match relation.rel_type.as_ref() {
            Some(RelType::Read(read)) => {
                let Some(ReadType::VirtualTable(table)) = &read.read_type else {
                    return Err(unsupported("only VirtualTable reads are modelled"));
                };
                let schema = read
                    .base_schema
                    .as_ref()
                    .and_then(|schema| schema.r#struct.as_ref())
                    .ok_or_else(|| unsupported("missing VirtualTable schema"))?;
                let names = read
                    .base_schema
                    .as_ref()
                    .map(|schema| schema.names.as_slice())
                    .ok_or_else(|| unsupported("missing VirtualTable names"))?;
                if names.len() != schema.types.len() {
                    return Err(unsupported("VirtualTable schema width mismatch"));
                }
                let output_names = root_names.unwrap_or(names);
                if output_names.len() != schema.types.len() {
                    return Err(unsupported("root name width mismatch"));
                }
                let types = schema
                    .types
                    .iter()
                    .map(|ty| ktype(Some(ty)))
                    .collect::<Result<Vec<_>, _>>()?;
                let fields = output_names
                    .iter()
                    .zip(&schema.types)
                    .map(|(name, ty)| field(name, ty))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut rows = Vec::new();
                for row in &table.expressions {
                    if row.fields.len() != types.len() {
                        return Err(unsupported("VirtualTable row width mismatch"));
                    }
                    let mut values = Vec::new();
                    for (expression, expected) in row.fields.iter().zip(&types) {
                        let (text, actual) = self.expression(expression, &[])?;
                        if actual != *expected {
                            return Err(unsupported("VirtualTable row type mismatch"));
                        }
                        values.push(text);
                    }
                    rows.push(format!("[{}]", values.join(",")));
                }
                Ok((
                    format!(".virtualTable [{}] [{}]", fields.join(","), rows.join(",")),
                    types,
                ))
            }
            Some(RelType::Filter(filter)) => {
                let input = filter
                    .input
                    .as_deref()
                    .ok_or_else(|| unsupported("missing Filter input"))?;
                let (input, columns) = self.relation(input, root_names)?;
                let condition = filter
                    .condition
                    .as_deref()
                    .ok_or_else(|| unsupported("missing Filter condition"))?;
                let (condition, ty) = self.expression(condition, &columns)?;
                if ty != KType::Bool {
                    return Err(unsupported("non-boolean Filter condition"));
                }
                Ok((format!(".filter ({condition}) ({input})"), columns))
            }
            Some(RelType::Project(project)) => {
                let input = project
                    .input
                    .as_deref()
                    .ok_or_else(|| unsupported("missing Project input"))?;
                let (input, columns) = self.relation(input, None)?;
                let Some(EmitKind::Emit(emit)) = project
                    .common
                    .as_ref()
                    .and_then(|common| common.emit_kind.as_ref())
                else {
                    return Err(unsupported("Project requires explicit emit"));
                };
                let offset = i32::try_from(columns.len())
                    .map_err(|_| unsupported("Project input is too wide"))?;
                let count = i32::try_from(project.expressions.len())
                    .map_err(|_| unsupported("Project output is too wide"))?;
                if !emit
                    .output_mapping
                    .iter()
                    .copied()
                    .eq(offset..offset.saturating_add(count))
                {
                    return Err(unsupported("Project emit mapping changes the layout"));
                }
                let owned_names;
                let names = match root_names {
                    Some(names) => names,
                    None => {
                        owned_names = (0..project.expressions.len())
                            .map(|index| format!("out{index}"))
                            .collect::<Vec<_>>();
                        &owned_names
                    }
                };
                if names.len() != project.expressions.len() {
                    return Err(unsupported("Project/root name width mismatch"));
                }
                let mut expressions = Vec::new();
                let mut output_types = Vec::new();
                for (name, expression) in names.iter().zip(&project.expressions) {
                    let (text, ty) = self.expression(expression, &columns)?;
                    expressions.push(format!("⟨{:?}, {text}⟩", name));
                    output_types.push(ty);
                }
                Ok((
                    format!(".project [{}] ({input})", expressions.join(",")),
                    output_types,
                ))
            }
            Some(other) => Err(unsupported(format!("relation {other:?}"))),
            None => Err(unsupported("missing relation")),
        }
    }
}

fn expected_rows(values: &str) -> Result<(String, usize), String> {
    if values == "[]" {
        return Ok(("[]".into(), 0));
    }
    let inner = values
        .strip_prefix('[')
        .and_then(|values| values.strip_suffix(']'))
        .ok_or_else(|| format!("invalid trace rows {values:?}"))?;
    let mut rows = Vec::new();
    let mut cells = 0usize;
    for row in inner.split("],[") {
        let row = row.strip_prefix('[').unwrap_or(row);
        let row = row.strip_suffix(']').unwrap_or(row);
        let mut rendered = Vec::new();
        if !row.is_empty() {
            for cell in row.split(',') {
                let (kind, value) = cell
                    .split_once(':')
                    .ok_or_else(|| format!("invalid trace cell {cell:?}"))?;
                rendered.push(match kind {
                    "null" => ".null".to_owned(),
                    "i32" => format!(".int32 (Int32.ofInt ({value}))"),
                    "i64" => format!(".int64 (Int64.ofInt ({value}))"),
                    "bool" => format!(".bool {value}"),
                    _ => return Err(format!("invalid trace cell kind {kind:?}")),
                });
            }
        }
        cells += rendered.len();
        rows.push(format!("[{}]", rendered.join(",")));
    }
    Ok((format!("[{}]", rows.join(",")), cells))
}

pub fn lean_check(
    program: &Program,
    limits: &RunLimits,
    trace: &Trace,
    index: usize,
) -> Result<String, String> {
    let [relation] = program.plan().relations.as_slice() else {
        return Err(unsupported("Plan must have one root"));
    };
    let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
        return Err(unsupported("Plan relation is not a root"));
    };
    let input = root
        .input
        .as_ref()
        .ok_or_else(|| unsupported("missing root input"))?;
    let (relation, types) = Serializer {
        plan: program.plan(),
    }
    .relation(input, Some(&root.names))?;
    let root_types = program
        .schema()
        .types
        .iter()
        .map(|ty| ktype(Some(ty)))
        .collect::<Result<Vec<_>, _>>()?;
    if types != root_types {
        return Err(unsupported("root schema differs from relation output"));
    }
    let name = format!("case_{index:03}");
    let schema = program
        .schema()
        .names
        .iter()
        .zip(&program.schema().types)
        .map(|(name, ty)| field(name, ty))
        .collect::<Result<Vec<_>, _>>()?;
    let mut source = format!(
        "def {name} : Program :=\n  {{ relation := {relation}\n    maxSteps := {}\n    maxCells := {} }}\n\
         example : validateProgram {name} = true := by native_decide\n\
         example : outputSchema {name} = [{}] := by native_decide\n",
        limits.max_steps,
        limits.max_output_cells,
        schema.join(",")
    );
    if trace.status == "ok" {
        let (rows, cells) = expected_rows(&trace.values)?;
        source.push_str(&format!(
            concat!(
                "example : executionSucceeded {name} = true := by native_decide\n",
                "example : (execProgram {name}).rows = {rows} := by native_decide\n",
                "example : (execProgram {name}).steps = {} := by native_decide\n",
                "example : (execProgram {name}).cells = {cells} := by native_decide\n",
                "theorem {name}_reference : referenceProgram {name} = .ok (execProgram {name}).rows :=\n",
                "  verified_reference_equivalence {name}\n",
                "    (show validateProgram {name} = true by native_decide)\n",
                "    (executionSucceeded_sound {name} (by native_decide))\n"
            ),
            trace.steps,
            name = name,
            rows = rows,
            cells = cells
        ));
    } else {
        let error = match trace.status.as_str() {
            "execution" => "overflow",
            "step_budget" => "stepBudget",
            "output_cell_budget" => "outputCellBudget",
            other => return Err(format!("cannot map Rust error {other:?} to Lean")),
        };
        source.push_str(&format!(
            concat!(
                "example : (match (execProgram {name}).status with\n",
                "  | .error .{error} => true\n",
                "  | _ => false) = true := by native_decide\n"
            ),
            name = name,
            error = error
        ));
    }
    Ok(source)
}

pub fn run(cases: &[String]) {
    let helpers = r#"
def executionSucceeded (p : Program) : Bool :=
  match (execProgram p).status with
  | .ok () => true
  | .error _ => false

theorem executionSucceeded_sound (p : Program)
    (h : executionSucceeded p = true) : Successful (execProgram p) := by
  unfold Successful
  cases hStatus : (execProgram p).status with
  | ok value =>
      cases value
      rfl
  | error error =>
      simp [executionSucceeded, hStatus] at h
"#;
    let source = format!(
        "import SubstraitL2CoreRefinement\n\nopen SubstraitL2Core\n{helpers}\n{}\n",
        cases.join("\n")
    );
    let mut child = Command::new("lean")
        .arg("--stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("failed to execute lean from PATH: {error}"));
    child
        .stdin
        .take()
        .expect("open lean stdin")
        .write_all(source.as_bytes())
        .expect("write generated Lean corpus");
    let output = child.wait_with_output().expect("wait for lean --stdin");
    assert!(
        output.status.success(),
        "Lean rejected the generated corpus with {}:\nstdout:\n{}\nstderr:\n{}\nGenerated Lean:\n{source}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
