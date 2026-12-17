//! Resolve Substrait function declarations and compile checked expressions.
//! All SQL operators and function names come from the fixed lowering tables.
use super::{quote, Expr, Result, NUMERIC_URN};
use expression::{field_reference, reference_segment, RexType};
use r#type::{self as ty, Kind as K};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
};
use substrait_prost::*;

mod analytic;
mod lambda;
mod scalar;
#[cfg(test)]
mod tests;
mod types;
mod values;

use types::*;
pub(super) use types::{make_nullable, nullable, sql_type};

const MAX_DEPTH: usize = 32;
const WORK_LIMIT: usize = 32 * 1024 * 1024;

pub(super) struct Functions {
    lambdas: lambda::Lambdas,
    declarations: HashMap<u32, (String, String, String)>,
    i128_anchor: Option<u32>,
    aliases: HashMap<u32, Type>,
    parameters: HashMap<u32, Expr>,
    bindings: HashMap<usize, Expr>,
    depth: Cell<usize>,
    remaining: Cell<usize>,
    in_project: Cell<bool>,
}

impl Functions {
    pub(super) fn new(plan: &Plan) -> Result<Self> {
        use extensions::simple_extension_declaration::MappingType;
        let mut this = Self {
            lambdas: lambda::Lambdas::default(),
            declarations: HashMap::new(),
            i128_anchor: None,
            aliases: HashMap::new(),
            parameters: HashMap::new(),
            bindings: HashMap::new(),
            depth: Cell::new(0),
            remaining: Cell::new(WORK_LIMIT),
            in_project: Cell::new(false),
        };
        let mut urns = HashMap::new();
        for u in &plan.extension_urns {
            let mut parts = u.urn.split(':');
            if parts.next() != Some("extension")
                || ![parts.next(), parts.next()].iter().all(|p| {
                    p.is_some_and(|v| {
                        !v.is_empty()
                            && v.bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                    })
                })
                || parts.next().is_some()
            {
                return Err("invalid extension URN".into());
            }
            if urns
                .insert(u.extension_urn_anchor, u.urn.as_str())
                .is_some()
            {
                return Err(format!("duplicate URN anchor {}", u.extension_urn_anchor));
            }
        }
        for declaration in &plan.extensions {
            if let Some(MappingType::ExtensionType(t)) = &declaration.mapping_type {
                if urns.get(&t.extension_urn_reference) != Some(&NUMERIC_URN)
                    || t.name != "i128"
                    || this.i128_anchor.replace(t.type_anchor).is_some()
                {
                    return Err("unknown or duplicate extension type".into());
                }
                continue;
            }
            let Some(MappingType::ExtensionFunction(f)) = &declaration.mapping_type else {
                return Err(
                    "missing declaration or unsupported extension type or variation".into(),
                );
            };
            let urn = urns.get(&f.extension_urn_reference).ok_or_else(|| {
                format!(
                    "unknown extension URN reference {}",
                    f.extension_urn_reference
                )
            })?;
            let group = match *urn {
                NUMERIC_URN => NUMERIC_URN,
                _ => urn
                    .strip_prefix("extension:io.substrait:functions_")
                    .ok_or("unsupported function extension URN")?,
            };
            let (name, sig) = f
                .name
                .split_once(':')
                .ok_or("missing function signature separator")?;
            let series = matches!(
                (group, name, sig),
                ("table", "generate_series", "i32_i32_i32" | "i64_i64_i64")
            );
            if !series
                && !scalar::supports(group, name, sig)
                && !analytic::supports(group, name, sig)
            {
                return Err(format!(
                    "unsupported function signature for anchor {}",
                    f.function_anchor
                ));
            }
            if this
                .declarations
                .insert(f.function_anchor, (group.into(), name.into(), sig.into()))
                .is_some()
            {
                return Err(format!("duplicate function anchor {}", f.function_anchor));
            }
        }
        if this.i128_anchor.is_none()
            && this
                .declarations
                .values()
                .any(|(g, name, _)| g == NUMERIC_URN && name == "sum")
        {
            return Err("missing i128 type declaration".into());
        }
        for a in &plan.type_aliases {
            let t = a.r#type.as_ref().ok_or("missing type alias definition")?;
            if matches!(kind(t)?, K::Alias(_)) {
                return Err("a type alias cannot directly alias another alias".into());
            }
            if this
                .aliases
                .insert(a.type_alias_anchor, with_nullability(t, false)?)
                .is_some()
            {
                return Err(format!("duplicate type alias {}", a.type_alias_anchor));
            }
        }
        for (id, t) in &this.aliases {
            this.resolve_type(t)
                .map_err(|e| format!("type_aliases[{id}]: {e}"))?;
        }
        for p in &plan.parameter_bindings {
            let v = this.literal(p.value.as_ref().ok_or("missing parameter value")?)?;
            if this.parameters.insert(p.parameter_anchor, v).is_some() {
                return Err(format!(
                    "duplicate parameter binding {}",
                    p.parameter_anchor
                ));
            }
        }
        this.register_lambdas(plan)?;
        Ok(this)
    }

