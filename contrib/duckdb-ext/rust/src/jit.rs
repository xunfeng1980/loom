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
    aggregate_function::AggregationInvocation,
    aggregate_rel::{Grouping, Measure},
    execution_behavior::VariableEvaluationMode,
    expression::{
        cast::FailureBehavior,
        field_reference::{ReferenceType, RootType},
        literal::LiteralType,
        reference_segment::ReferenceType as SegmentType,
        Cast, IfThen, RexType, ScalarFunction,
    },
    extensions::simple_extension_declaration::MappingType,
    function_argument::ArgType,
    plan_rel, r#type as ty,
    r#type::{Nullability, I32, I64},
    read_rel::{NamedTable, ReadType},
    rel::RelType,
    rel_common::{Emit, EmitKind},
    sort_field::{SortDirection, SortKind},
    AggregateFunction, AggregateRel, AggregationPhase, ExecutionBehavior, Expression, FetchRel,
    FilterRel, FunctionOption, Plan, PlanRel, ProjectRel, ReadRel, Rel, RelCommon, RelRoot,
    SortField, SortRel, Type, Version,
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
    types: Vec<Option<ScalarType>>,
}

struct Normalizer<'a> {
    source: &'a Plan,
    target: Plan,
    source_read: Option<ReadRel>,
    source_sql_read: Option<ReadRel>,
    source_columns: Vec<SourceColumn>,
    grant: Option<String>,
    dummy_input: bool,
}

#[derive(Clone, Copy)]
struct SourceColumn {
    index: usize,
    ty: ScalarType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScalarType {
    Integer,
    BigInt,
    Boolean,
    Date,
    Decimal { precision: i32, scale: i32 },
}

impl ScalarType {
    fn with_nullability(self, nullability: Nullability) -> Type {
        let nullability = nullability as i32;
        let kind = match self {
            Self::Integer => substrait_prost::r#type::Kind::I32(I32 {
                nullability,
                ..Default::default()
            }),
            Self::BigInt => substrait_prost::r#type::Kind::I64(I64 {
                nullability,
                ..Default::default()
            }),
            Self::Boolean => {
                substrait_prost::r#type::Kind::Bool(substrait_prost::r#type::Boolean {
                    nullability,
                    ..Default::default()
                })
            }
            Self::Date => substrait_prost::r#type::Kind::I32(I32 {
                nullability,
                ..Default::default()
            }),
            Self::Decimal { .. } => substrait_prost::r#type::Kind::I64(I64 {
                nullability,
                ..Default::default()
            }),
        };
        Type { kind: Some(kind) }
    }

    fn ty(self) -> Type {
        self.with_nullability(Nullability::Required)
    }

    fn nullable(self) -> Type {
        self.with_nullability(Nullability::Nullable)
    }
}

fn scalar_type(ty: &Type) -> Option<ScalarType> {
    if ty == &ScalarType::Integer.ty() {
        Some(ScalarType::Integer)
    } else if ty == &ScalarType::BigInt.ty() {
        Some(ScalarType::BigInt)
    } else if let Some(kind) = &ty.kind {
        match kind {
            ty::Kind::Date(inner) if inner.nullability == Nullability::Required as i32 => {
                Some(ScalarType::Date)
            }
            ty::Kind::Decimal(inner)
                if inner.nullability == Nullability::Required as i32
                    && (1..=18).contains(&inner.precision)
                    && (0..=inner.precision).contains(&inner.scale) =>
            {
                Some(ScalarType::Decimal {
                    precision: inner.precision,
                    scale: inner.scale,
                })
            }
            _ => None,
        }
    } else {
        None
    }
}

