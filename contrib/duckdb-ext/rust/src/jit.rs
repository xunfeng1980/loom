//! Normalize verified DuckDB plans into the fixed-width L2S1 execution profile.

use crate::{
    sql::wire::{arg, col, declare, lit},
    LoomSqlResult,
};
use loom_ffi::{
    l2s1::{loom_l2s1_close, loom_l2s1_load},
    plan::{compile_plan, validate_plan, LOOM_PLAN_MAX_BYTES},
};
use loom_substrait_scan::record::{self, record_field, record_input, RecordField, RecordInput};
use prost::Message;
use std::{collections::BTreeSet, ffi::CString, panic::catch_unwind, slice};
use substrait_prost::{
    execution_behavior::VariableEvaluationMode,
    expression::{
        cast::FailureBehavior,
        field_reference::{ReferenceType, RootType},
        literal::LiteralType,
        reference_segment::ReferenceType as SegmentType,
        Cast, RexType, ScalarFunction,
    },
    extensions::simple_extension_declaration::MappingType,
    function_argument::ArgType,
    plan_rel,
    r#type::{Nullability, I32},
    read_rel::{NamedTable, ReadType},
    rel::RelType,
    rel_common::{Emit, EmitKind},
    ExecutionBehavior, Expression, FilterRel, FunctionOption, Plan, PlanRel, ProjectRel, ReadRel,
    Rel, RelCommon, RelRoot, Type, Version,
};

const MAX_PLAN_BYTES: usize = 64 * 1024;
const PRODUCER: &str = "substrait-l2core/1";

#[derive(Debug)]
enum Error {
    Unsupported,
    Internal,
}

type Result<T> = std::result::Result<T, Error>;

struct Prepared {
    plan: Vec<u8>,
    sql: CString,
}

struct Normalized {
    rel: Rel,
    width: usize,
    fields: Vec<Option<usize>>,
}

struct Normalizer<'a> {
    source: &'a Plan,
    target: Plan,
    source_read: Option<ReadRel>,
    grant: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ScalarType {
    Integer,
    Boolean,
}

impl ScalarType {
    fn ty(self) -> Type {
        let nullability = Nullability::Required as i32;
        let kind = match self {
            Self::Integer => substrait_prost::r#type::Kind::I32(I32 {
                nullability,
                ..Default::default()
            }),
            Self::Boolean => {
                substrait_prost::r#type::Kind::Bool(substrait_prost::r#type::Boolean {
                    nullability,
                    ..Default::default()
                })
            }
        };
        Type { kind: Some(kind) }
    }
}

fn unsupported<T>() -> Result<T> {
    Err(Error::Unsupported)
}

fn envelope(producer: &str) -> Plan {
    Plan {
        version: Some(Version {
            minor_number: 110,
            producer: producer.into(),
            ..Default::default()
        }),
        execution_behavior: Some(ExecutionBehavior {
            variable_eval_mode: VariableEvaluationMode::PerPlan as i32,
        }),
        ..Default::default()
    }
}

fn direct_field(expression: &Expression) -> Option<usize> {
    let RexType::Selection(reference) = expression.rex_type.as_ref()? else {
        return None;
    };
    if !matches!(reference.root_type, Some(RootType::RootReference(_))) {
        return None;
    }
    let Some(ReferenceType::DirectReference(segment)) = &reference.reference_type else {
        return None;
    };
    let Some(SegmentType::StructField(field)) = &segment.reference_type else {
        return None;
    };
    if field.child.is_some() || field.field < 0 {
        return None;
    }
    let index = field.field as usize;
    (expression == &col(index)).then_some(index)
}

fn bare_integer_literal(expression: &Expression) -> Option<i32> {
    let Some(RexType::Literal(literal)) = &expression.rex_type else {
        return None;
    };
    let Some(LiteralType::I32(value)) = literal.literal_type else {
        return None;
    };
    (expression == &lit(LiteralType::I32(value))).then_some(value)
}