    pub(super) fn anchor(&self, id: u32) -> Result<(&str, &str, &str)> {
        let (group, name, sig) = self
            .declarations
            .get(&id)
            .ok_or_else(|| format!("unknown function reference {id}"))?;
        Ok((group, name, sig))
    }

    // The enclosing compiler owns the unmodified PlanRel. Its scoped pass
    // validates correlation and compiles subplans before descending into Rex.
    pub(super) fn bind(&mut self, e: &Expression, value: Expr) {
        self.bindings.insert(std::ptr::from_ref(e) as usize, value);
    }

    pub(super) fn clear_bindings(&mut self) {
        self.bindings.clear()
    }

    fn charge(&self, cost: usize) -> Result<()> {
        self.remaining.set(
            self.remaining
                .get()
                .checked_sub(cost)
                .ok_or("expression work limit exceeded")?,
        );
        Ok(())
    }

    fn bounded(&self, build: impl FnOnce() -> Result<Expr>) -> Result<Expr> {
        let d = self.depth.get();
        if d >= MAX_DEPTH {
            return Err("expression nesting limit exceeded".into());
        }
        self.charge(128)?;
        self.depth.set(d + 1);
        let value = build();
        self.depth.set(d);
        let value = value?;
        self.charge(value.sql.len() + sql_type(&value.ty)?.len())?;
        Ok(value)
    }

    pub(super) fn project_expr(&self, e: &Expression, cols: &[Expr]) -> Result<Expr> {
        let prior = self.in_project.replace(true);
        let result = self.expr(e, cols);
        self.in_project.set(prior);
        result
    }

    pub(super) fn expr(&self, e: &Expression, cols: &[Expr]) -> Result<Expr> {
        self.bounded(|| self.compile(e, cols))
    }

    fn exprs(&self, items: &[Expression], cols: &[Expr]) -> Result<Vec<Expr>> {
        items
            .iter()
            .enumerate()
            .map(|(i, e)| {
                self.expr(e, cols)
                    .map_err(|why| format!("expression[{i}]: {why}"))
            })
            .collect()
    }

