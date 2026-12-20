use crate::{Error, Result};
use loom_substrait_scan::{program, record};
use prost::Message;
use substrait_prost::{
    aggregate_rel::{Grouping, Measure},
    expression::{
        self as e, field_reference::RootType, literal::LiteralType,
        reference_segment::ReferenceType as SegmentType, RexType,
    },
    extensions::{
        simple_extension_declaration::{ExtensionFunction, MappingType},
        SimpleExtensionDeclaration, SimpleExtensionUrn,
    },
    function_argument::ArgType,
    plan_rel,
    r#type::{Nullability, Struct},
    read_rel::{
        local_files::{file_or_files::FileFormat, FileOrFiles},
        ExtensionTable, LocalFiles, NamedTable, ReadType, VirtualTable,
    },
    rel::RelType,
    rel_common::{Emit, EmitKind},
    sort_field::{SortDirection, SortKind},
    AggregateFunction, AggregateRel, Expression, FilterRel, FunctionArgument, FunctionOption,
    NamedStruct, Plan, PlanRel, ProjectRel, ReadRel, Rel, RelCommon, RelRoot, SortField, SortRel,
    Type, Version,
};

pub const PRODUCER: &str = "substrait-l2core/1";
pub(crate) const PORTABLE_PRODUCER: &str = "loom-program/1";

pub fn schema(names: Vec<String>, types: Vec<Type>) -> NamedStruct {
    NamedStruct {
        names,
        r#struct: Some(Struct {
            types,
            nullability: Nullability::Required as i32,
            ..Default::default()
        }),
    }
}

pub fn expression(rex_type: RexType) -> Expression {
    Expression {
        rex_type: Some(rex_type),
    }
}

pub fn literal(literal_type: LiteralType) -> Expression {
    expression(RexType::Literal(e::Literal {
        literal_type: Some(literal_type),
        ..Default::default()
    }))
}

pub fn null(ty: Type) -> Expression {
    literal(LiteralType::Null(ty))
}

pub fn field(field: usize) -> Expression {
    let field = e::reference_segment::StructField {
        field: field as i32,
        child: None,
    };
    expression(RexType::Selection(Box::new(e::FieldReference {
        root_type: Some(RootType::RootReference(Default::default())),
        reference_type: Some(e::field_reference::ReferenceType::DirectReference(
            e::ReferenceSegment {
                reference_type: Some(SegmentType::StructField(Box::new(field))),
            },
        )),
    })))
}

pub fn cast(input: Expression, target: Type) -> Expression {
    expression(RexType::Cast(Box::new(e::Cast {
        input: Some(Box::new(input)),
        r#type: Some(target),
        failure_behavior: e::cast::FailureBehavior::ThrowException as i32,
    })))
}

pub fn if_then(branches: Vec<(Expression, Expression)>, fallback: Expression) -> Expression {
    expression(RexType::IfThen(Box::new(e::IfThen {
        ifs: branches
            .into_iter()
            .map(|(condition, value)| e::if_then::IfClause {
                r#if: Some(condition),
                then: Some(value),
            })
            .collect(),
        r#else: Some(Box::new(fallback)),
    })))
}

pub fn values(schema: NamedStruct, rows: Vec<Vec<Expression>>) -> Rel {
    Rel {
        rel_type: Some(RelType::Read(Box::new(ReadRel {
            base_schema: Some(schema),
            read_type: Some(ReadType::VirtualTable(VirtualTable {
                expressions: rows
                    .into_iter()
                    .map(|fields| e::nested::Struct { fields })
                    .collect(),
            })),
            ..Default::default()
        }))),
    }
}

pub fn named(names: Vec<String>, schema: NamedStruct) -> Rel {
    Rel {
        rel_type: Some(RelType::Read(Box::new(ReadRel {
            base_schema: Some(schema),
            read_type: Some(ReadType::NamedTable(NamedTable {
                names,
                ..Default::default()
            })),
            ..Default::default()
        }))),
    }
}