fn decimal_type(ty: &Type, nullable: bool) -> Option<(i32, i32)> {
    let Some(ty::Kind::Decimal(decimal)) = &ty.kind else {
        return None;
    };
    let expected = if nullable {
        Nullability::Nullable
    } else {
        Nullability::Required
    } as i32;
    (decimal.nullability == expected
        && (1..=38).contains(&decimal.precision)
        && (0..=decimal.precision).contains(&decimal.scale))
    .then_some((decimal.precision, decimal.scale))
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

fn bare_bigint_literal(expression: &Expression) -> Option<i64> {
    let Some(RexType::Literal(literal)) = &expression.rex_type else {
        return None;
    };
    let Some(LiteralType::I64(value)) = literal.literal_type else {
        return None;
    };
    (expression == &lit(LiteralType::I64(value))).then_some(value)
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

fn decimal_literal(expression: &Expression) -> Option<(i64, i32, i32)> {
    let Some(RexType::Literal(literal)) = &expression.rex_type else {
        return None;
    };
    let Some(LiteralType::Decimal(decimal)) = &literal.literal_type else {
        return None;
    };
    if decimal.value.len() != 16 {
        return None;
    }
    let value = i128::from_le_bytes(decimal.value.clone().try_into().ok()?);
    let value = i64::try_from(value).ok()?;
    (expression == &lit(LiteralType::Decimal(decimal.clone()))
        && (1..=38).contains(&decimal.precision)
        && (0..=decimal.precision).contains(&decimal.scale))
    .then_some((value, decimal.precision, decimal.scale))
}

fn collect_fields(expression: &Expression, fields: &mut BTreeSet<usize>) -> Result<()> {
    if let Some(index) = direct_field(expression) {
        fields.insert(index);
        return Ok(());
    }
    if integer_literal(expression).is_some()
        || decimal_literal(expression).is_some()
        || matches!(
            expression.rex_type.as_ref(),
            Some(RexType::Literal(substrait_prost::expression::Literal {
                literal_type: Some(LiteralType::Date(_)),
                ..
            }))
        )
    {
        return Ok(());
    }
    if let Some(RexType::Cast(cast)) = &expression.rex_type {
        return collect_fields(cast.input.as_deref().ok_or(Error::Unsupported)?, fields);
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
            "extension:io.substrait:functions_aggregate_generic" => "aggregate_generic",
            "extension:io.substrait:functions_arithmetic" => "arithmetic",
            "extension:io.substrait:functions_arithmetic_decimal" => "arithmetic_decimal",
            "extension:io.substrait:functions_comparison" => "comparison",
            "extension:io.substrait:functions_boolean" => "boolean",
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

fn decimal_scale_up(plan: &mut Plan, value: Expression, scale: i32) -> Result<Expression> {
    if scale == 0 {
        return Ok(value);
    }
    let factor = 10_i64.checked_pow(scale as u32).ok_or(Error::Unsupported)?;
    Ok(Expression {
        rex_type: Some(RexType::ScalarFunction(ScalarFunction {
            function_reference: declare(plan, "arithmetic", "multiply:i64_i64"),
            arguments: vec![arg(value), arg(lit(LiteralType::I64(factor)))],
            options: checked_overflow(),
            output_type: Some(ScalarType::BigInt.ty()),
        })),
    })
}

fn decimal_precision_guard(
    plan: &mut Plan,
    value: Expression,
    precision: i32,
) -> Result<Expression> {
    if precision >= 19 {
        return Ok(value);
    }
    let maximum = 10_i64
        .checked_pow(precision as u32)
        .and_then(|limit| limit.checked_sub(1))
        .ok_or(Error::Unsupported)?;
    let minimum = -maximum;
    let output = ScalarType::BigInt.ty();
    let mut comparison = |name: &str, right: i64| Expression {
        rex_type: Some(RexType::ScalarFunction(ScalarFunction {
            function_reference: declare(plan, "comparison", name),
            arguments: vec![arg(value.clone()), arg(lit(LiteralType::I64(right)))],
            options: vec![],
            output_type: Some(ScalarType::Boolean.ty()),
        })),
    };
    let above = comparison("gt:any_any", maximum);
    let below = comparison("lt:any_any", minimum);
    let outside = Expression {
        rex_type: Some(RexType::ScalarFunction(ScalarFunction {
            function_reference: declare(plan, "boolean", "or:bool"),
            arguments: vec![arg(above), arg(below)],
            options: vec![],
            output_type: Some(ScalarType::Boolean.ty()),
        })),
    };
    let overflow = Expression {
        rex_type: Some(RexType::ScalarFunction(ScalarFunction {
            function_reference: declare(plan, "arithmetic", "multiply:i64_i64"),
            arguments: vec![
                arg(lit(LiteralType::I64(i64::MAX))),
                arg(lit(LiteralType::I64(2))),
            ],
            options: checked_overflow(),
            output_type: Some(output.clone()),
        })),
    };
    Ok(Expression {
        rex_type: Some(RexType::IfThen(Box::new(IfThen {
            ifs: vec![substrait_prost::expression::if_then::IfClause {
                r#if: Some(outside),
                then: Some(overflow),
            }],
            r#else: Some(Box::new(value)),
        }))),
    })
}

impl<'a> Normalizer<'a> {
    fn new(source: &'a Plan) -> Self {
        Self {
            source,
            target: envelope(PRODUCER),
            source_read: None,
            source_sql_read: None,
            source_columns: vec![],
            grant: None,
            dummy_input: false,
        }
    }

    fn expression(
        &mut self,
        expression: &Expression,
        fields: &[Option<usize>],
        types: &[Option<ScalarType>],
    ) -> Result<(Expression, ScalarType)> {
        if let Some(index) = direct_field(expression) {
            let (Some(index), Some(ty)) = (
                fields.get(index).copied().flatten(),
                types.get(index).copied().flatten(),
            ) else {
                return unsupported();
            };
            return Ok((col(index), ty));
        }
        if let Some(value) = integer_literal(expression) {
            return Ok((lit(LiteralType::I32(value)), ScalarType::Integer));
        }
        if let Some(RexType::Literal(literal)) = &expression.rex_type {
            if let Some(LiteralType::Date(days)) = literal.literal_type {
                return Ok((lit(LiteralType::I32(days)), ScalarType::Date));
            }
        }
        if let Some((value, precision, scale)) = decimal_literal(expression) {
            return Ok((
                lit(LiteralType::I64(value)),
                ScalarType::Decimal { precision, scale },
            ));
        }
        if let Some(RexType::Cast(cast)) = &expression.rex_type {
            let input = cast.input.as_deref().ok_or(Error::Unsupported)?;
            let target = cast.r#type.as_ref().ok_or(Error::Unsupported)?;
            let (value, source) = self.expression(input, fields, types)?;
            if decimal_type(target, false).is_some() {
                let (precision, scale) = decimal_type(target, false).unwrap();
                let source_scale = match source {
                    ScalarType::Decimal {
                        scale: source_scale,
                        ..
                    } => source_scale,
                    ScalarType::Integer | ScalarType::BigInt => 0,
                    _ => return unsupported(),
                };
                if scale < source_scale {
                    return unsupported();
                }
                let value = if source == ScalarType::Integer {
                    if let Some(value) = integer_literal(input) {
                        // Avoid a redundant widening cast for integer literals;
                        // the common JIT already accepts the exact i64 value.
                        lit(LiteralType::I64(i64::from(value)))
                    } else {
                        Expression {
                            rex_type: Some(RexType::Cast(Box::new(Cast {
                                input: Some(Box::new(value)),
                                r#type: Some(ScalarType::BigInt.ty()),
                                failure_behavior: FailureBehavior::ThrowException as i32,
                            }))),
                        }
                    }
                } else {
                    value
                };
                let value = decimal_scale_up(&mut self.target, value, scale - source_scale)?;
                let value = decimal_precision_guard(&mut self.target, value, precision)?;
                return Ok((value, ScalarType::Decimal { precision, scale }));
            }
            if matches!(target.kind, Some(ty::Kind::Date(_)))
                && source == ScalarType::Date
                && decimal_type(target, false).is_none()
            {
                return Ok((value, source));
            }
            return unsupported();
        }
        let Some(RexType::ScalarFunction(function)) = &expression.rex_type else {
            return unsupported();
        };
        let (library, signature) = function_definition(self.source, function.function_reference)?;
        if (library, signature) == ("comparison", "between:any_any_any") {
            if function.arguments.len() != 3
                || !function.options.is_empty()
                || function.output_type.as_ref() != Some(&ScalarType::Boolean.ty())
            {
                return unsupported();
            }
            let mut lowered = Vec::with_capacity(3);
            let mut lowered_types = Vec::with_capacity(3);
            for argument in &function.arguments {
                let Some(ArgType::Value(value)) = &argument.arg_type else {
                    return unsupported();
                };
                let (value, ty) = self.expression(value, fields, types)?;
                lowered.push(value);
                lowered_types.push(ty);
            }
            if lowered_types[0] != lowered_types[1] || lowered_types[0] != lowered_types[2] {
                return unsupported();
            }
            let boolean = ScalarType::Boolean.ty();
            let mut call = |name: &str, arguments| Expression {
                rex_type: Some(RexType::ScalarFunction(ScalarFunction {
                    function_reference: declare(&mut self.target, "comparison", name),
                    arguments,
                    options: vec![],
                    output_type: Some(boolean.clone()),
                })),
            };
            let gte = call(
                "gte:any_any",
                vec![arg(lowered[0].clone()), arg(lowered[1].clone())],
            );
            let lte = call(
                "lte:any_any",
                vec![arg(lowered[0].clone()), arg(lowered[2].clone())],
            );
            return Ok((
                Expression {
                    rex_type: Some(RexType::ScalarFunction(ScalarFunction {
                        function_reference: declare(&mut self.target, "boolean", "and:bool"),
                        arguments: vec![arg(gte), arg(lte)],
                        options: vec![],
                        output_type: Some(boolean),
                    })),
                },
                ScalarType::Boolean,
            ));
        }
        if matches!((library, signature), ("boolean", "and:bool" | "or:bool")) {
            if function.arguments.len() < 2
                || !function.options.is_empty()
                || function.output_type.as_ref() != Some(&ScalarType::Boolean.ty())
            {
                return unsupported();
            }
            let mut lowered = Vec::with_capacity(function.arguments.len());
            for argument in &function.arguments {
                let Some(ArgType::Value(value)) = &argument.arg_type else {
                    return unsupported();
                };
                let (value, ty) = self.expression(value, fields, types)?;
                if ty != ScalarType::Boolean {
                    return unsupported();
                }
                lowered.push(value);
            }
            let mut lowered = lowered.into_iter();
            let mut value = lowered.next().ok_or(Error::Unsupported)?;
            for next in lowered {
                value = Expression {
                    rex_type: Some(RexType::ScalarFunction(ScalarFunction {
                        function_reference: declare(&mut self.target, library, signature),
                        arguments: vec![arg(value), arg(next)],
                        options: vec![],
                        output_type: Some(ScalarType::Boolean.ty()),
                    })),
                };
            }
            return Ok((value, ScalarType::Boolean));
        }
        let operation = signature.split_once(':').map(|parts| parts.0);
        let integer_arithmetic = matches!(
            (library, signature),
            (
                "arithmetic",
                "add:i32_i32" | "subtract:i32_i32" | "multiply:i32_i32"
            )
        );
        let decimal_arithmetic = library == "arithmetic_decimal"
            && signature == format!("{}:dec_dec", operation.unwrap_or_default());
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
        let boolean_logic = matches!((library, signature), ("boolean", "and:bool" | "or:bool"));
        if (!integer_arithmetic && !decimal_arithmetic && !comparison && !boolean_logic)
            || function.arguments.len() != 2
        {
            return unsupported();
        }
        if ((integer_arithmetic || decimal_arithmetic)
            && !function.options.is_empty()
            && function.options != checked_overflow())
            || (comparison && !function.options.is_empty())
        {
            return unsupported();
        }
        let mut arguments = Vec::with_capacity(2);
        let mut argument_types = Vec::with_capacity(2);
        for argument in &function.arguments {
            let Some(ArgType::Value(value)) = &argument.arg_type else {
                return unsupported();
            };
            let (value, ty) = self.expression(value, fields, types)?;
            arguments.push(arg(value));
            argument_types.push(ty);
        }
        let (result_type, target_library, target_signature) = if integer_arithmetic {
            if argument_types != [ScalarType::Integer, ScalarType::Integer]
                || function.output_type.as_ref() != Some(&ScalarType::Integer.ty())
            {
                return unsupported();
            }
            (ScalarType::Integer, library, signature.to_owned())
        } else if decimal_arithmetic {
            let (precision, scale) = decimal_type(
                function.output_type.as_ref().ok_or(Error::Unsupported)?,
                false,
            )
            .ok_or(Error::Unsupported)?;
            let [ScalarType::Decimal { scale: left, .. }, ScalarType::Decimal { scale: right, .. }] =
                argument_types.as_slice()
            else {
                return unsupported();
            };
            if (operation == Some("multiply") && *left + *right != scale)
                || (operation != Some("multiply") && (*left != scale || *right != scale))
            {
                return unsupported();
            }
            (
                ScalarType::Decimal { precision, scale },
                "arithmetic",
                format!("{}:i64_i64", operation.unwrap()),
            )
        } else {
            if argument_types[0] != argument_types[1]
                || function.output_type.as_ref() != Some(&ScalarType::Boolean.ty())
            {
                return unsupported();
            }
            (ScalarType::Boolean, library, signature.to_owned())
        };
        let options = (integer_arithmetic || decimal_arithmetic)
            .then(checked_overflow)
            .unwrap_or_default();
        Ok((
            Expression {
                rex_type: Some(RexType::ScalarFunction(ScalarFunction {
                    function_reference: declare(
                        &mut self.target,
                        target_library,
                        target_signature.as_str(),
                    ),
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
        if schema.names.len() != structure.types.len() {
            return unsupported();
        }
        self.source_sql_read = Some(read.clone());
        self.dummy_input = needed.is_empty();
        let mut retained = Vec::with_capacity(needed.len().max(1));
        let mut fields = vec![None; structure.types.len()];
        for (new, &old) in needed.iter().enumerate() {
            let ty = structure
                .types
                .get(old)
                .and_then(scalar_type)
                .ok_or(Error::Unsupported)?;
            let name = schema.names.get(old).ok_or(Error::Unsupported)?.clone();
            fields[old] = Some(new);
            self.source_columns.push(SourceColumn { index: old, ty });
            retained.push(RecordField {
                name,
                kind: match ty {
                    ScalarType::BigInt | ScalarType::Decimal { .. } => {
                        record_field::Kind::S8le as i32
                    }
                    _ => record_field::Kind::S4le as i32,
                },
                ..Default::default()
            });
        }
        if retained.is_empty() {
            retained.push(RecordField {
                name: "__loom_count".into(),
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
        let types = structure.types.iter().map(scalar_type).collect();
        Ok(Normalized {
            width: layout.row.len(),
            fields,
            types,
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
                let (condition, ty) = self.expression(condition, &child.fields, &child.types)?;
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
                    types: child.types,
                })
            }
            RelType::Project(project) => self.project(project, needed),
            RelType::Aggregate(aggregate) => self.aggregate(aggregate, needed),
            RelType::Sort(sort) => self.sort(sort, needed),
            RelType::Fetch(fetch) => self.fetch(fetch, needed),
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
        if matches!(input.rel_type, Some(RelType::Aggregate(_))) {
            child_needed.extend(0..input_width);
        }
        let mut child = self.relation(input, &child_needed)?;
        let mut lowered = Vec::with_capacity(expressions.len());
        let mut lowered_types = Vec::with_capacity(expressions.len());
        for expression in expressions {
            let (expression, ty) = self.expression(&expression, &child.fields, &child.types)?;
            if ty == ScalarType::Boolean {
                return unsupported();
            }
            lowered.push(expression);
            lowered_types.push(ty);
        }
        let width = lowered.len();
        let direct_mapping = lowered
            .iter()
            .map(|expression| direct_field(expression).and_then(|index| i32::try_from(index).ok()))
            .collect::<Option<Vec<_>>>();
        let collapse =
            direct_mapping.is_some() && matches!(child.rel.rel_type, Some(RelType::Aggregate(_)));
        let rel = if collapse {
            let Some(RelType::Aggregate(aggregate)) = &mut child.rel.rel_type else {
                unreachable!()
            };
            aggregate
                .common
                .as_mut()
                .ok_or(Error::Unsupported)?
                .emit_kind = Some(EmitKind::Emit(Emit {
                output_mapping: direct_mapping.ok_or(Error::Unsupported)?,
            }));
            child.rel
        } else {
            let offset = i32::try_from(child.width).map_err(|_| Error::Unsupported)?;
            let count = i32::try_from(lowered.len()).map_err(|_| Error::Unsupported)?;
            let end = offset.checked_add(count).ok_or(Error::Unsupported)?;
            Rel {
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
            }
        };
        let mut fields = vec![None; output_width];
        let mut types = vec![None; output_width];
        for (new, (old, ty)) in outputs.into_iter().zip(lowered_types).enumerate() {
            fields[old] = Some(new);
            types[old] = Some(ty);
        }
        Ok(Normalized {
            rel,
            width,
            fields,
            types,
        })
    }

    fn aggregate(
        &mut self,
        aggregate: &AggregateRel,
        needed: &BTreeSet<usize>,
    ) -> Result<Normalized> {
        let bare = AggregateRel {
            input: aggregate.input.clone(),
            grouping_expressions: aggregate.grouping_expressions.clone(),
            groupings: aggregate.groupings.clone(),
            measures: aggregate.measures.clone(),
            ..Default::default()
        };
        if aggregate != &bare {
            return unsupported();
        }
        let width = aggregate.grouping_expressions.len() + aggregate.measures.len();
        if needed.iter().copied().ne(0..width) {
            return unsupported();
        }
        let references = (0..aggregate.grouping_expressions.len() as u32).collect::<Vec<_>>();
        if aggregate.groupings.len() != 1
            || aggregate.groupings[0].expression_references != references
        {
            return unsupported();
        }

        let mut child_needed = BTreeSet::new();
        for expression in &aggregate.grouping_expressions {
            collect_fields(expression, &mut child_needed)?;
        }
        for measure in &aggregate.measures {
            let bare = Measure {
                measure: measure.measure.clone(),
                filter: None,
            };
            if measure != &bare {
                return unsupported();
            }
            let function = measure.measure.as_ref().ok_or(Error::Unsupported)?;
            let bare = AggregateFunction {
                function_reference: function.function_reference,
                arguments: function.arguments.clone(),
                output_type: function.output_type.clone(),
                phase: function.phase,
                invocation: function.invocation,
                ..Default::default()
            };
            if function != &bare
                || function.phase != AggregationPhase::InitialToResult as i32
                || function.invocation != AggregationInvocation::All as i32
            {
                return unsupported();
            }
            for argument in &function.arguments {
                let Some(ArgType::Value(value)) = &argument.arg_type else {
                    return unsupported();
                };
                collect_fields(value, &mut child_needed)?;
            }
        }
        let child = self.relation(
            aggregate.input.as_deref().ok_or(Error::Unsupported)?,
            &child_needed,
        )?;
        let mut grouping_expressions = Vec::with_capacity(aggregate.grouping_expressions.len());
        let mut types = Vec::with_capacity(width);
        for expression in &aggregate.grouping_expressions {
            let (expression, ty) = self.expression(expression, &child.fields, &child.types)?;
            if ty != ScalarType::Integer {
                return unsupported();
            }
            grouping_expressions.push(expression);
            types.push(Some(ty));
        }

        let mut measures = Vec::with_capacity(aggregate.measures.len());
        for measure in &aggregate.measures {
            let function = measure.measure.as_ref().ok_or(Error::Unsupported)?;
            let (library, signature) =
                function_definition(self.source, function.function_reference)?;
            if library == "arithmetic_decimal" && signature == "sum:dec" {
                if function.arguments.len() != 1 {
                    return unsupported();
                }
                let (precision, scale) = decimal_type(
                    function.output_type.as_ref().ok_or(Error::Unsupported)?,
                    true,
                )
                .ok_or(Error::Unsupported)?;
                if precision != 38 {
                    return unsupported();
                }
                let Some(ArgType::Value(value)) = function.arguments[0].arg_type.as_ref() else {
                    return unsupported();
                };
                let (value, ty) = self.expression(value, &child.fields, &child.types)?;
                let ScalarType::Decimal {
                    scale: input_scale, ..
                } = ty
                else {
                    return unsupported();
                };
                if input_scale != scale {
                    return unsupported();
                }
                let function = AggregateFunction {
                    function_reference: declare(&mut self.target, "arithmetic", "sum:i64"),
                    arguments: vec![arg(value)],
                    output_type: Some(ScalarType::BigInt.nullable()),
                    phase: AggregationPhase::InitialToResult as i32,
                    ..Default::default()
                };
                measures.push(Measure {
                    measure: Some(function),
                    filter: None,
                });
                types.push(Some(ScalarType::BigInt));
                continue;
            }
            let (result_type, nullable) = match (library, signature) {
                ("aggregate_generic", "count:") if function.arguments.is_empty() => {
                    (ScalarType::BigInt, false)
                }
                ("aggregate_generic", "count:any")
                | ("arithmetic", "min:i32")
                | ("arithmetic", "max:i32")
                    if function.arguments.len() == 1 =>
                {
                    let nullable = library == "arithmetic";
                    (
                        if nullable {
                            ScalarType::Integer
                        } else {
                            ScalarType::BigInt
                        },
                        nullable,
                    )
                }
                _ => return unsupported(),
            };
            let source_type = if nullable {
                result_type.nullable()
            } else {
                result_type.ty()
            };
            if function.output_type.as_ref() != Some(&source_type) {
                return unsupported();
            }
            let mut arguments = Vec::with_capacity(function.arguments.len());
            for argument in &function.arguments {
                let Some(ArgType::Value(value)) = &argument.arg_type else {
                    return unsupported();
                };
                let (value, ty) = self.expression(value, &child.fields, &child.types)?;
                if ty == ScalarType::BigInt
                    || (library == "arithmetic" && ty != ScalarType::Integer)
                {
                    return unsupported();
                }
                arguments.push(arg(value));
            }
            let function = AggregateFunction {
                function_reference: declare(&mut self.target, library, signature),
                arguments,
                output_type: Some(source_type),
                phase: AggregationPhase::InitialToResult as i32,
                ..Default::default()
            };
            measures.push(Measure {
                measure: Some(function),
                filter: None,
            });
            types.push(Some(result_type));
        }
        let output_mapping = (0..i32::try_from(width).map_err(|_| Error::Unsupported)?).collect();
        let groupings = if grouping_expressions.is_empty() {
            vec![]
        } else {
            vec![Grouping {
                expression_references: references,
            }]
        };
        let rel = Rel {
            rel_type: Some(RelType::Aggregate(Box::new(AggregateRel {
                input: Some(Box::new(child.rel)),
                grouping_expressions,
                groupings,
                measures,
                common: Some(RelCommon {
                    emit_kind: Some(EmitKind::Emit(Emit { output_mapping })),
                    ..Default::default()
                }),
                ..Default::default()
            }))),
        };
        Ok(Normalized {
            rel,
            width,
            fields: (0..width).map(Some).collect(),
            types,
        })
    }

    fn sort(&mut self, sort: &SortRel, needed: &BTreeSet<usize>) -> Result<Normalized> {
        let bare = SortRel {
            input: sort.input.clone(),
            sorts: sort.sorts.clone(),
            ..Default::default()
        };
        if sort != &bare || sort.sorts.is_empty() {
            return unsupported();
        }
        let mut child_needed = needed.clone();
        for field in &sort.sorts {
            collect_fields(
                field.expr.as_ref().ok_or(Error::Unsupported)?,
                &mut child_needed,
            )?;
        }
        let child = self.relation(
            sort.input.as_deref().ok_or(Error::Unsupported)?,
            &child_needed,
        )?;
        let mut helpers = Vec::new();
        let mut sorts = Vec::with_capacity(sort.sorts.len());
        for field in &sort.sorts {
            let expression = field.expr.as_ref().ok_or(Error::Unsupported)?;
            let (expression, _) = self.expression(expression, &child.fields, &child.types)?;
            let index = if let Some(index) = direct_field(&expression) {
                index
            } else {
                if matches!(child.rel.rel_type, Some(RelType::Aggregate(_))) {
                    return unsupported();
                }
                let index = child.width + helpers.len();
                helpers.push(expression);
                index
            };
            let direction = match field.sort_kind {
                Some(SortKind::Direction(direction)) => match SortDirection::try_from(direction) {
                    Ok(
                        SortDirection::AscNullsFirst
                        | SortDirection::AscNullsLast
                        | SortDirection::DescNullsFirst
                        | SortDirection::DescNullsLast,
                    ) => direction,
                    _ => return unsupported(),
                },
                _ => return unsupported(),
            };
            sorts.push(SortField {
                expr: Some(col(index)),
                sort_kind: Some(SortKind::Direction(direction)),
            });
        }
        let input = if helpers.is_empty() {
            child.rel
        } else {
            let mut expressions = (0..child.width).map(col).collect::<Vec<_>>();
            expressions.extend(helpers);
            let offset = i32::try_from(child.width).map_err(|_| Error::Unsupported)?;
            let count = i32::try_from(expressions.len()).map_err(|_| Error::Unsupported)?;
            Rel {
                rel_type: Some(RelType::Project(Box::new(ProjectRel {
                    input: Some(Box::new(child.rel)),
                    expressions,
                    common: Some(RelCommon {
                        emit_kind: Some(EmitKind::Emit(Emit {
                            output_mapping: (offset..offset + count).collect(),
                        })),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))),
            }
        };
        let sorted = Rel {
            rel_type: Some(RelType::Sort(Box::new(SortRel {
                input: Some(Box::new(input)),
                sorts,
                ..Default::default()
            }))),
        };
        let sorted_width = relation_width(&sorted)?;
        let rel = if child.width == sorted_width {
            sorted
        } else {
            let offset = i32::try_from(sorted_width).map_err(|_| Error::Unsupported)?;
            Rel {
                rel_type: Some(RelType::Project(Box::new(ProjectRel {
                    input: Some(Box::new(sorted)),
                    expressions: (0..child.width).map(col).collect(),
                    common: Some(RelCommon {
                        emit_kind: Some(EmitKind::Emit(Emit {
                            output_mapping: (offset..offset + child.width as i32).collect(),
                        })),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))),
            }
        };
        Ok(Normalized {
            rel,
            width: child.width,
            fields: child.fields,
            types: child.types,
        })
    }

    fn fetch(&mut self, fetch: &FetchRel, needed: &BTreeSet<usize>) -> Result<Normalized> {
        let bare = FetchRel {
            input: fetch.input.clone(),
            count_expr: fetch.count_expr.clone(),
            offset_expr: fetch.offset_expr.clone(),
            ..Default::default()
        };
        if fetch != &bare {
            return unsupported();
        }
        let count = fetch
            .count_expr
            .as_deref()
            .and_then(bare_bigint_literal)
            .filter(|count| *count >= 0)
            .ok_or(Error::Unsupported)?;
        let offset = fetch
            .offset_expr
            .as_deref()
            .and_then(bare_bigint_literal)
            .filter(|offset| *offset >= 0)
            .ok_or(Error::Unsupported)?;
        let child = self.relation(fetch.input.as_deref().ok_or(Error::Unsupported)?, needed)?;
        Ok(Normalized {
            rel: Rel {
                rel_type: Some(RelType::Fetch(Box::new(FetchRel {
                    input: Some(Box::new(child.rel)),
                    count_expr: Some(Box::new(lit(LiteralType::I64(count)))),
                    offset_expr: Some(Box::new(lit(LiteralType::I64(offset)))),
                    ..Default::default()
                }))),
            },
            width: child.width,
            fields: child.fields,
            types: child.types,
        })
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
        RelType::Aggregate(aggregate) => match aggregate
            .common
            .as_ref()
            .and_then(|common| common.emit_kind.as_ref())
        {
            Some(EmitKind::Emit(emit)) => Ok(emit.output_mapping.len()),
            None => Ok(aggregate.grouping_expressions.len() + aggregate.measures.len()),
            _ => unsupported(),
        },
        RelType::Sort(sort) => relation_width(sort.input.as_deref().ok_or(Error::Unsupported)?),
        RelType::Fetch(fetch) => relation_width(fetch.input.as_deref().ok_or(Error::Unsupported)?),
        _ => unsupported(),
    }
}

fn needs_finalization(rel: &Rel) -> bool {
    match &rel.rel_type {
        Some(RelType::Aggregate(_) | RelType::Sort(_) | RelType::Fetch(_)) => true,
        Some(RelType::Filter(filter)) => filter.input.as_deref().is_some_and(needs_finalization),
        Some(RelType::Project(project)) => project.input.as_deref().is_some_and(needs_finalization),
        _ => false,
    }
}

fn contains_sort_or_fetch(rel: &Rel) -> bool {
    match &rel.rel_type {
        Some(RelType::Sort(_) | RelType::Fetch(_)) => true,
        Some(RelType::Read(_)) | None => false,
        Some(RelType::Filter(filter)) => {
            filter.input.as_deref().is_some_and(contains_sort_or_fetch)
        }
        Some(RelType::Project(project)) => {
            project.input.as_deref().is_some_and(contains_sort_or_fetch)
        }
        Some(RelType::Aggregate(aggregate)) => aggregate
            .input
            .as_deref()
            .is_some_and(contains_sort_or_fetch),
        _ => false,
    }
}

fn quote_identifier(name: &str) -> Result<String> {
    if name.is_empty() || name.contains('\0') {
        return unsupported();
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

fn packed_source_sql(
    read: &ReadRel,
    columns: &[SourceColumn],
    aliases: &[String],
) -> Result<String> {
    let Some(ReadType::NamedTable(table)) = &read.read_type else {
        return unsupported();
    };
    let schema = read.base_schema.as_ref().ok_or(Error::Unsupported)?;
    let structure = schema.r#struct.as_ref().ok_or(Error::Unsupported)?;
    if columns.len() != aliases.len() || columns.len() > structure.types.len() {
        return unsupported();
    }
    let table = table
        .names
        .iter()
        .map(|name| quote_identifier(name))
        .collect::<Result<Vec<_>>>()?
        .join(".");
    let mut projections = Vec::with_capacity(columns.len());
    for (column, alias) in columns.iter().zip(aliases) {
        let name = schema.names.get(column.index).ok_or(Error::Unsupported)?;
        let source = quote_identifier(name)?;
        let ty = structure
            .types
            .get(column.index)
            .ok_or(Error::Unsupported)?;
        if scalar_type(ty) != Some(column.ty) {
            return unsupported();
        }
        let type_name = match column.ty {
            ScalarType::Integer => "INTEGER".into(),
            ScalarType::BigInt => "BIGINT".into(),
            ScalarType::Date => "DATE".into(),
            ScalarType::Decimal { precision, scale } => {
                format!("DECIMAL({precision},{scale})")
            }
            _ => return unsupported(),
        };
        let value = match column.ty {
            ScalarType::Date => format!("CAST(({source} - DATE '1970-01-01') AS INTEGER)"),
            ScalarType::Decimal { scale, .. } => {
                let factor = 10_i128
                    .checked_pow(scale as u32)
                    .ok_or(Error::Unsupported)?;
                format!(
                    "CAST({source} * CAST({factor} AS DECIMAL({},0)) AS BIGINT)",
                    scale + 1
                )
            }
            _ => source.clone(),
        };
        let alias = quote_identifier(alias)?;
        projections.push(format!(
            "CASE WHEN typeof({source}) = '{type_name}' AND {source} IS NOT NULL \
             THEN {value} ELSE NULL END AS {alias}"
        ));
    }
    Ok(format!("SELECT {} FROM {table}", projections.join(", ")))
}

fn output_type_name(ty: &Type) -> Result<String> {
    match ty.kind.as_ref().ok_or(Error::Unsupported)? {
        ty::Kind::I32(_) => Ok("INTEGER".into()),
        ty::Kind::I64(_) => Ok("BIGINT".into()),
        ty::Kind::Date(_) => Ok("DATE".into()),
        ty::Kind::Decimal(decimal) => {
            Ok(format!("DECIMAL({},{})", decimal.precision, decimal.scale))
        }
        _ => unsupported(),
    }
}

fn prepare_impl(bytes: &[u8], check_target: bool) -> Result<Option<Prepared>> {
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
            .any(|ty| output_type_name(ty).is_err())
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
    if check_target {
        let handle = unsafe { loom_l2s1_load(plan.as_ptr(), plan.len()) };
        if handle.is_null() {
            if root.input.as_ref().is_some_and(contains_sort_or_fetch) {
                return Ok(None);
            }
            return Err(Error::Internal);
        }
        loom_l2s1_close(handle);
    }

    let source_read = normalizer.source_read.ok_or(Error::Internal)?;
    let source_plan = envelope("loom-duckdb");
    let mut packed_sql = None;
    let (input, names) = if normalizer.dummy_input {
        let source_sql_read = normalizer.source_sql_read.ok_or(Error::Internal)?;
        (
            Rel {
                rel_type: Some(RelType::Project(Box::new(ProjectRel {
                    input: Some(Box::new(Rel {
                        rel_type: Some(RelType::Read(Box::new(source_sql_read))),
                    })),
                    expressions: vec![lit(LiteralType::I32(0))],
                    common: Some(RelCommon {
                        emit_kind: Some(EmitKind::Emit(Emit {
                            output_mapping: vec![0],
                        })),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))),
            },
            vec!["__loom_count".into()],
        )
    } else {
        let names = match &source_read.base_schema {
            Some(schema) => schema.names.clone(),
            None => return Err(Error::Internal),
        };
        let requires_projection = normalizer
            .source_columns
            .iter()
            .any(|column| matches!(column.ty, ScalarType::Date | ScalarType::Decimal { .. }));
        if requires_projection {
            let source_sql_read = normalizer.source_sql_read.ok_or(Error::Internal)?;
            packed_sql = Some(packed_source_sql(
                &source_sql_read,
                &normalizer.source_columns,
                &names,
            )?);
        }
        let input = Rel {
            rel_type: Some(RelType::Read(Box::new(source_read))),
        };
        (input, names)
    };
    let source_plan = Plan {
        relations: vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(RelRoot {
                input: Some(input),
                names,
            })),
            ..Default::default()
        }],
        ..source_plan
    };
    let sql = if let Some(sql) = packed_sql {
        sql
    } else {
        compile_plan(
            &source_plan.encode_to_vec(),
            &[normalizer.grant.ok_or(Error::Internal)?],
            None,
            0,
        )
        .map_err(|_| Error::Internal)?
    };
    let sql = CString::new(sql).map_err(|_| Error::Internal)?;
    Ok(Some(Prepared { plan, sql }))
}

fn prepare(bytes: &[u8]) -> Result<Option<Prepared>> {
    prepare_impl(bytes, true)
}

#[cfg(test)]
fn prepare_without_target_check(bytes: &[u8]) -> Result<Option<Prepared>> {
    prepare_impl(bytes, false)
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

/// Return canonical DuckDB output type names as newline-separated text.
/// Returns 0 on success, 1 for an unsupported output type and 2 for invalid input.
/// Free a non-null text result with loom_free_cstr.
///
/// # Safety
/// bytes must be readable for len bytes. out must be writable, exclusively
/// accessible and disjoint from the input.
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_jit_output_types(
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
    catch_unwind(|| {
        let checked = match validate_plan(slice::from_raw_parts(bytes, len), 0) {
            Ok(checked) => checked,
            Err(_) => return 2,
        };
        let names = match checked
            .output_types()
            .iter()
            .map(output_type_name)
            .collect::<Result<Vec<_>>>()
        {
            Ok(names) => names,
            Err(Error::Unsupported) => return 1,
            Err(Error::Internal) => return 2,
        };
        match CString::new(names.join("\n")) {
            Ok(names) => {
                (*out).text = names.into_raw();
                0
            }
            Err(_) => 2,
        }
    })
    .unwrap_or(2)
}

/// Return 1 when a normalized plan needs whole-input finalization, 0 for a
/// row-window plan, and -1 for invalid input.
///
/// # Safety
/// bytes must be readable for len bytes.
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_jit_needs_finalization(bytes: *const u8, len: usize) -> i32 {
    if bytes.is_null() || !(1..=MAX_PLAN_BYTES).contains(&len) {
        return -1;
    }
    catch_unwind(|| {
        let plan = match Plan::decode(slice::from_raw_parts(bytes, len)) {
            Ok(plan) => plan,
            Err(_) => return -1,
        };
        let finalized = plan.relations.iter().any(|relation| {
            matches!(
                &relation.rel_type,
                Some(plan_rel::RelType::Root(root))
                    if root.input.as_ref().is_some_and(needs_finalization)
            )
        });
        i32::from(finalized)
    })
    .unwrap_or(-1)
}

#[cfg(test)]
mod tests;