fn integer_literal(expression: &Expression) -> Option<i32> {
    if let Some(value) = bare_integer_literal(expression) {
        return Some(value);
    }
    let Some(RexType::Cast(cast)) = &expression.rex_type else {
        return None;
    };
    let value = bare_integer_literal(cast.input.as_deref()?)?;
    let expected = Expression {
        rex_type: Some(RexType::Cast(Box::new(Cast {
            input: Some(Box::new(lit(LiteralType::I32(value)))),
            r#type: Some(ScalarType::Integer.ty()),
            failure_behavior: FailureBehavior::ThrowException as i32,
        }))),
    };
    (expression == &expected).then_some(value)
}

fn collect_fields(expression: &Expression, fields: &mut BTreeSet<usize>) -> Result<()> {
    if let Some(index) = direct_field(expression) {
        fields.insert(index);
        return Ok(());
    }
    if integer_literal(expression).is_some() {
        return Ok(());
    }
    let Some(RexType::ScalarFunction(function)) = &expression.rex_type else {
        return unsupported();
    };
    for argument in &function.arguments {
        let Some(ArgType::Value(value)) = &argument.arg_type else {
            return unsupported();
        };
        collect_fields(value, fields)?;
    }
    Ok(())
}

fn function_definition(plan: &Plan, anchor: u32) -> Result<(&str, &str)> {
    for declaration in &plan.extensions {
        let Some(MappingType::ExtensionFunction(function)) = &declaration.mapping_type else {
            continue;
        };
        if function.function_anchor != anchor {
            continue;
        }
        let Some(urn) = plan
            .extension_urns
            .iter()
            .find(|urn| urn.extension_urn_anchor == function.extension_urn_reference)
            .map(|urn| urn.urn.as_str())
        else {
            return unsupported();
        };
        let library = match urn {
            "extension:io.substrait:functions_arithmetic" => "arithmetic",
            "extension:io.substrait:functions_comparison" => "comparison",
            _ => return unsupported(),
        };
        return Ok((library, function.name.as_str()));
    }
    unsupported()
}

fn checked_overflow() -> Vec<FunctionOption> {
    vec![FunctionOption {
        name: "overflow".into(),
        preference: vec!["ERROR".into()],
    }]
}

impl<'a> Normalizer<'a> {
    fn new(source: &'a Plan) -> Self {
        Self {
            source,
            target: envelope(PRODUCER),
            source_read: None,
            grant: None,
        }
    }

    fn expression(
        &mut self,
        expression: &Expression,
        fields: &[Option<usize>],
    ) -> Result<(Expression, ScalarType)> {
        if let Some(index) = direct_field(expression) {
            let Some(index) = fields.get(index).copied().flatten() else {
                return unsupported();
            };
            return Ok((col(index), ScalarType::Integer));
        }
        if let Some(value) = integer_literal(expression) {
            return Ok((lit(LiteralType::I32(value)), ScalarType::Integer));
        }
        let Some(RexType::ScalarFunction(function)) = &expression.rex_type else {
            return unsupported();
        };
        let (library, signature) = function_definition(self.source, function.function_reference)?;
        let arithmetic = matches!(
            (library, signature),
            (
                "arithmetic",
                "add:i32_i32" | "subtract:i32_i32" | "multiply:i32_i32"
            )
        );
        let comparison = matches!(
            (library, signature),
            (
                "comparison",
                "equal:any_any"
                    | "not_equal:any_any"
                    | "lt:any_any"
                    | "lte:any_any"
                    | "gt:any_any"
                    | "gte:any_any"
            )
        );
        if (!arithmetic && !comparison) || function.arguments.len() != 2 {
            return unsupported();
        }
        if (arithmetic && !function.options.is_empty() && function.options != checked_overflow())
            || (comparison && !function.options.is_empty())
        {
            return unsupported();
        }
        let mut arguments = Vec::with_capacity(2);
        for argument in &function.arguments {
            let Some(ArgType::Value(value)) = &argument.arg_type else {
                return unsupported();
            };
            let (value, ty) = self.expression(value, fields)?;
            if ty != ScalarType::Integer {
                return unsupported();
            }
            arguments.push(arg(value));
        }
        let result_type = if arithmetic {
            ScalarType::Integer
        } else {
            ScalarType::Boolean
        };
        if function.output_type.as_ref() != Some(&result_type.ty()) {
            return unsupported();
        }
        let options = arithmetic.then(checked_overflow).unwrap_or_default();
        Ok((
            Expression {
                rex_type: Some(RexType::ScalarFunction(ScalarFunction {
                    function_reference: declare(&mut self.target, library, signature),
                    arguments,
                    options,
                    output_type: Some(result_type.ty()),
                })),
            },
            result_type,
        ))
    }

