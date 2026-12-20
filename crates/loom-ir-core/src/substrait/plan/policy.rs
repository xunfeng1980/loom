//! Validation collects facts. Backend support and host authorization are
//! independent decisions over those facts. Neither check executes a plan.
use super::Result;
use substrait_prost::{plan_rel, Plan, RelRoot, Type};

#[derive(Debug, PartialEq)]
pub enum Need {
    Table(Vec<String>),
    File(Option<String>),
    FolderOrGlob,
    Iceberg,
    Mutation(&'static str),
    Exchange,
    Extension(String),
    MultipleFiles,
    FileSlice,
    FileEncoding,
    Buffer,
    RecordBuffer,
    PinnedDecode,
}

#[derive(Debug, PartialEq)]
pub struct Requirement {
    pub entry: usize,
    pub need: Need,
}

impl Requirement {
    fn permit(&self, tables: &[String], input: Option<&str>) -> Result<()> {
        let denial = |reason: &str| format!("relations[{}]: denied: {reason}", self.entry);
        match &self.need {
            Need::Table(parts) => {
                // Preserve exact part boundaries. A single name containing a
                // dot must never consume a grant for a qualified identifier.
                if parts.iter().any(|n| {
                    n.contains(['.', '/', '\\', ':', '*', '?', '[', ']'])
                        || n.to_ascii_lowercase().starts_with("__loom_")
                }) || !tables.contains(&parts.join("."))
                {
                    return Err(denial("named table not granted in tables"));
                }
            }
            Need::File(_) | Need::Buffer | Need::PinnedDecode => {
                let path = input.ok_or_else(|| denial("file read requires explicit input"))?;
                if path.is_empty()
                    || path.contains(['\0', '*', '?', '[', ']'])
                    || path.contains("://")
                {
                    return Err(denial("expected a single local input path"));
                }
                if let Need::File(Some(uri)) = &self.need {
                    if uri != path
                        && !(path.starts_with('/') && uri.strip_prefix("file://") == Some(path))
                    {
                        return Err(denial("URI differs from granted input"));
                    }
                }
            }
            Need::RecordBuffer => return Err(denial("record input requires a byte buffer")),
            Need::FolderOrGlob => return Err(denial("folder or glob")),
            Need::Iceberg => return Err(denial("no Iceberg dataset grant")),
            Need::Mutation(_) => return Err(denial("read-only policy forbids mutations")),
            Need::Exchange => return Err(denial("no data redistribution grant")),
            Need::Extension(_) => return Err(denial("opaque extension has no grant")),
            Need::MultipleFiles | Need::FileSlice | Need::FileEncoding => (),
        }
        Ok(())
    }
}

/// The selected relation ordinal, resolved output types and requirements
/// across all entries, including unselected roots.
#[derive(Debug, PartialEq)]
pub(super) struct Facts {
    pub(super) entry: usize,
    pub(super) output_types: Vec<Type>,
    pub(super) requirements: Vec<Requirement>,
}

/// A checked plan is reusable. It carries neither a grant nor backend code.
/// Opaque extensions have only their envelopes and children checked.
#[derive(Debug)]
pub struct ValidatedPlan {
    pub(super) plan: Plan,
    pub(super) root: usize,
    pub(super) facts: Facts,
}

impl ValidatedPlan {
    pub fn requirements(&self) -> &[Requirement] {
        &self.facts.requirements
    }
    pub fn result_entry(&self) -> usize {
        self.facts.entry
    }

    /// Normalized by the wire verifier. Backends must consume this exact tree.
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn root(&self) -> &RelRoot {
        match &self.plan.relations[self.facts.entry].rel_type {
            Some(plan_rel::RelType::Root(r)) => r,
            _ => unreachable!("validated result root"),
        }
    }

    pub fn output_types(&self) -> &[Type] {
        &self.facts.output_types
    }

    /// A byte slice cannot authorize a path, table, other extension, or second read.
    /// The decoder separately checks the actual data and any pinned digest.
    pub fn authorize_buffer(&self, supplied: bool) -> Result<()> {
        match self.facts.requirements.as_slice() {
            [] if !supplied => Ok(()),
            [] => Err("unused --input".into()),
            [Requirement {
                need: Need::Buffer | Need::RecordBuffer | Need::PinnedDecode,
                ..
            }] if supplied => Ok(()),
            [Requirement {
                need: Need::Buffer | Need::RecordBuffer | Need::PinnedDecode,
                ..
            }] => Err("program requires --input".into()),
            _ => Err("denied: a byte buffer cannot grant these resources".into()),
        }
    }

    /// At least one payload needs an extension-specific semantic validator.
    pub fn has_opaque_extensions(&self) -> bool {
        self.facts
            .requirements
            .iter()
            .any(|r| matches!(r.need, Need::Extension(_)))
    }

    /// Evaluate the read-only policy for every relation, even unselected roots.
    /// This checks requested resources only and never opens a file or catalog.
    pub fn authorize(&self, tables: &[String], input: Option<&str>) -> Result<()> {
        self.facts
            .requirements
            .iter()
            .try_for_each(|r| r.permit(tables, input))
    }
}