pub fn local_file(uri: impl Into<String>, schema: NamedStruct, physical: &Rel) -> Result<Rel> {
    let Some(RelType::Read(read)) = &physical.rel_type else {
        return Err(Error::validate(
            "invalid_physical_input",
            "local file format must come from a physical read",
        ));
    };
    let Some(ReadType::ExtensionTable(ExtensionTable {
        detail: Some(detail),
    })) = &read.read_type
    else {
        return Err(Error::validate(
            "invalid_physical_input",
            "local file format must be a typed extension",
        ));
    };
    Ok(Rel {
        rel_type: Some(RelType::Read(Box::new(ReadRel {
            base_schema: Some(schema),
            read_type: Some(ReadType::LocalFiles(LocalFiles {
                items: vec![FileOrFiles {
                    path_type: Some(
                        substrait_prost::read_rel::local_files::file_or_files::PathType::UriFile(
                            uri.into(),
                        ),
                    ),
                    file_format: Some(FileFormat::Extension(detail.clone())),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        }))),
    })
}

fn physical_rel(bytes: &[u8]) -> Result<Rel> {
    let plan = Plan::decode(bytes)
        .map_err(|e| Error::validate("invalid_physical_input", e.to_string()))?;
    let [relation] = plan.relations.as_slice() else {
        return Err(Error::validate(
            "invalid_physical_input",
            "physical input must have one root",
        ));
    };
    let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
        return Err(Error::validate(
            "invalid_physical_input",
            "physical input must have a relation root",
        ));
    };
    root.input.as_ref().cloned().ok_or_else(|| {
        Error::validate(
            "invalid_physical_input",
            "physical input is missing its read",
        )
    })
}

pub fn record(layout: &record::RecordInput) -> Result<Rel> {
    let bytes = record::encode(layout).map_err(|e| Error::validate("invalid_record_input", e))?;
    physical_rel(&bytes)
}

pub fn decode(first: &[program::Op], next: &[program::Op]) -> Result<Rel> {
    let bytes = program::encode_input(first, next)
        .map_err(|e| Error::validate("invalid_decode_input", e))?;
    physical_rel(&bytes)
}

fn width(rel: &Rel) -> Result<usize> {
    match rel.rel_type.as_ref() {
        Some(RelType::Read(read)) => read
            .base_schema
            .as_ref()
            .and_then(|s| s.r#struct.as_ref())
            .map(|s| s.types.len())
            .ok_or_else(|| Error::validate("invalid_schema", "missing input schema")),
        Some(RelType::Filter(filter)) => filter
            .input
            .as_deref()
            .map(width)
            .unwrap_or_else(|| Err(Error::validate("invalid_relation", "missing filter input"))),
        Some(RelType::Project(project)) => Ok(project.expressions.len()),
        Some(RelType::Aggregate(aggregate)) => aggregate
            .common
            .as_ref()
            .and_then(|common| common.emit_kind.as_ref())
            .map(|emit| match emit {
                EmitKind::Emit(emit) => emit.output_mapping.len(),
                EmitKind::Direct(_) => {
                    aggregate.grouping_expressions.len() + aggregate.measures.len()
                }
            })
            .ok_or_else(|| Error::validate("invalid_relation", "missing aggregate output")),
        Some(RelType::Sort(sort)) => sort
            .input
            .as_deref()
            .map(width)
            .unwrap_or_else(|| Err(Error::validate("invalid_relation", "missing sort input"))),
        Some(RelType::Fetch(fetch)) => fetch
            .input
            .as_deref()
            .map(width)
            .unwrap_or_else(|| Err(Error::validate("invalid_relation", "missing fetch input"))),
        _ => Err(Error::validate(
            "invalid_relation",
            "project input must be Read, Filter, Project, Aggregate, Sort or Fetch",
        )),
    }
}

pub fn project(input: Rel, expressions: Vec<Expression>) -> Result<Rel> {
    let offset = i32::try_from(width(&input)?)
        .map_err(|_| Error::validate("invalid_relation", "input is too wide"))?;
    let count = i32::try_from(expressions.len())
        .map_err(|_| Error::validate("invalid_relation", "projection is too wide"))?;
    Ok(Rel {
        rel_type: Some(RelType::Project(Box::new(ProjectRel {
            input: Some(Box::new(input)),
            expressions,
            common: Some(RelCommon {
                emit_kind: Some(EmitKind::Emit(Emit {
                    output_mapping: (offset..offset.saturating_add(count)).collect(),
                })),
                ..Default::default()
            }),
            ..Default::default()
        }))),
    })
}

pub fn filter(input: Rel, condition: Expression) -> Rel {
    Rel {
        rel_type: Some(RelType::Filter(Box::new(FilterRel {
            input: Some(Box::new(input)),
            condition: Some(Box::new(condition)),
            ..Default::default()
        }))),
    }
}

pub fn aggregate(
    input: Rel,
    grouping_expressions: Vec<Expression>,
    measures: Vec<Measure>,
) -> Result<Rel> {
    let grouping_count = u32::try_from(grouping_expressions.len())
        .map_err(|_| Error::validate("invalid_relation", "too many grouping expressions"))?;
    let output_count = grouping_expressions
        .len()
        .checked_add(measures.len())
        .ok_or_else(|| Error::validate("invalid_relation", "aggregate output is too wide"))?;
    let output_count = i32::try_from(output_count)
        .map_err(|_| Error::validate("invalid_relation", "aggregate output is too wide"))?;
    let groupings = if grouping_expressions.is_empty() {
        vec![]
    } else {
        vec![Grouping {
            expression_references: (0..grouping_count).collect(),
        }]
    };
    Ok(Rel {
        rel_type: Some(RelType::Aggregate(Box::new(AggregateRel {
            input: Some(Box::new(input)),
            grouping_expressions,
            groupings,
            measures,
            common: Some(RelCommon {
                emit_kind: Some(EmitKind::Emit(Emit {
                    output_mapping: (0..output_count).collect(),
                })),
                ..Default::default()
            }),
            ..Default::default()
        }))),
    })
}

pub fn sort(input: Rel, sorts: Vec<(Expression, SortDirection)>) -> Rel {
    Rel {
        rel_type: Some(RelType::Sort(Box::new(SortRel {
            input: Some(Box::new(input)),
            sorts: sorts
                .into_iter()
                .map(|(expression, direction)| SortField {
                    expr: Some(expression),
                    sort_kind: Some(SortKind::Direction(direction as i32)),
                })
                .collect(),
            ..Default::default()
        }))),
    }
}

#[derive(Clone, Debug)]
pub struct PlanBuilder {
    plan: Plan,
}

impl Default for PlanBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanBuilder {
    pub fn new() -> Self {
        Self {
            plan: Plan {
                version: Some(Version {
                    minor_number: 110,
                    producer: PRODUCER.into(),
                    ..Default::default()
                }),
                execution_behavior: Some(substrait_prost::ExecutionBehavior {
                    variable_eval_mode:
                        substrait_prost::execution_behavior::VariableEvaluationMode::PerPlan as i32,
                }),
                ..Default::default()
            },
        }
    }

    pub fn function(
        &mut self,
        library: &str,
        signature: &str,
        arguments: Vec<Expression>,
        output_type: Type,
    ) -> Expression {
        let options = if matches!(
            signature.split_once(':').map(|x| x.0),
            Some("add" | "subtract" | "multiply")
        ) && matches!(
            output_type.kind,
            Some(substrait_prost::r#type::Kind::I32(_) | substrait_prost::r#type::Kind::I64(_))
        ) {
            vec![FunctionOption {
                name: "overflow".into(),
                preference: vec!["ERROR".into()],
            }]
        } else {
            vec![]
        };
        self.function_with_options(library, signature, arguments, output_type, options)
    }

    pub fn function_with_options(
        &mut self,
        library: &str,
        signature: &str,
        arguments: Vec<Expression>,
        output_type: Type,
        options: Vec<FunctionOption>,
    ) -> Expression {
        let function_reference = self.declare(library, signature);
        expression(RexType::ScalarFunction(e::ScalarFunction {
            function_reference,
            arguments: arguments
                .into_iter()
                .map(|value| FunctionArgument {
                    arg_type: Some(ArgType::Value(value)),
                })
                .collect(),
            options,
            output_type: Some(output_type),
        }))
    }

    pub fn measure(
        &mut self,
        library: &str,
        signature: &str,
        arguments: Vec<Expression>,
        output_type: Type,
    ) -> Measure {
        let function_reference = self.declare(library, signature);
        Measure {
            measure: Some(AggregateFunction {
                function_reference,
                arguments: arguments
                    .into_iter()
                    .map(|value| FunctionArgument {
                        arg_type: Some(ArgType::Value(value)),
                    })
                    .collect(),
                phase: substrait_prost::AggregationPhase::InitialToResult as i32,
                output_type: Some(output_type),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn declare(&mut self, library: &str, signature: &str) -> u32 {
        let urn = format!("extension:io.substrait:functions_{library}");
        let urn_anchor = self
            .plan
            .extension_urns
            .iter()
            .position(|u| u.urn == urn)
            .unwrap_or_else(|| {
                let anchor = self.plan.extension_urns.len();
                self.plan.extension_urns.push(SimpleExtensionUrn {
                    extension_urn_anchor: anchor as u32,
                    urn,
                });
                anchor
            }) as u32;
        for declaration in &self.plan.extensions {
            if let Some(MappingType::ExtensionFunction(function)) = &declaration.mapping_type {
                if function.extension_urn_reference == urn_anchor && function.name == signature {
                    return function.function_anchor;
                }
            }
        }
        let anchor = self.plan.extensions.len() as u32;
        self.plan.extensions.push(SimpleExtensionDeclaration {
            mapping_type: Some(MappingType::ExtensionFunction(ExtensionFunction {
                extension_urn_reference: urn_anchor,
                function_anchor: anchor,
                name: signature.into(),
            })),
        });
        anchor
    }

    pub fn root(mut self, input: Rel, names: Vec<String>) -> Plan {
        self.plan.expected_type_urls = physical_url(&input)
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.plan.expected_type_urls = physical_url(&input)
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.plan.relations = vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(RelRoot {
                input: Some(input),
                names,
            })),
            ..Default::default()
        }];
        self.plan
    }
}

fn physical_url(rel: &Rel) -> Option<&str> {
    match rel.rel_type.as_ref() {
        Some(RelType::Read(read)) => match &read.read_type {
            Some(ReadType::ExtensionTable(ExtensionTable { detail })) => {
                detail.as_ref().map(|detail| detail.type_url.as_str())
            }
            _ => None,
        },
        Some(RelType::Filter(filter)) => physical_url(filter.input.as_deref()?),
        Some(RelType::Project(project)) => physical_url(project.input.as_deref()?),
        Some(RelType::Aggregate(aggregate)) => physical_url(aggregate.input.as_deref()?),
        Some(RelType::Sort(sort)) => physical_url(sort.input.as_deref()?),
        Some(RelType::Fetch(fetch)) => physical_url(fetch.input.as_deref()?),
        _ => None,
    }
}
