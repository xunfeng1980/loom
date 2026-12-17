//! Portable capabilities are derived from the verified tree. A producer
//! cannot declare its own grants, install a function or choose the host.
use super::{fallibility::Risk, Program};
use anyhow::{bail, ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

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

    const PORTABLE: [Self; 7] = [
        Self::Decode,
        Self::Arithmetic,
        Self::Compare,
        Self::Boolean,
        Self::Aggregate,
        Self::Join,
        Self::Sort,
    ];

    // Function library and required grant are different facts. For example,
    // sum:i32 uses the arithmetic library but requires an aggregate grant.
    pub(super) fn function(op: &str) -> Result<(&'static str, Self)> {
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
    pub capabilities: BTreeSet<Capability>,
    pub functions: BTreeMap<String, Capability>,
}

impl Requirements {
    pub(super) fn function(&mut self, sig: &str) -> Result<()> {
        let op = sig
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("invalid signature"))?
            .0;
        let (_, grant) = Capability::function(op)?;
        self.capabilities.insert(grant);
        if !self.functions.contains_key(sig) {
            self.functions.insert(sig.into(), grant);
        }
        Ok(())
    }
}

/// Stable rejection reasons for hosts and conformance adapters. Execution
/// APIs preserve this type inside anyhow::Error for downcasting.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDenial {
    Capability(Capability),
    Function(String),
    Fallible(BTreeSet<Risk>),
    Nullable(String),
}

impl std::fmt::Display for PolicyDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capability(c) => write!(f, "capability denied: {}", c.name()),
            Self::Function(sig) => write!(f, "function denied: {sig}"),
            Self::Fallible(risks) => write!(f, "fallible program: {risks:?}"),
            Self::Nullable(name) => write!(f, "nullable output denied: {name}"),
        }
    }
}

impl std::error::Error for PolicyDenial {}

/// An explicit policy starts with no privileged operations. Structural
/// expressions (literals, column references, CASE, casts) remain available.
#[derive(Debug, Default, Clone)]
pub struct HostPolicy {
    grants: BTreeSet<Capability>,
    functions: Option<BTreeSet<String>>,
    reject_fallible: bool,
    reject_nullable: bool,
}

impl HostPolicy {
    /// Compatibility profile for the closed portable instruction set.
    /// This never grants a file path, a buffer, network or an executor.
    pub fn portable() -> Self {
        Self {
            grants: Capability::PORTABLE.into(),
            ..Default::default()
        }
    }

    pub fn only(names: &[&str]) -> Result<Self> {
        let mut policy = Self::default();
        for &name in names {
            let Some(c) = Capability::PORTABLE.into_iter().find(|c| c.name() == name) else {
                bail!("unknown capability: {name}")
            };
            ensure!(policy.grants.insert(c), "duplicate capability: {name}");
        }
        Ok(policy)
    }

    /// Restrict named functions further, without granting any capability.
    pub fn with_functions(mut self, signatures: &[&str]) -> Result<Self> {
        let mut allowed = BTreeSet::new();
        for &sig in signatures {
            let Some((name, _)) = sig.split_once(':') else {
                bail!("expected an exact function signature")
            };
            Capability::function(name)?;
            ensure!(allowed.insert(sig.to_owned()), "duplicate function: {sig}");
        }
        self.functions = Some(allowed);
        Ok(self)
    }

    /// Refuse plans with any possible data-dependent error, even when the
    /// current input or a conditional branch would avoid the operation.
    pub fn reject_fallible(mut self) -> Self {
        self.reject_fallible = true;
        self
    }

    /// SQL NULL is a normal value. This option requires
    /// every output column to have a non-nullable type.
    pub fn reject_nullable(mut self) -> Self {
        self.reject_nullable = true;
        self
    }

    pub fn authorize(&self, program: &Program) -> Result<()> {
        let needed = program.requirements();
        for &c in &needed.capabilities {
            ensure!(self.grants.contains(&c), PolicyDenial::Capability(c));
        }
        if let Some(allowed) = &self.functions {
            for sig in needed.functions.keys() {
                ensure!(allowed.contains(sig), PolicyDenial::Function(sig.clone()));
            }
        }
        if self.reject_fallible || self.reject_nullable {
            let analysis = program.fallibility();
            if self.reject_fallible {
                analysis.require_infallible()?;
            }
            if self.reject_nullable {
                if let Some(col) = analysis.outputs.iter().find(|col| col.nullable) {
                    bail!(PolicyDenial::Nullable(col.name.clone()));
                }
            }
        }
        Ok(())
    }
}
