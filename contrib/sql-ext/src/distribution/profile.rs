//! The common verifier checks Substrait types and schema. Native backends
//! implement only a subset of those semantics. Reject any additional
//! fields (e.g. offset, post-join filters, distinct aggregates) here.
use super::{Capability, Decoder, Requirements};
use crate::{
    value::{argument, index},
    Query,
};
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::{program, record};
use substrait_prost::{
    self as pb,
    expression::{self as e, literal::LiteralType as L, RexType as X},
    extensions::simple_extension_declaration::MappingType,
    r#type::Kind,
    read_rel::ReadType,
    rel::RelType as R,
    rel_common::EmitKind,
    sort_field::{SortDirection as D, SortKind},
    Expression, Rel,
};

macro_rules! only {
    ($v:expr, $($field:ident),+) => {{
        let mut rest = (*$v).clone();
        $(rest.$field = Default::default();)+
        ensure!(
            rest == Default::default(),
            "unsupported fields on {}",
            std::any::type_name_of_val($v)
        );
    }}
}

pub(super) fn check(q: &Query, input: Option<&Decoder>, needs: &mut Requirements) -> Result<()> {
    let p = q.checked.plan();
    only!(
        p,
        version,
        execution_behavior,
        relations,
        expected_type_urls,
        extensions,
        extension_urns
    );
    ensure!(
        p.version
            == Some(pb::Version {
                producer: super::PRODUCER.into(),
                minor_number: 110,
                ..Default::default()
            })
            && p.execution_behavior
                == Some(pb::ExecutionBehavior {
                    variable_eval_mode: pb::execution_behavior::VariableEvaluationMode::PerPlan
                        as i32
                }),
        "unsupported Loom program version"
    );
    ensure!(p.relations.len() == 1, "expected one program root");
    only!(&p.relations[0], rel_type);
    for (i, lib) in p.extension_urns.iter().enumerate() {
        ensure!(
            lib.extension_urn_anchor as usize == i
                && matches!(
                    lib.urn.strip_prefix("extension:io.substrait:functions_"),
                    Some("arithmetic" | "comparison" | "boolean" | "aggregate_generic")
                ),
            "unsupported function library"
        );
    }
    for (i, decl) in p.extensions.iter().enumerate() {
        let Some(MappingType::ExtensionFunction(f)) = &decl.mapping_type else {
            bail!("unsupported declaration")
        };
        let lib = p
            .extension_urns
            .get(f.extension_urn_reference as usize)
            .context("unknown library")?;
        let (name, _) = Capability::function(q.op(i as u32)?)?;
        ensure!(
            lib.urn == format!("extension:io.substrait:functions_{name}"),
            "wrong function library"
        );
    }
    let mut pending = input;
    let root = q.checked.root();
    let types = relation(q, root.input.as_ref(), &mut pending, needs, 0)?;
    ensure!(pending.is_none(), "unused verified input");
    ensure!(
        !types.is_empty() && types.len() == root.names.len(),
        "result width mismatch"
    );
    ensure!(
        match input {
            Some(Decoder::Fold(_)) => p.expected_type_urls == [program::INPUT_URL],
            Some(Decoder::Record(_)) => p.expected_type_urls == [record::URL],
            None => p.expected_type_urls.is_empty(),
        },
        "unexpected input declarations"
    );
    if let Some(decoder) = input {
        needs.capabilities.insert(Capability::Decode);
        match decoder {
            Decoder::Fold(d) => {
                if d.operations()
                    .any(|op| matches!(op, program::Op::Add | program::Op::Sub | program::Op::Xor))
                {
                    needs.capabilities.insert(Capability::Arithmetic);
                }
            }
            Decoder::Record(d) => {
                use record::RecordOp::*;
                for op in d.operations() {
                    let cap = match op {
                        Invalid => bail!("unknown record operator"),
                        Current | Index | Position | Length | True | False | ToInt => continue,
                        Add | Sub | Mul | Div | Mod | Shl | Shr | BitAnd | BitOr | BitXor
                        | Negate | BitNot => Capability::Arithmetic,
                        Eq | Ne | Lt | Le | Gt | Ge => Capability::Compare,
                        And | Or | Not | Choose => Capability::Boolean,
                    };
                    needs.capabilities.insert(cap);
                }
            }
        }
    }
    Ok(())
}

