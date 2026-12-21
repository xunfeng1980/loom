//! Narrow release contract for a validated anonymous RecordInput:
//! read -> (filter | project)* -> one global aggregate.
use super::{argument, index, op, pb, HostPolicy, PolicyDenial, Requirements, R, X};
use crate::{runtime, Program};
use anyhow::{bail, ensure, Context, Result};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Debug)]
pub(super) struct Grant {
    read: pb::ReadRel,
    // One slot per exposed field in trusted decoder order. None means granted.
    denied: Vec<Option<String>>,
    aggregates: BTreeSet<String>,
}

impl HostPolicy {
    /// Restrict results to one global aggregate over a host-selected fixed integer layout.
    /// The reference must be trusted independently of the submitted plan. Only its
    /// physical read is reused. Existing capability and function restrictions still apply.
    pub fn with_aggregate_policy(
        mut self,
        reference: &Program,
        columns: &[&str],
        aggregates: &[&str],
    ) -> Result<Self> {
        ensure!(self.aggregate.is_none(), "duplicate aggregate policy");
        let decoder = reference
            .fixed_record()
            .context("expected a trusted fixed RecordInput")?;
        let names = decoder.columns();
        let allowed = columns.iter().copied().collect::<BTreeSet<_>>();
        ensure!(
            !allowed.is_empty() && allowed.len() == columns.len(),
            "expected unique allowed columns"
        );
        for name in &allowed {
            ensure!(
                names.iter().filter(|(n, _)| n == *name).count() == 1,
                "unknown or ambiguous trusted column: {name}"
            );
        }
        let mut functions = BTreeSet::new();
        for &name in aggregates {
            ensure!(
                matches!(name, "count" | "sum" | "avg" | "min" | "max")
                    && functions.insert(name.to_owned()),
                "unknown or duplicate aggregate: {name}"
            );
        }
        ensure!(!functions.is_empty(), "missing aggregate grant");
        self.aggregate = Some(Arc::new(Grant {
            read: reference.source_read()?.clone(),
            denied: names
                .iter()
                .map(|(name, _)| (!allowed.contains(name.as_str())).then(|| name.clone()))
                .collect(),
            aggregates: functions,
        }));
        Ok(self)
    }
}

impl Grant {
    pub(super) fn check(&self, plan: &pb::Plan, requirements: &Requirements) -> Result<()> {
        // Rebinding a named table must never confer this anonymous byte grant.
        ensure!(
            matches!(requirements.reads.as_slice(), [r] if r.kind == "anonymous"),
            "aggregate policy requires one anonymous RecordInput"
        );
        let root = runtime::root(plan)?;
        let Some(R::Aggregate(aggregate)) = root.input.as_ref().and_then(|r| r.rel_type.as_ref())
        else {
            bail!("aggregate policy requires a global aggregate at the root");
        };
        ensure!(
            aggregate.groupings.is_empty()
                && aggregate.grouping_expressions.is_empty()
                && !aggregate.measures.is_empty(),
            "aggregate policy requires one global result row"
        );
        let scope = self.source(aggregate.input.as_deref())?;
        // Validate every measure, including any dropped by an emit mapping.
        for measure in &aggregate.measures {
            let function = measure.measure.as_ref().context("missing measure")?;
            let name = op(plan, function.function_reference)?;
            ensure!(self.aggregates.contains(name), "aggregate denied: {name}");
            for arg in &function.arguments {
                scope.check(argument(arg)?)?;
            }
        }
        Ok(())
    }

    fn source(&self, node: Option<&pb::Rel>) -> Result<Scope<'_>> {
        match node.and_then(|r| r.rel_type.as_ref()) {
            Some(R::Read(read)) => {
                // Includes the complete canonical decoder payload and base schema.
                ensure!(
                    read.as_ref() == &self.read,
                    "trusted record layout mismatch"
                );
                Ok(Scope::Physical(&self.denied))
            }
            Some(R::Filter(filter)) => {
                let scope = self.source(filter.input.as_deref())?;
                scope.check(filter.condition.as_deref().context("missing filter")?)?;
                Ok(scope)
            }
            Some(R::Project(project)) => {
                let scope = self.source(project.input.as_deref())?;
                // The profile accepts only the newly computed slots in order.
                // Every slot must be authorized, even if an outer project drops it.
                for expr in &project.expressions {
                    scope.check(expr)?;
                }
                Ok(Scope::CheckedProjection)
            }
            _ => bail!("unsupported relation below global aggregate"),
        }
    }
}

enum Scope<'a> {
    Physical(&'a [Option<String>]),
    CheckedProjection,
}

impl Scope<'_> {
    // Program::load has already validated field indices, types, emit order,
    // expression depth and function signatures. Never infer lineage from aliases.
    fn check(&self, expr: &pb::Expression) -> Result<()> {
        match expr.rex_type.as_ref() {
            Some(X::Literal(_)) => {}
            Some(X::Selection(_)) => {
                if let Self::Physical(fields) = self {
                    if let Some(name) = fields.get(index(expr)?).context("invalid record slot")? {
                        bail!(PolicyDenial::Column(name.clone()));
                    }
                }
            }
            Some(X::Cast(cast)) => self.check(cast.input.as_deref().context("missing cast")?)?,
            Some(X::ScalarFunction(f)) => {
                for arg in &f.arguments {
                    self.check(argument(arg)?)?;
                }
            }
            Some(X::IfThen(case)) => {
                for branch in &case.ifs {
                    self.check(branch.r#if.as_ref().context("missing IF")?)?;
                    self.check(branch.then.as_ref().context("missing THEN")?)?;
                }
                self.check(case.r#else.as_deref().context("missing ELSE")?)?;
            }
            _ => bail!("unsupported aggregate policy expression"),
        }
        Ok(())
    }
}