    fn read(&mut self, read: &ReadRel, needed: &BTreeSet<usize>) -> Result<Normalized> {
        let Some(ReadType::NamedTable(named)) = &read.read_type else {
            return unsupported();
        };
        let names = &named.names;
        if named.advanced_extension.is_some() {
            return unsupported();
        }
        let bare = ReadRel {
            base_schema: read.base_schema.clone(),
            read_type: read.read_type.clone(),
            ..Default::default()
        };
        if read != &bare || self.source_read.is_some() || names.is_empty() {
            return unsupported();
        }
        let schema = read.base_schema.as_ref().ok_or(Error::Unsupported)?;
        let structure = schema.r#struct.as_ref().ok_or(Error::Unsupported)?;
        if schema.names.len() != structure.types.len() || needed.is_empty() {
            return unsupported();
        }
        let mut retained = Vec::with_capacity(needed.len());
        let mut fields = vec![None; structure.types.len()];
        for (new, &old) in needed.iter().enumerate() {
            if structure.types.get(old) != Some(&ScalarType::Integer.ty()) {
                return unsupported();
            }
            let name = schema.names.get(old).ok_or(Error::Unsupported)?.clone();
            fields[old] = Some(new);
            retained.push(RecordField {
                name,
                kind: record_field::Kind::S4le as i32,
                ..Default::default()
            });
        }
        let layout = RecordInput {
            row: retained,
            repeat: record_input::Repeat::Eos as i32,
            ..Default::default()
        };
        let physical = record::encode(&layout).map_err(|_| Error::Unsupported)?;
        let physical = Plan::decode(physical.as_slice()).map_err(|_| Error::Internal)?;
        let Some(PlanRel {
            rel_type: Some(plan_rel::RelType::Root(root)),
            ..
        }) = physical.relations.into_iter().next()
        else {
            return Err(Error::Internal);
        };
        let rel = root.input.ok_or(Error::Internal)?;
        let base_schema = rel
            .rel_type
            .as_ref()
            .and_then(|node| match node {
                RelType::Read(read) => read.base_schema.clone(),
                _ => None,
            })
            .ok_or(Error::Internal)?;
        self.source_read = Some(ReadRel {
            base_schema: Some(base_schema),
            read_type: Some(ReadType::NamedTable(NamedTable {
                names: names.clone(),
                ..Default::default()
            })),
            ..Default::default()
        });
        self.grant = Some(names.join("."));
        Ok(Normalized {
            width: layout.row.len(),
            fields,
            rel,
        })
    }

    fn relation(&mut self, rel: &Rel, needed: &BTreeSet<usize>) -> Result<Normalized> {
        match rel.rel_type.as_ref().ok_or(Error::Unsupported)? {
            RelType::Read(read) => self.read(read, needed),
            RelType::Filter(filter) => {
                let bare = FilterRel {
                    input: filter.input.clone(),
                    condition: filter.condition.clone(),
                    ..Default::default()
                };
                if filter.as_ref() != &bare {
                    return unsupported();
                }
                let condition = filter.condition.as_deref().ok_or(Error::Unsupported)?;
                let mut child_needed = needed.clone();
                collect_fields(condition, &mut child_needed)?;
                let child = self.relation(
                    filter.input.as_deref().ok_or(Error::Unsupported)?,
                    &child_needed,
                )?;
                let (condition, ty) = self.expression(condition, &child.fields)?;
                if ty != ScalarType::Boolean {
                    return unsupported();
                }
                let rel = Rel {
                    rel_type: Some(RelType::Filter(Box::new(FilterRel {
                        input: Some(Box::new(child.rel)),
                        condition: Some(Box::new(condition)),
                        ..Default::default()
                    }))),
                };
                Ok(Normalized {
                    rel,
                    width: child.width,
                    fields: child.fields,
                })
            }
            RelType::Project(project) => self.project(project, needed),
            _ => unsupported(),
        }
    }

