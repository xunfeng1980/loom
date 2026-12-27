use crate::{Error, Result};
use anyhow::{bail, ensure, Context};
use loom_decode::{program, record, PortableInput as PhysicalDecoder};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use substrait_prost::{
    self as pb,
    expression::{self as e, literal::LiteralType as L, RexType as X},
    extensions::simple_extension_declaration::MappingType,
    function_argument::ArgType,
    r#type::Kind,
    read_rel::ReadType,
    rel::RelType as R,
    rel_common::EmitKind,
    sort_field::{SortDirection as D, SortKind},
    Expression, FunctionArgument, Rel,
};

#[path = "aggregate_policy.rs"]
mod aggregate_policy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    Decode,
    Arithmetic,
    Compare,
    Boolean,
    Aggregate,
    Join,
    Sort,
}

impl Capability {
    pub fn name(self) -> &'static str {
        match self {
            Self::Decode => "decode",
            Self::Arithmetic => "arithmetic",
            Self::Compare => "compare",
            Self::Boolean => "boolean",
            Self::Aggregate => "aggregate",
            Self::Join => "join",
            Self::Sort => "sort",
        }
    }

    pub(crate) const PORTABLE: [Self; 7] = [
        Self::Decode,
        Self::Arithmetic,
        Self::Compare,
        Self::Boolean,
        Self::Aggregate,
        Self::Join,
        Self::Sort,
    ];

    fn function(op: &str) -> anyhow::Result<(&'static str, Self)> {
        Ok(match op {
            "count" => ("aggregate_generic", Self::Aggregate),
            "sum" | "min" | "max" | "avg" => ("arithmetic", Self::Aggregate),
            "add" | "subtract" | "multiply" => ("arithmetic", Self::Arithmetic),
            "and" | "or" | "not" => ("boolean", Self::Boolean),
            "lt" | "lte" | "gt" | "gte" | "equal" | "not_equal" | "least" | "greatest"
            | "is_null" | "is_not_null" => ("comparison", Self::Compare),
            _ => bail!("unsupported function"),
        })
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Requirements {
    /// Full declared input schemas. Conservative even when projection drops fields.
    pub reads: Vec<ReadRequirement>,
    pub outputs: Vec<String>,
    pub capabilities: BTreeSet<Capability>,
    pub functions: BTreeMap<String, Capability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReadRequirement {
    pub kind: &'static str,
    pub table: Vec<String>,
    pub columns: Vec<String>,
}

impl Requirements {
    fn function(&mut self, signature: &str) -> anyhow::Result<()> {
        let op = signature.split_once(':').context("invalid signature")?.0;
        let (_, grant) = Capability::function(op)?;
        self.capabilities.insert(grant);
        self.functions.entry(signature.into()).or_insert(grant);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    InvalidInput,
    DecoderOverflow,
    IntegerOverflow,
    NonFiniteFloat,
    AggregateOverflow,
    NonFiniteAggregate,
    UnclassifiedFunction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorPolicy {
    Abort,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Output {
    pub name: String,
    pub nullable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Fallibility {
    pub risks: BTreeSet<Risk>,
    pub outputs: Vec<Output>,
    pub on_error: ErrorPolicy,
}

impl Fallibility {
    pub fn is_infallible(&self) -> bool {
        self.risks.is_empty()
    }

    pub fn require_infallible(&self) -> anyhow::Result<()> {
        ensure!(
            self.is_infallible(),
            PolicyDenial::Fallible(self.risks.clone())
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDenial {
    Capability(Capability),
    Function(String),
    Fallible(BTreeSet<Risk>),
    Nullable(String),
    Column(String),
}

impl std::fmt::Display for PolicyDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capability(capability) => write!(f, "capability denied: {}", capability.name()),
            Self::Function(signature) => write!(f, "function denied: {signature}"),
            Self::Fallible(risks) => write!(f, "fallible program: {risks:?}"),
            Self::Column(name) => write!(f, "input column denied: {name}"),
            Self::Nullable(name) => write!(f, "nullable output denied: {name}"),
        }
    }
}

impl std::error::Error for PolicyDenial {}

#[derive(Debug, Default, Clone)]
pub struct HostPolicy {
    aggregate: Option<std::sync::Arc<aggregate_policy::Grant>>,
    grants: BTreeSet<Capability>,
    functions: Option<BTreeSet<String>>,
    columns: Option<BTreeSet<String>>,
    reject_fallible: bool,
    reject_nullable: bool,
}

impl HostPolicy {
    pub fn portable() -> Self {
        Self {
            grants: Capability::PORTABLE.into(),
            ..Default::default()
        }
    }

    pub fn only(names: &[&str]) -> anyhow::Result<Self> {
        let mut policy = Self::default();
        for &name in names {
            let Some(capability) = Capability::PORTABLE
                .into_iter()
                .find(|capability| capability.name() == name)
            else {
                bail!("unknown capability: {name}")
            };
            ensure!(
                policy.grants.insert(capability),
                "duplicate capability: {name}"
            );
        }
        Ok(policy)
    }

    pub fn with_functions(mut self, signatures: &[&str]) -> anyhow::Result<Self> {
        let mut allowed = BTreeSet::new();
        for &signature in signatures {
            let Some((name, _)) = signature.split_once(':') else {
                bail!("expected an exact function signature")
            };
            if !loom_ir::tensor::TensorOp::ALL
                .iter()
                .any(|op| op.signature() == signature)
            {
                Capability::function(name)?;
            }
            ensure!(
                allowed.insert(signature.to_owned()),
                "duplicate function: {signature}"
            );
        }
        self.functions = Some(allowed);
        Ok(self)
    }

    /// Restrict the entire declared schema of a host-bound NamedTable.
    /// Raw bytes do not have trustworthy column names. Grant those via a
    /// host-pinned plan instead. An empty list denies all external columns.
    pub fn with_columns(mut self, columns: &[&str]) -> anyhow::Result<Self> {
        let mut allowed = BTreeSet::new();
        for name in columns {
            ensure!(
                !name.is_empty() && allowed.insert((*name).to_owned()),
                "invalid or duplicate input column"
            );
        }
        self.columns = Some(allowed);
        Ok(self)
    }

    pub fn reject_fallible(mut self) -> Self {
        self.reject_fallible = true;
        self
    }

    pub fn reject_nullable(mut self) -> Self {
        self.reject_nullable = true;
        self
    }

    pub fn authorize(&self, program: &crate::Program) -> anyhow::Result<()> {
        self.authorize_plan(
            program.plan(),
            program.requirements(),
            &program.fallibility(),
        )
    }

    pub(crate) fn authorize_plan(
        &self,
        plan: &pb::Plan,
        requirements: &Requirements,
        fallibility: &Fallibility,
    ) -> anyhow::Result<()> {
        self.check_grants(requirements, fallibility)?;
        if let Some(grant) = &self.aggregate {
            grant.check(plan, requirements)?;
        }
        Ok(())
    }

    #[cfg(feature = "jit")]
    pub(crate) fn authorize_requirements(
        &self,
        requirements: &Requirements,
        fallibility: &Fallibility,
    ) -> anyhow::Result<()> {
        self.ensure_no_aggregate_policy()?;
        self.check_grants(requirements, fallibility)
    }

    pub(crate) fn ensure_no_aggregate_policy(&self) -> anyhow::Result<()> {
        ensure!(
            self.aggregate.is_none(),
            "aggregate policy requires an anonymous record plan"
        );
        Ok(())
    }

    fn check_grants(
        &self,
        requirements: &Requirements,
        fallibility: &Fallibility,
    ) -> anyhow::Result<()> {
        if let Some(allowed) = &self.columns {
            for read in &requirements.reads {
                if read.kind == "virtual" {
                    continue;
                }
                ensure!(
                    read.kind == "named" && !read.columns.is_empty(),
                    PolicyDenial::Column("untrusted physical schema".into())
                );
                for name in &read.columns {
                    ensure!(allowed.contains(name), PolicyDenial::Column(name.clone()));
                }
            }
        }
        for &capability in &requirements.capabilities {
            ensure!(
                self.grants.contains(&capability),
                PolicyDenial::Capability(capability)
            );
        }
        if let Some(allowed) = &self.functions {
            for signature in requirements.functions.keys() {
                ensure!(
                    allowed.contains(signature),
                    PolicyDenial::Function(signature.clone())
                );
            }
        }
        if self.reject_fallible {
            fallibility.require_infallible()?;
        }
        if self.reject_nullable {
            if let Some(column) = fallibility.outputs.iter().find(|column| column.nullable) {
                bail!(PolicyDenial::Nullable(column.name.clone()));
            }
        }
        Ok(())
    }
}

macro_rules! only {
    ($value:expr, $($field:ident),+) => {{
        let mut rest = (*$value).clone();
        $(rest.$field = Default::default();)+
        ensure!(rest == Default::default(), "unsupported fields on {}", std::any::type_name_of_val($value));
    }};
}

pub(crate) struct Analysis {
    pub requirements: Requirements,
    pub fallibility: Fallibility,
}

// CAST is a built-in expression. It can fail without declaring a function.
#[derive(Default)]
struct Checks {
    requirements: Requirements,
    risks: BTreeSet<Risk>,
}

pub(crate) fn analyze(
    checked: &loom_decode::ValidatedPlan,
    decoder: Option<&PhysicalDecoder>,
    indexed: Option<&loom_ir::indexed::Plan>,
    schema: &crate::Schema,
) -> Result<Analysis> {
    analyze_inner(checked, decoder, indexed, schema)
        .map_err(|error| profile_error(&format!("{error:#}")))
}

fn analyze_inner(
    checked: &loom_decode::ValidatedPlan,
    decoder: Option<&PhysicalDecoder>,
    indexed: Option<&loom_ir::indexed::Plan>,
    schema: &crate::Schema,
) -> anyhow::Result<Analysis> {
    let plan = checked.plan();
    let mut allowed = plan.clone();
    if indexed.is_some() {
        allowed.advanced_extensions = None;
    }
    only!(
        &allowed,
        version,
        execution_behavior,
        relations,
        expected_type_urls,
        extensions,
        extension_urns
    );
    for (index, library) in plan.extension_urns.iter().enumerate() {
        ensure!(
            library.extension_urn_anchor as usize == index
                && matches!(
                    library
                        .urn
                        .strip_prefix("extension:io.substrait:functions_"),
                    Some("arithmetic" | "comparison" | "boolean" | "aggregate_generic")
                ),
            "unsupported function library"
        );
    }
    for (index, declaration) in plan.extensions.iter().enumerate() {
        let Some(MappingType::ExtensionFunction(function)) = &declaration.mapping_type else {
            bail!("unsupported declaration")
        };
        let library = plan
            .extension_urns
            .get(function.extension_urn_reference as usize)
            .context("unknown library")?;
        let (name, _) = Capability::function(op(plan, index as u32)?)?;
        ensure!(
            library.urn == format!("extension:io.substrait:functions_{name}"),
            "wrong function library"
        );
    }
    let mut checks = Checks::default();
    let mut input = decoder;
    let mut indexed_input = indexed;
    let root = checked.root();
    let types = self::relation(
        plan,
        root.input.as_ref(),
        &mut input,
        &mut indexed_input,
        &mut checks,
        0,
    )?;
    let Checks {
        mut requirements,
        risks,
    } = checks;
    requirements.outputs = schema.names.clone();
    ensure!(
        input.is_none() && indexed_input.is_none(),
        "unused verified input"
    );
    ensure!(
        !types.is_empty() && types.len() == root.names.len(),
        "result width mismatch"
    );
    if let Some(decoder) = decoder {
        requirements.capabilities.insert(Capability::Decode);
        match decoder {
            PhysicalDecoder::Fold(input) => {
                if input
                    .operations()
                    .any(|op| matches!(op, program::Op::Add | program::Op::Sub | program::Op::Xor))
                {
                    requirements.capabilities.insert(Capability::Arithmetic);
                }
            }
            PhysicalDecoder::Record(input) => {
                use record::RecordOp::*;
                for operation in input.operations() {
                    let capability = match operation {
                        Invalid => bail!("unknown record operator"),
                        Current | Index | Position | Length | True | False | ToInt => continue,
                        Add | Sub | Mul | Div | Mod | Shl | Shr | BitAnd | BitOr | BitXor
                        | Negate | BitNot => Capability::Arithmetic,
                        Eq | Ne | Lt | Le | Gt | Ge => Capability::Compare,
                        And | Or | Not | Choose => Capability::Boolean,
                    };
                    requirements.capabilities.insert(capability);
                }
            }
        }
        let expected = match decoder {
            PhysicalDecoder::Fold(_) => program::INPUT_URL,
            PhysicalDecoder::Record(_) => record::URL,
        };
        ensure!(
            plan.expected_type_urls.is_empty() || plan.expected_type_urls == [expected],
            "unexpected input declarations"
        );
    } else if indexed.is_some() {
        requirements.capabilities.insert(Capability::Decode);
        ensure!(
            plan.expected_type_urls == [crate::indexed::URL],
            "unexpected input declarations"
        );
    } else {
        ensure!(
            plan.expected_type_urls.is_empty(),
            "unexpected input declarations"
        );
    }
    let mut fallibility = fallibility(decoder, &requirements, schema, risks);
    if indexed.is_some() {
        fallibility.risks.insert(Risk::InvalidInput);
    }
    Ok(Analysis {
        requirements,
        fallibility,
    })
}

fn fallibility(
    decoder: Option<&PhysicalDecoder>,
    requirements: &Requirements,
    schema: &crate::Schema,
    mut risks: BTreeSet<Risk>,
) -> Fallibility {
    if let Some(decoder) = decoder {
        risks.insert(Risk::InvalidInput);
        let may_overflow = match decoder {
            PhysicalDecoder::Fold(input) => input
                .operations()
                .any(|op| matches!(op, program::Op::Add | program::Op::Sub)),
            PhysicalDecoder::Record(input) => {
                use record::{record_field::Kind, RecordOp::*};
                let fields = || input.layout().prefix.iter().chain(&input.layout().row);
                if fields().any(|field| {
                    matches!(
                        field.kind(),
                        Kind::F4le | Kind::F4be | Kind::F8le | Kind::F8be
                    )
                }) {
                    risks.insert(Risk::NonFiniteFloat);
                }
                fields().any(|field| {
                    matches!(field.kind(), Kind::U8le | Kind::U8be) || field.bits == 64
                }) || input
                    .operations()
                    .any(|op| matches!(op, Add | Sub | Mul | Div | Mod | Shl | Negate))
            }
        };
        if may_overflow {
            risks.insert(Risk::DecoderOverflow);
        }
    }
    for (signature, capability) in &requirements.functions {
        if matches!(capability, Capability::Boolean | Capability::Compare) {
            continue;
        }
        let risk = match signature.split_once(':') {
            Some(("add" | "subtract" | "multiply", "i32_i32" | "i64_i64")) => Risk::IntegerOverflow,
            Some(("add" | "subtract" | "multiply", "fp32_fp32" | "fp64_fp64")) => {
                Risk::NonFiniteFloat
            }
            Some(("sum", "i32" | "i64")) => Risk::AggregateOverflow,
            Some(("sum" | "avg", "fp32" | "fp64")) => Risk::NonFiniteAggregate,
            Some(("count" | "min" | "max", _)) => continue,
            _ => Risk::UnclassifiedFunction,
        };
        risks.insert(risk);
    }
    Fallibility {
        risks,
        outputs: schema
            .names
            .iter()
            .zip(&schema.types)
            .map(|(name, ty)| {
                let nullability = match ty.kind.as_ref() {
                    Some(Kind::I32(ty)) => ty.nullability,
                    Some(Kind::I64(ty)) => ty.nullability,
                    Some(Kind::Fp32(ty)) => ty.nullability,
                    Some(Kind::Fp64(ty)) => ty.nullability,
                    Some(Kind::Bool(ty)) => ty.nullability,
                    Some(Kind::String(ty)) => ty.nullability,
                    _ => pb::r#type::Nullability::Unspecified as i32,
                };
                Output {
                    name: name.clone(),
                    nullable: nullability == pb::r#type::Nullability::Nullable as i32,
                }
            })
            .collect(),
        on_error: ErrorPolicy::Abort,
    }
}

type Ty = &'static str;

fn ty(ty: Option<&pb::Type>) -> anyhow::Result<Ty> {
    Ok(match ty.and_then(|ty| ty.kind.as_ref()) {
        Some(Kind::I32(_)) => "i32",
        Some(Kind::I64(_)) => "i64",
        Some(Kind::Fp32(_)) => "fp32",
        Some(Kind::Fp64(_)) => "fp64",
        Some(Kind::String(_)) => "str",
        Some(Kind::Bool(_)) => "bool",
        _ => bail!("unsupported program type"),
    })
}

fn signature(plan: &pb::Plan, anchor: u32) -> anyhow::Result<&str> {
    let Some(MappingType::ExtensionFunction(function)) = plan
        .extensions
        .get(anchor as usize)
        .and_then(|declaration| declaration.mapping_type.as_ref())
    else {
        bail!("unknown function")
    };
    ensure!(function.function_anchor == anchor, "unknown anchor");
    Ok(&function.name)
}

fn op(plan: &pb::Plan, anchor: u32) -> anyhow::Result<&str> {
    Ok(signature(plan, anchor)?
        .split_once(':')
        .context("invalid function")?
        .0)
}

fn argument(argument: &FunctionArgument) -> anyhow::Result<&Expression> {
    let Some(ArgType::Value(expression)) = &argument.arg_type else {
        bail!("expected value argument")
    };
    Ok(expression)
}

fn index(expression: &Expression) -> anyhow::Result<usize> {
    let Some(X::Selection(selection)) = &expression.rex_type else {
        bail!("expected field")
    };
    let Some(e::field_reference::ReferenceType::DirectReference(reference)) =
        &selection.reference_type
    else {
        bail!("expected direct field")
    };
    let Some(e::reference_segment::ReferenceType::StructField(field)) = &reference.reference_type
    else {
        bail!("expected struct field")
    };
    Ok(usize::try_from(field.field)?)
}

fn expr(
    plan: &pb::Plan,
    needs: &mut Checks,
    expression: &Expression,
    columns: &[Ty],
) -> anyhow::Result<Ty> {
    Ok(
        match expression.rex_type.as_ref().context("missing expression")? {
            X::Literal(literal) => {
                only!(literal, literal_type);
                match &literal.literal_type {
                    Some(L::I32(_)) => "i32",
                    Some(L::I64(_)) => "i64",
                    Some(L::Fp32(value)) if value.is_finite() => "fp32",
                    Some(L::Fp64(value)) if value.is_finite() => "fp64",
                    Some(L::String(_)) => "str",
                    Some(L::Boolean(_)) => "bool",
                    Some(L::Null(ty)) => self::ty(Some(ty))?,
                    _ => bail!("unsupported literal"),
                }
            }
            X::Selection(selection) => {
                ensure!(
                    matches!(
                        selection.root_type,
                        Some(e::field_reference::RootType::RootReference(_))
                    ),
                    "expected root field"
                );
                *columns
                    .get(index(expression)?)
                    .context("field out of range")?
            }
            X::Cast(cast) => {
                let from = expr(
                    plan,
                    needs,
                    cast.input.as_deref().context("missing cast")?,
                    columns,
                )?;
                let to = ty(cast.r#type.as_ref())?;
                ensure!(
                    cast.failure_behavior == e::cast::FailureBehavior::ThrowException as i32
                        && (from == to
                            || matches!(
                                (from, to),
                                ("i32", "i64" | "fp32" | "fp64")
                                    | ("i64", "fp32" | "fp64")
                                    | ("fp32", "fp64")
                                    | ("fp64", "fp32")
                            )),
                    "unsupported cast"
                );
                if (from, to) == ("fp64", "fp32") {
                    needs
                        .requirements
                        .capabilities
                        .insert(Capability::Arithmetic);
                    needs.risks.insert(Risk::NonFiniteFloat);
                }
                to
            }
            X::IfThen(if_then) => {
                let output = expr(
                    plan,
                    needs,
                    if_then.r#else.as_deref().context("missing ELSE")?,
                    columns,
                )?;
                for branch in &if_then.ifs {
                    ensure!(
                        expr(
                            plan,
                            needs,
                            branch.r#if.as_ref().context("missing IF")?,
                            columns
                        )? == "bool"
                            && expr(
                                plan,
                                needs,
                                branch.then.as_ref().context("missing THEN")?,
                                columns
                            )? == output,
                        "invalid CASE"
                    );
                }
                output
            }
            X::ScalarFunction(function) => {
                let arguments = function
                    .arguments
                    .iter()
                    .map(|argument| expr(plan, needs, self::argument(argument)?, columns))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let signature = self::signature(plan, function.function_reference)?;
                needs.requirements.function(signature)?;
                let operator = op(plan, function.function_reference)?;
                let mut checked = false;
                let output = match (signature, arguments.as_slice()) {
                    ("is_null:any" | "is_not_null:any", [_])
                    | ("not:bool", ["bool"])
                    | ("and:bool" | "or:bool", ["bool", "bool"]) => "bool",
                    ("least:any" | "greatest:any", [a, b]) if a == b => *a,
                    (
                        "lt:any_any" | "lte:any_any" | "gt:any_any" | "gte:any_any"
                        | "equal:any_any" | "not_equal:any_any",
                        [a, b],
                    ) if a == b => "bool",
                    (_, [a, b])
                        if matches!(operator, "add" | "subtract" | "multiply")
                            && matches!(*a, "i32" | "i64" | "fp32" | "fp64")
                            && a == b
                            && signature == format!("{operator}:{a}_{b}") =>
                    {
                        checked = matches!(*a, "i32" | "i64");
                        *a
                    }
                    _ => bail!("unsupported scalar signature {signature}"),
                };
                ensure!(
                    if checked {
                        matches!(function.options.as_slice(), [option] if option.name == "overflow" && option.preference == ["ERROR"])
                    } else {
                        function.options.is_empty()
                    },
                    "invalid function options"
                );
                ensure!(
                    output == ty(function.output_type.as_ref())?,
                    "scalar result type mismatch"
                );
                output
            }
            _ => bail!("unsupported program expression"),
        },
    )
}

fn mapping(common: Option<&pb::RelCommon>) -> anyhow::Result<&[i32]> {
    let common = common.context("missing output layout")?;
    only!(common, emit_kind);
    let Some(EmitKind::Emit(emit)) = &common.emit_kind else {
        bail!("expected explicit mapping")
    };
    ensure!(
        (1..=16).contains(&emit.output_mapping.len()),
        "invalid output width"
    );
    Ok(&emit.output_mapping)
}

fn relation(
    plan: &pb::Plan,
    relation: Option<&Rel>,
    input: &mut Option<&PhysicalDecoder>,
    indexed: &mut Option<&loom_ir::indexed::Plan>,
    needs: &mut Checks,
    depth: usize,
) -> anyhow::Result<Vec<Ty>> {
    ensure!(depth < 32, "program depth exceeded");
    let node = relation.context("missing relation")?;
    let columns = match node.rel_type.as_ref().context("missing node")? {
        R::Read(read) => {
            only!(read, base_schema, read_type);
            let (kind, table) = match read.read_type.as_ref().context("missing read")? {
                ReadType::NamedTable(t) => ("named", t.names.clone()),
                ReadType::VirtualTable(_) => ("virtual", vec![]),
                ReadType::LocalFiles(_) => ("local_file", vec![]),
                ReadType::ExtensionTable(_) if indexed.is_some() => ("indexed", vec![]),
                _ => ("anonymous", vec![]),
            };
            needs.requirements.reads.push(ReadRequirement {
                kind,
                table,
                columns: read
                    .base_schema
                    .as_ref()
                    .map(|s| s.names.clone())
                    .unwrap_or_default(),
            });
            match read.read_type.as_ref().context("missing read")? {
                ReadType::ExtensionTable(table)
                    if table
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail.type_url == crate::indexed::URL) =>
                {
                    indexed
                        .take()
                        .context("missing verified Indexed input")?
                        .fields
                        .iter()
                        .map(|field| {
                            Ok(match field.kind {
                                loom_ir::indexed::Kind::I32 => "i32",
                                loom_ir::indexed::Kind::I64 => "i64",
                                loom_ir::indexed::Kind::F32 => "fp32",
                                loom_ir::indexed::Kind::F64 => "fp64",
                                loom_ir::indexed::Kind::Utf8 => "str",
                                loom_ir::indexed::Kind::Binary => {
                                    bail!("unsupported program type")
                                }
                            })
                        })
                        .collect::<anyhow::Result<_>>()?
                }
                ReadType::ExtensionTable(_) | ReadType::LocalFiles(_) => {
                    match input.take().context("missing verified input")? {
                        PhysicalDecoder::Fold(_) => vec!["i32"],
                        PhysicalDecoder::Record(input) => input
                            .columns()
                            .iter()
                            .map(|(_, ty)| self::ty(Some(ty)))
                            .collect::<anyhow::Result<_>>()?,
                    }
                }
                ReadType::NamedTable(_) => {
                    let schema = read.base_schema.as_ref().context("missing schema")?;
                    schema
                        .r#struct
                        .as_ref()
                        .context("missing struct")?
                        .types
                        .iter()
                        .map(|ty| self::ty(Some(ty)))
                        .collect::<anyhow::Result<_>>()?
                }
                ReadType::VirtualTable(table) => {
                    let schema = read.base_schema.as_ref().context("missing schema")?;
                    let fields = &schema.r#struct.as_ref().context("missing struct")?.types;
                    let types = fields
                        .iter()
                        .map(|ty| self::ty(Some(ty)))
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    ensure!(
                        types.len() == schema.names.len() && table.expressions.len() <= 1024,
                        "invalid VALUES layout"
                    );
                    for row in &table.expressions {
                        ensure!(row.fields.len() == types.len(), "invalid VALUES width");
                        for (field, ty) in row.fields.iter().zip(&types) {
                            ensure!(
                                expr(plan, needs, field, &[])? == *ty,
                                "VALUES type mismatch"
                            );
                        }
                    }
                    types
                }
                _ => bail!("unsupported program source"),
            }
        }
        R::Filter(filter) => {
            only!(filter, input, condition);
            let columns = self::relation(
                plan,
                filter.input.as_deref(),
                input,
                indexed,
                needs,
                depth + 1,
            )?;
            ensure!(
                expr(
                    plan,
                    needs,
                    filter.condition.as_deref().context("missing predicate")?,
                    &columns
                )? == "bool",
                "invalid filter"
            );
            columns
        }
        R::Project(project) => {
            only!(project, input, common, expressions);
            let columns = self::relation(
                plan,
                project.input.as_deref(),
                input,
                indexed,
                needs,
                depth + 1,
            )?;
            let offset = columns.len() as i32;
            ensure!(
                mapping(project.common.as_ref())?
                    .iter()
                    .copied()
                    .eq(offset..offset + project.expressions.len() as i32),
                "unsupported project mapping"
            );
            project
                .expressions
                .iter()
                .map(|expression| expr(plan, needs, expression, &columns))
                .collect::<anyhow::Result<_>>()?
        }
        R::Aggregate(aggregate) => {
            only!(
                aggregate,
                input,
                common,
                groupings,
                grouping_expressions,
                measures
            );
            let columns = self::relation(
                plan,
                aggregate.input.as_deref(),
                input,
                indexed,
                needs,
                depth + 1,
            )?;
            needs
                .requirements
                .capabilities
                .insert(Capability::Aggregate);
            let mut types = aggregate
                .grouping_expressions
                .iter()
                .map(|expression| expr(plan, needs, expression, &columns))
                .collect::<anyhow::Result<Vec<_>>>()?;
            ensure!(
                types.len() <= 16
                    && aggregate.measures.len() <= 16
                    && if types.is_empty() {
                        aggregate.groupings.is_empty()
                    } else {
                        matches!(aggregate.groupings.as_slice(), [group] if group.expression_references.iter().copied().eq(0..types.len() as u32))
                    },
                "unsupported grouping sets"
            );
            for measure in &aggregate.measures {
                only!(measure, measure);
                let function = measure.measure.as_ref().context("missing aggregate")?;
                only!(function, function_reference, arguments, phase, output_type);
                ensure!(
                    function.phase == pb::AggregationPhase::InitialToResult as i32,
                    "unsupported aggregate phase"
                );
                let arguments = function
                    .arguments
                    .iter()
                    .map(|argument| expr(plan, needs, self::argument(argument)?, &columns))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let signature = self::signature(plan, function.function_reference)?;
                needs.requirements.function(signature)?;
                let operator = op(plan, function.function_reference)?;
                let output = match (signature, arguments.as_slice()) {
                    ("count:", [])
                    | ("count:any", [_])
                    | ("sum:i32", ["i32"])
                    | ("sum:i64", ["i64"]) => "i64",
                    ("sum:fp32" | "avg:fp32", ["fp32"]) => "fp32",
                    ("sum:fp64" | "avg:fp64", ["fp64"]) => "fp64",
                    (_, [argument])
                        if matches!(operator, "min" | "max")
                            && matches!(*argument, "i32" | "i64" | "fp32" | "fp64")
                            && signature == format!("{operator}:{argument}") =>
                    {
                        *argument
                    }
                    _ => bail!("unsupported aggregate signature {signature}"),
                };
                ensure!(
                    ty(function.output_type.as_ref())? == output,
                    "aggregate result type mismatch"
                );
                types.push(output);
            }
            mapping(aggregate.common.as_ref())?
                .iter()
                .map(|&index| {
                    types
                        .get(index as usize)
                        .copied()
                        .context("invalid aggregate mapping")
                })
                .collect::<anyhow::Result<_>>()?
        }
        R::Sort(sort) => {
            only!(sort, input, sorts);
            let columns = self::relation(
                plan,
                sort.input.as_deref(),
                input,
                indexed,
                needs,
                depth + 1,
            )?;
            needs.requirements.capabilities.insert(Capability::Sort);
            ensure!((1..=16).contains(&sort.sorts.len()), "invalid sort count");
            for key in &sort.sorts {
                let expression = key.expr.as_ref().context("missing sort key")?;
                index(expression)?;
                expr(plan, needs, expression, &columns)?;
                let Some(SortKind::Direction(direction)) = key.sort_kind else {
                    bail!("missing direction")
                };
                ensure!(
                    matches!(
                        D::try_from(direction)?,
                        D::AscNullsFirst | D::AscNullsLast | D::DescNullsFirst | D::DescNullsLast
                    ),
                    "invalid sort direction"
                );
            }
            columns
        }
        R::Fetch(fetch) => {
            only!(fetch, input, count_expr, offset_expr);
            let columns = self::relation(
                plan,
                fetch.input.as_deref(),
                input,
                indexed,
                needs,
                depth + 1,
            )?;
            let expression = fetch.count_expr.as_deref().context("missing limit")?;
            ensure!(
                expr(plan, needs, expression, &[])? == "i64"
                    && matches!(&expression.rex_type, Some(X::Literal(literal)) if matches!(literal.literal_type, Some(L::I64(value)) if value >= 0)),
                "invalid limit"
            );
            if let Some(expression) = fetch.offset_expr.as_deref() {
                ensure!(
                    expr(plan, needs, expression, &[])? == "i64"
                        && matches!(&expression.rex_type, Some(X::Literal(literal)) if matches!(literal.literal_type, Some(L::I64(value)) if value >= 0)),
                    "invalid offset"
                );
            }
            columns
        }
        _ => bail!("unsupported program relation"),
    };
    ensure!(columns.len() <= 32, "program width exceeded");
    Ok(columns)
}

fn profile_error(detail: &str) -> Error {
    let code = if detail.contains("unsupported program relation") {
        "unsupported_relation"
    } else if detail.contains("unsupported program source") {
        "unsupported_read"
    } else if detail.contains("unsupported program type") {
        "unsupported_type"
    } else if detail.contains("invalid filter") || detail.contains("expected boolean expression") {
        "invalid_filter"
    } else if detail.contains("mapping") || detail.contains("output layout") {
        "invalid_emit"
    } else if detail.contains("schema") || detail.contains("result width") {
        "invalid_schema"
    } else if detail.contains("function") || detail.contains("library") {
        "unsupported_function"
    } else {
        "profile_rejected"
    };
    Error::validate(code, detail.to_owned())
}