    fn compile(&self, e: &Expression, cols: &[Expr]) -> Result<Expr> {
        let bound = || {
            self.bindings
                .get(&(std::ptr::from_ref(e) as usize))
                .cloned()
                .ok_or_else(|| "unresolved subquery or outer field reference".into())
        };
        match e.rex_type.as_ref().ok_or("missing expression")? {
            RexType::Literal(l) => self.literal(l),
            RexType::Nested(n) => self.nested(n, cols),
            RexType::ScalarFunction(f) => self
                .scalar(f, cols)
                .map_err(|err| format!("scalar_function[{}]: {err}", f.function_reference)),
            RexType::WindowFunction(w) => {
                if !self.in_project.replace(false) {
                    return Err("window outside project or nested window".into());
                }
                let result = self.window_expr(w, cols);
                self.in_project.set(true);
                result
            }
            RexType::Subquery(_) if self.lambdas.active() => {
                Err("unsupported subquery inside lambda".into())
            }
            RexType::Subquery(_) => bound(),
            RexType::Selection(s)
                if matches!(
                    s.root_type,
                    Some(field_reference::RootType::OuterReference(_))
                ) =>
            {
                bound()
            }
            RexType::Selection(s) => self.select(s, cols),
            RexType::DynamicParameter(p) => {
                let value = self
                    .parameters
                    .get(&p.parameter_reference)
                    .ok_or_else(|| format!("unbound parameter {}", p.parameter_reference))?;
                let ty = self.resolve_type(p.r#type.as_ref().ok_or("missing parameter type")?)?;
                if ty != value.ty {
                    return Err(format!("parameter {} type mismatch", p.parameter_reference));
                }
                Ok(value.clone())
            }
            RexType::Cast(c) => self.cast(c, cols),
            RexType::IfThen(i) => {
                let mut cases = Vec::new();
                for c in &i.ifs {
                    let condition =
                        self.expr(c.r#if.as_ref().ok_or("missing if condition")?, cols)?;
                    if !matches!(kind(&condition.ty)?, K::Bool(_)) {
                        return Err("if condition must be boolean".into());
                    }
                    cases.push((
                        condition,
                        self.expr(c.then.as_ref().ok_or("missing if value")?, cols)?,
                    ));
                }
                case(
                    None,
                    cases,
                    self.expr(i.r#else.as_deref().ok_or("missing else")?, cols)?,
                )
            }
            RexType::SwitchExpression(s) => {
                let value =
                    self.expr(s.r#match.as_deref().ok_or("missing switch operand")?, cols)?;
                let mut cases = Vec::new();
                for c in &s.ifs {
                    let key = self.literal(c.r#if.as_ref().ok_or("missing switch key")?)?;
                    if !same_type(&key.ty, &value.ty)? {
                        return Err("switch operand type mismatch".into());
                    }
                    cases.push((
                        key,
                        self.expr(c.then.as_ref().ok_or("missing switch value")?, cols)?,
                    ));
                }
                case(
                    Some(value),
                    cases,
                    self.expr(s.r#else.as_deref().ok_or("missing switch else")?, cols)?,
                )
            }
            RexType::SingularOrList(s) => {
                let value = self.expr(s.value.as_deref().ok_or("missing IN operand")?, cols)?;
                let options = self.exprs(&s.options, cols)?;
                if options.is_empty() {
                    return Ok(Expr {
                        sql: "FALSE".into(),
                        ty: bool_type(false),
                    });
                }
                if options.iter().any(|e| e.ty != value.ty) {
                    return Err("IN operand type mismatch".into());
                }
                Ok(Expr {
                    sql: format!("({} IN ({}))", value.sql, join(&options, ", ")),
                    ty: bool_type(nullable(&value.ty)?),
                })
            }
            RexType::MultiOrList(m) => {
                if m.value.is_empty() {
                    return Err("missing tuple IN operand".into());
                }
                let row = self.exprs(&m.value, cols)?;
                if m.options.is_empty() {
                    return Ok(Expr {
                        sql: "FALSE".into(),
                        ty: bool_type(false),
                    });
                }
                // DuckDB compares NULL members of a ROW as equal. Use explicit
                // three-valued comparisons for Substrait multi-column IN.
                let mut disjunction = Vec::new();
                let mut optional = false;
                for candidate in &m.options {
                    if candidate.fields.len() != row.len() {
                        return Err("tuple IN arity mismatch".into());
                    }
                    let mut conjunction = Vec::new();
                    for (v, field) in row.iter().zip(&candidate.fields) {
                        let item = self.expr(field, cols)?;
                        if item.ty != v.ty {
                            return Err("tuple IN operand type mismatch".into());
                        }
                        optional |= nullable(&item.ty)?;
                        self.charge(v.sql.len() + item.sql.len() + 16)?;
                        conjunction.push(format!("({} = {})", v.sql, item.sql));
                    }
                    disjunction.push(format!("({})", conjunction.join(" AND ")));
                }
                Ok(Expr {
                    sql: format!("({})", disjunction.join(" OR ")),
                    ty: bool_type(optional),
                })
            }
            RexType::ExecutionContextVariable(v) => {
                use expression::execution_context_variable::ExecutionContextVariableType as V;
                let (sql, kind) = match v
                    .execution_context_variable_type
                    .as_ref()
                    .ok_or("missing execution variable")?
                {
                    V::CurrentDate(d) => ("CURRENT_DATE", K::Date(*d)),
                    V::CurrentTimestamp(t) if t.precision == 6 => {
                        ("CURRENT_TIMESTAMP", K::PrecisionTimestampTz(*t))
                    }
                    V::CurrentTimestamp(_) => {
                        return Err("unsupported current timestamp precision".into())
                    }
                    V::CurrentTimezone(s) => ("current_setting('TimeZone')", K::String(*s)),
                };
                let ty = typed(kind);
                if nullable(&ty)? {
                    return Err("execution context variable must be required".into());
                }
                cast_sql(sql, &ty)
            }
            RexType::DetachedExpressionOrdinal(_) => Err("unresolved detached expression".into()),
            RexType::LambdaInvocation(call) => self.invoke(call, cols),
            RexType::Lambda(_) | RexType::NamedLambdaReference(_) => {
                Err("unsupported function-valued expression outside a higher-order call".into())
            }
        }
    }

    fn cast(&self, c: &expression::Cast, cols: &[Expr]) -> Result<Expr> {
        use expression::cast::FailureBehavior;
        let value = self.expr(c.input.as_deref().ok_or("missing cast input")?, cols)?;
        let ty = self.resolve_type(c.r#type.as_ref().ok_or("missing cast target")?)?;
        let mode = match FailureBehavior::try_from(c.failure_behavior) {
            Ok(FailureBehavior::ReturnNull) => "TRY_CAST",
            Ok(FailureBehavior::ThrowException) => "CAST",
            _ => return Err("unspecified or invalid cast failure behavior".into()),
        };
        if !nullable(&ty)? && (mode == "TRY_CAST" || nullable(&value.ty)?) {
            return Err("cast result may be null".into());
        }
        if !same_type(&ty, &value.ty)?
            && (matches!(kind(&ty)?,K::PrecisionTime(t) if t.precision < 6)
                || matches!(kind(&ty)?,K::PrecisionTimestampTz(t) if t.precision < 6))
        {
            return Err("unsupported precision-reducing time cast".into());
        }
        if !same_type(&ty, &value.ty)? && !cast_allowed(short(&value.ty)?, short(&ty)?) {
            return Err("unsupported cast source and target".into());
        }
        Ok(Expr {
            sql: format!("{mode}({} AS {})", value.sql, sql_type(&ty)?),
            ty,
        })
    }

    fn select(&self, s: &expression::FieldReference, cols: &[Expr]) -> Result<Expr> {
        use field_reference::{ReferenceType::DirectReference, RootType};
        use reference_segment::ReferenceType::{ListElement, MapKey, StructField};
        let DirectReference(first) = s
            .reference_type
            .as_ref()
            .ok_or("missing selection reference")?
        else {
            return Err("unsupported masked selection".into());
        };
        let (mut value, mut next) = match s.root_type.as_ref().ok_or("missing selection root")? {
            RootType::RootReference(_) => {
                let Some(StructField(f)) = &first.reference_type else {
                    return Err("root selection must start with a struct field".into());
                };
                let column = cols.get(f.field as usize).ok_or_else(|| {
                    format!("field {} out of range for {} columns", f.field, cols.len())
                })?;
                (column.clone(), f.child.as_deref())
            }
            RootType::LambdaParameterReference(refs) => {
                let Some(StructField(f)) = &first.reference_type else {
                    return Err("lambda parameter reference must start with a struct field".into());
                };
                (
                    self.lambdas.parameter(refs.steps_out, f.field)?,
                    f.child.as_deref(),
                )
            }
            RootType::Expression(e) => (self.expr(e, cols)?, Some(first)),
            _ => return Err("invalid selection scope".into()),
        };
        while let Some(segment) = next {
            self.charge(value.sql.len() + 128)?;
            let (sql, ty, optional, child) =
                match (kind(&value.ty)?, segment.reference_type.as_ref()) {
                    (K::Struct(s), Some(StructField(f))) => {
                        let child_ty = s
                            .types
                            .get(f.field as usize)
                            .ok_or("nested field out of range")?;
                        (
                            format!("struct_extract_at({}, {})", value.sql, f.field + 1),
                            child_ty,
                            nullable(&value.ty)?,
                            f.child.as_deref(),
                        )
                    }
                    (K::List(l), Some(ListElement(i))) => {
                        let index = i64::from(i.offset) + i64::from(i.offset >= 0);
                        (
                            format!("list_extract({}, {index})", value.sql),
                            l.r#type.as_deref().ok_or("missing list element type")?,
                            true,
                            i.child.as_deref(),
                        )
                    }
                    (K::Map(m), Some(MapKey(k))) => {
                        let key =
                            self.literal(k.map_key.as_ref().ok_or("missing selection map key")?)?;
                        if !same_type(m.key.as_deref().ok_or("missing map key type")?, &key.ty)? {
                            return Err("map key type mismatch".into());
                        }
                        (
                            format!("map_extract_value({}, {})", value.sql, key.sql),
                            m.value.as_deref().ok_or("missing map value type")?,
                            true,
                            k.child.as_deref(),
                        )
                    }
                    _ => return Err("reference segment does not match its input type".into()),
                };
            value = Expr {
                sql,
                ty: if optional {
                    make_nullable(ty)?
                } else {
                    ty.clone()
                },
            };
            next = child;
        }
        Ok(value)
    }
}

fn cast_allowed(src: &str, dst: &str) -> bool {
    let numeric = |t: &str| matches!(t, "i8" | "i16" | "i32" | "i64" | "fp32" | "fp64" | "dec");
    match (src, dst) {
        ("i128", target) if numeric(target) => true,
        (_, "str") => true,
        ("str" | "fchar" | "vchar", "date" | "pts" | "ptstz" | "pt" | "uuid" | "vbin" | "bool") => {
            true
        }
        ("date", "pts" | "ptstz") | ("pts" | "ptstz", "pts" | "ptstz" | "pt" | "date") => true,
        (_, "bool") => numeric(src),
        _ => numeric(dst) && (numeric(src) || matches!(src, "bool" | "str" | "fchar" | "vchar")),
    }
}

fn case(input: Option<Expr>, cases: Vec<(Expr, Expr)>, fallback: Expr) -> Result<Expr> {
    if cases.is_empty() {
        return Err("CASE needs at least one branch".into());
    }
    let mut sql = format!("CASE {}", input.map(|e| e.sql).unwrap_or_default());
    for (test, result) in cases {
        if result.ty != fallback.ty {
            return Err("CASE branch type mismatch".into());
        }
        sql.push_str(&format!(" WHEN {} THEN {}", test.sql, result.sql));
    }
    Ok(Expr {
        sql: format!("({sql} ELSE {} END)", fallback.sql),
        ty: fallback.ty,
    })
}

fn join(expressions: &[Expr], sep: &str) -> String {
    expressions
        .iter()
        .map(|e| e.sql.as_str())
        .collect::<Vec<_>>()
        .join(sep)
}

fn cast_sql(sql: &str, ty: &Type) -> Result<Expr> {
    Ok(Expr {
        sql: format!("CAST({sql} AS {})", sql_type(ty)?),
        ty: ty.clone(),
    })
}