    fn project(&mut self, project: &ProjectRel, needed: &BTreeSet<usize>) -> Result<Normalized> {
        let Some(common) = &project.common else {
            return unsupported();
        };
        let bare_common = RelCommon {
            emit_kind: common.emit_kind.clone(),
            ..Default::default()
        };
        let bare = ProjectRel {
            input: project.input.clone(),
            expressions: project.expressions.clone(),
            common: Some(bare_common),
            ..Default::default()
        };
        if project != &bare {
            return unsupported();
        }
        let Some(EmitKind::Emit(emit)) = &common.emit_kind else {
            return unsupported();
        };
        let input = project.input.as_deref().ok_or(Error::Unsupported)?;
        let input_width = relation_width(input)?;
        let output_width = emit.output_mapping.len();
        let mut outputs = Vec::with_capacity(needed.len());
        let mut expressions = Vec::with_capacity(needed.len());
        let mut child_needed = BTreeSet::new();
        for &output in needed {
            let Some(&index) = emit.output_mapping.get(output) else {
                return unsupported();
            };
            if index < 0 {
                return unsupported();
            }
            let index = index as usize;
            let expression = if index < input_width {
                col(index)
            } else if index < input_width + project.expressions.len() {
                project.expressions[index - input_width].clone()
            } else {
                return unsupported();
            };
            collect_fields(&expression, &mut child_needed)?;
            outputs.push(output);
            expressions.push(expression);
        }
        let child = self.relation(input, &child_needed)?;
        let mut lowered = Vec::with_capacity(expressions.len());
        for expression in expressions {
            let (expression, ty) = self.expression(&expression, &child.fields)?;
            if ty != ScalarType::Integer {
                return unsupported();
            }
            lowered.push(expression);
        }
        let offset = i32::try_from(child.width).map_err(|_| Error::Unsupported)?;
        let count = i32::try_from(lowered.len()).map_err(|_| Error::Unsupported)?;
        let end = offset.checked_add(count).ok_or(Error::Unsupported)?;
        let width = lowered.len();
        let rel = Rel {
            rel_type: Some(RelType::Project(Box::new(ProjectRel {
                input: Some(Box::new(child.rel)),
                expressions: lowered,
                common: Some(RelCommon {
                    emit_kind: Some(EmitKind::Emit(Emit {
                        output_mapping: (offset..end).collect(),
                    })),
                    ..Default::default()
                }),
                ..Default::default()
            }))),
        };
        let mut fields = vec![None; output_width];
        for (new, old) in outputs.into_iter().enumerate() {
            fields[old] = Some(new);
        }
        Ok(Normalized { rel, width, fields })
    }
}