type Ty = &'static str;
fn ty(t: Option<&pb::Type>) -> Result<Ty> {
    Ok(match t.and_then(|t| t.kind.as_ref()) {
        Some(Kind::I32(_)) => "i32",
        Some(Kind::I64(_)) => "i64",
        Some(Kind::Fp32(_)) => "fp32",
        Some(Kind::Fp64(_)) => "fp64",
        Some(Kind::String(_)) => "str",
        Some(Kind::Bool(_)) => "bool",
        _ => bail!("unsupported program type"),
    })
}

fn expr(q: &Query, needs: &mut Requirements, x: &Expression, cols: &[Ty]) -> Result<Ty> {
    Ok(match x.rex_type.as_ref().context("missing expression")? {
        X::Literal(l) => {
            only!(l, literal_type);
            match &l.literal_type {
                Some(L::I32(_)) => "i32",
                Some(L::I64(_)) => "i64",
                Some(L::Fp32(v)) if v.is_finite() => "fp32",
                Some(L::Fp64(v)) if v.is_finite() => "fp64",
                Some(L::String(_)) => "str",
                Some(L::Boolean(_)) => "bool",
                Some(L::Null(t)) => ty(Some(t))?,
                _ => bail!("unsupported literal"),
            }
        }
        X::Selection(s) => {
            use e::{
                field_reference::{ReferenceType, RootType},
                reference_segment,
            };
            ensure!(
                matches!(s.root_type, Some(RootType::RootReference(_))),
                "expected root field"
            );
            let Some(ReferenceType::DirectReference(r)) = &s.reference_type else {
                bail!("expected direct field")
            };
            ensure!(
                matches!(&r.reference_type,Some(reference_segment::ReferenceType::StructField(f)) if f.child.is_none()),
                "expected simple field"
            );
            *cols.get(index(x)?).context("field out of range")?
        }
        X::Cast(c) => {
            let from = expr(q, needs, c.input.as_deref().context("missing cast")?, cols)?;
            let to = ty(c.r#type.as_ref())?;
            ensure!(
                c.failure_behavior == e::cast::FailureBehavior::ThrowException as i32
                    && (from == to
                        || matches!(
                            (from, to),
                            ("i32", "i64" | "fp32" | "fp64")
                                | ("i64", "fp32" | "fp64")
                                | ("fp32", "fp64")
                        )),
                "unsupported cast"
            );
            to
        }
        X::IfThen(i) => {
            let out = expr(q, needs, i.r#else.as_deref().context("missing ELSE")?, cols)?;
            for b in &i.ifs {
                ensure!(
                    expr(q, needs, b.r#if.as_ref().context("missing IF")?, cols)? == "bool"
                        && expr(q, needs, b.then.as_ref().context("missing THEN")?, cols)? == out,
                    "invalid CASE"
                );
            }
            out
        }
        X::ScalarFunction(f) => {
            let args = f
                .arguments
                .iter()
                .map(|a| expr(q, needs, argument(a)?, cols))
                .collect::<Result<Vec<_>>>()?;
            let sig = q.signature(f.function_reference)?;
            needs.function(sig)?;
            let op = q.op(f.function_reference)?;
            let mut checked = false;
            let out = match (sig, args.as_slice()) {
                ("is_null:any" | "is_not_null:any", [_])
                | ("not:bool", ["bool"])
                | ("and:bool" | "or:bool", ["bool", "bool"]) => "bool",
                ("least:any" | "greatest:any", [a, b]) if a == b => *a,
                (
                    "lt:any_any" | "lte:any_any" | "gt:any_any" | "gte:any_any" | "equal:any_any"
                    | "not_equal:any_any",
                    [a, b],
                ) if a == b => "bool",
                (_, [a, b])
                    if matches!(op, "add" | "subtract" | "multiply")
                        && matches!(*a, "i32" | "i64" | "fp32" | "fp64")
                        && a == b
                        && sig == format!("{op}:{a}_{b}") =>
                {
                    checked = matches!(*a, "i32" | "i64");
                    *a
                }
                _ => bail!("unsupported scalar signature {sig}"),
            };
            ensure!(
                if checked {
                    matches!(f.options.as_slice(),[opt] if opt.name=="overflow" && opt.preference==["ERROR"])
                } else {
                    f.options.is_empty()
                },
                "invalid function options"
            );
            ensure!(
                out == ty(f.output_type.as_ref())?,
                "scalar result type mismatch"
            );
            out
        }
        _ => bail!("unsupported program expression"),
    })
}

fn mapping(c: Option<&pb::RelCommon>) -> Result<&[i32]> {
    let c = c.context("missing output layout")?;
    only!(c, emit_kind);
    let Some(EmitKind::Emit(e)) = &c.emit_kind else {
        bail!("expected explicit mapping")
    };
    ensure!(
        (1..=16).contains(&e.output_mapping.len()),
        "invalid output width"
    );
    Ok(&e.output_mapping)
}

fn relation(
    q: &Query,
    r: Option<&Rel>,
    input: &mut Option<&Decoder>,
    needs: &mut Requirements,
    depth: usize,
) -> Result<Vec<Ty>> {
    ensure!(depth < 32, "program depth exceeded");
    let rel = r.context("missing relation")?;
    let mut child = |v| relation(q, v, input, needs, depth + 1);
    let cols = match rel.rel_type.as_ref().context("missing node")? {
        R::Read(read) => {
            only!(read, base_schema, read_type);
            match read.read_type.as_ref().context("missing read")? {
                ReadType::ExtensionTable(_) => {
                    // The common validator checked the schema against this exact
                    // leaf. Only one physical input is allowed in the whole plan.
                    match input.take().context("missing verified input")? {
                        Decoder::Fold(_) => vec!["i32"],
                        Decoder::Record(d) => d
                            .columns()
                            .iter()
                            .map(|(_, t)| ty(Some(t)))
                            .collect::<Result<_>>()?,
                    }
                }
                ReadType::VirtualTable(v) => {
                    let schema = read.base_schema.as_ref().context("missing schema")?;
                    let fields = &schema.r#struct.as_ref().context("missing struct")?.types;
                    let types = fields
                        .iter()
                        .map(|t| ty(Some(t)))
                        .collect::<Result<Vec<_>>>()?;
                    ensure!(
                        types.len() == schema.names.len() && v.expressions.len() <= 1024,
                        "invalid VALUES layout"
                    );
                    for row in &v.expressions {
                        ensure!(row.fields.len() == types.len(), "invalid VALUES width");
                        for (field, t) in row.fields.iter().zip(&types) {
                            ensure!(expr(q, needs, field, &[])? == *t, "VALUES type mismatch");
                        }
                    }
                    types
                }
                _ => bail!("unsupported program source"),
            }
        }
        R::Filter(f) => {
            only!(f, input, condition);
            let cols = child(f.input.as_deref())?;
            ensure!(
                expr(
                    q,
                    needs,
                    f.condition.as_deref().context("missing predicate")?,
                    &cols
                )? == "bool",
                "invalid filter"
            );
            cols
        }
        R::Project(p) => {
            only!(p, input, common, expressions);
            let cols = child(p.input.as_deref())?;
            let offset = cols.len() as i32;
            ensure!(
                mapping(p.common.as_ref())?
                    .iter()
                    .copied()
                    .eq(offset..offset + p.expressions.len() as i32),
                "unsupported project mapping"
            );
            p.expressions
                .iter()
                .map(|e| expr(q, needs, e, &cols))
                .collect::<Result<_>>()?
        }
        R::Aggregate(a) => {
            only!(a, input, common, groupings, grouping_expressions, measures);
            let cols = child(a.input.as_deref())?;
            needs.capabilities.insert(Capability::Aggregate);
            let mut types = a
                .grouping_expressions
                .iter()
                .map(|e| expr(q, needs, e, &cols))
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                types.len() <= 16
                    && a.measures.len() <= 16
                    && if types.is_empty() {
                        a.groupings.is_empty()
                    } else {
                        matches!(a.groupings.as_slice(),[g] if g.expression_references.iter().copied().eq(0..types.len() as u32))
                    },
                "unsupported grouping sets"
            );
            for m in &a.measures {
                only!(m, measure);
                let f = m.measure.as_ref().context("missing aggregate")?;
                only!(f, function_reference, arguments, phase, output_type);
                ensure!(
                    f.phase == pb::AggregationPhase::InitialToResult as i32,
                    "unsupported aggregate phase"
                );
                let args = f
                    .arguments
                    .iter()
                    .map(|a| expr(q, needs, argument(a)?, &cols))
                    .collect::<Result<Vec<_>>>()?;
                let sig = q.signature(f.function_reference)?;
                needs.function(sig)?;
                let op = q.op(f.function_reference)?;
                let out = match (sig, args.as_slice()) {
                    ("count:", [])
                    | ("count:any", [_])
                    | ("sum:i32", ["i32"])
                    | ("sum:i64", ["i64"]) => "i64",
                    ("sum:fp32" | "avg:fp32", ["fp32"]) => "fp32",
                    ("sum:fp64" | "avg:fp64", ["fp64"]) => "fp64",
                    (_, [a])
                        if matches!(op, "min" | "max")
                            && matches!(*a, "i32" | "i64" | "fp32" | "fp64")
                            && sig == format!("{op}:{a}") =>
                    {
                        *a
                    }
                    _ => bail!("unsupported aggregate signature {sig}"),
                };
                ensure!(
                    ty(f.output_type.as_ref())? == out,
                    "aggregate result type mismatch"
                );
                types.push(out);
            }
            mapping(a.common.as_ref())?
                .iter()
                .map(|&i| {
                    types
                        .get(i as usize)
                        .copied()
                        .context("invalid aggregate mapping")
                })
                .collect::<Result<_>>()?
        }
        R::Sort(s) => {
            only!(s, input, sorts);
            let cols = child(s.input.as_deref())?;
            needs.capabilities.insert(Capability::Sort);
            ensure!((1..=16).contains(&s.sorts.len()), "invalid sort count");
            for key in &s.sorts {
                let e = key.expr.as_ref().context("missing sort key")?;
                index(e)?;
                expr(q, needs, e, &cols)?;
                let Some(SortKind::Direction(d)) = key.sort_kind else {
                    bail!("missing direction")
                };
                ensure!(
                    matches!(
                        D::try_from(d)?,
                        D::AscNullsFirst | D::AscNullsLast | D::DescNullsFirst | D::DescNullsLast
                    ),
                    "invalid sort direction"
                );
            }
            cols
        }
        R::Fetch(f) => {
            only!(f, input, count_expr, offset_expr);
            let cols = child(f.input.as_deref())?;
            let e = f.count_expr.as_deref().context("missing limit")?;
            ensure!(
                expr(q, needs, e, &[])? == "i64"
                    && matches!(&e.rex_type,Some(X::Literal(l)) if matches!(l.literal_type,Some(L::I64(v)) if v>=0)),
                "invalid limit"
            );
            if let Some(e) = f.offset_expr.as_deref() {
                ensure!(
                    expr(q, needs, e, &[])? == "i64"
                        && matches!(&e.rex_type,Some(X::Literal(l)) if matches!(l.literal_type,Some(L::I64(v)) if v>=0)),
                    "invalid offset"
                );
            }
            cols
        }
        R::Join(j) => {
            only!(j, left, right, expression, r#type);
            ensure!(
                matches!(
                    j.r#type(),
                    pb::join_rel::JoinType::Left | pb::join_rel::JoinType::Inner
                ),
                "unsupported join"
            );
            let mut cols = child(j.left.as_deref())?;
            let split = cols.len();
            cols.extend(child(j.right.as_deref())?);
            needs.capabilities.insert(Capability::Join);
            let cond = j.expression.as_deref().context("missing join key")?;
            expr(q, needs, cond, &cols)?;
            q.join_keys(cond, split, &mut vec![])?;
            cols
        }
        _ => bail!("unsupported program relation"),
    };
    ensure!(cols.len() <= 32, "program width exceeded");
    Ok(cols)
}