fn relation_width(rel: &Rel) -> Result<usize> {
    match rel.rel_type.as_ref().ok_or(Error::Unsupported)? {
        RelType::Read(read) => read
            .base_schema
            .as_ref()
            .and_then(|schema| schema.r#struct.as_ref())
            .map(|structure| structure.types.len())
            .ok_or(Error::Unsupported),
        RelType::Filter(filter) => {
            relation_width(filter.input.as_deref().ok_or(Error::Unsupported)?)
        }
        RelType::Project(project) => match project
            .common
            .as_ref()
            .and_then(|common| common.emit_kind.as_ref())
        {
            Some(EmitKind::Emit(emit)) => Ok(emit.output_mapping.len()),
            _ => unsupported(),
        },
        _ => unsupported(),
    }
}

fn prepare(bytes: &[u8]) -> Result<Option<Prepared>> {
    let checked = validate_plan(bytes, 0).map_err(|_| Error::Internal)?;
    let source = checked.plan();
    if source.version != envelope("loom-duckdb").version
        || source.execution_behavior != envelope("loom-duckdb").execution_behavior
        || !source.expected_type_urls.is_empty()
        || source.advanced_extensions.is_some()
        || source.relations.len() != 1
        || checked
            .output_types()
            .iter()
            .any(|ty| ty != &ScalarType::Integer.ty())
    {
        return Ok(None);
    }
    let root = checked.root();
    let bare_root = RelRoot {
        input: root.input.clone(),
        names: root.names.clone(),
    };
    if root != &bare_root {
        return Ok(None);
    }
    let needed = (0..checked.output_types().len()).collect();
    let mut normalizer = Normalizer::new(source);
    let normalized =
        match normalizer.relation(root.input.as_ref().ok_or(Error::Unsupported)?, &needed) {
            Ok(normalized) => normalized,
            Err(Error::Unsupported) => return Ok(None),
            Err(error) => return Err(error),
        };
    normalizer.target.expected_type_urls = vec![record::URL.into()];
    normalizer.target.relations = vec![PlanRel {
        rel_type: Some(plan_rel::RelType::Root(RelRoot {
            input: Some(normalized.rel),
            names: root.names.clone(),
        })),
        ..Default::default()
    }];
    let plan = normalizer.target.encode_to_vec();
    if plan.len() > MAX_PLAN_BYTES {
        return Ok(None);
    }
    let handle = unsafe { loom_l2s1_load(plan.as_ptr(), plan.len()) };
    if handle.is_null() {
        return Err(Error::Internal);
    }
    loom_l2s1_close(handle);

    let source_read = normalizer.source_read.ok_or(Error::Internal)?;
    let names = match &source_read.base_schema {
        Some(schema) => schema.names.clone(),
        None => return Err(Error::Internal),
    };
    let source_plan = Plan {
        relations: vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(RelRoot {
                input: Some(Rel {
                    rel_type: Some(RelType::Read(Box::new(source_read))),
                }),
                names,
            })),
            ..Default::default()
        }],
        ..envelope("loom-duckdb")
    };
    let sql = compile_plan(
        &source_plan.encode_to_vec(),
        &[normalizer.grant.ok_or(Error::Internal)?],
        None,
        0,
    )
    .map_err(|_| Error::Internal)?;
    let sql = CString::new(sql).map_err(|_| Error::Internal)?;
    Ok(Some(Prepared { plan, sql }))
}

/// Normalize a verified bound plan for the L2S1 JIT execution provider.
/// Returns 0 for JIT, 1 for NativeFallback and 2 for invalid input or an
/// internal error. Status 0 returns canonical plan bytes and input source SQL.
/// Free non-null outputs with loom_free_bytes and loom_free_cstr.
///
/// # Safety
/// bytes must be readable for len bytes. out must be writable, exclusively
/// accessible and disjoint from the input.
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_jit_prepare(
    bytes: *const u8,
    len: usize,
    out: *mut LoomSqlResult,
) -> i32 {
    if out.is_null() {
        return 2;
    }
    out.write(LoomSqlResult::default());
    if bytes.is_null() || !(1..=LOOM_PLAN_MAX_BYTES).contains(&len) {
        return 2;
    }
    catch_unwind(|| match prepare(slice::from_raw_parts(bytes, len)) {
        Ok(Some(prepared)) => {
            (*out).len = prepared.plan.len();
            (*out).bytes = Box::into_raw(prepared.plan.into_boxed_slice()).cast();
            (*out).text = prepared.sql.into_raw();
            0
        }
        Ok(None) => 1,
        Err(_) => 2,
    })
    .unwrap_or(2)
}

#[cfg(test)]
mod tests;
