//! Explicit import of single-file scans. Only the host supplies bytes. Never
//! expose the lowered anonymous program without its original input constraint.
use crate::{
    builder::{self, PlanBuilder},
    program, runtime, Backend, Cell, Error, ExecutionUsage, Fallibility, HostCatalog, HostPolicy,
    Program, Requirements, Result, RunLimits, Schema, Stage, StaticBounds, MAX_PLAN_BYTES,
};
use loom_ir::{
    indexed::Plan as Ranges,
    sidecar::{compute_chunk_hash, SidecarOverlay},
};
use prost::Message;
use substrait_prost::{read_rel::ReadType, rel::RelType, Plan};

mod gather;
use gather::Gather;

const DECODE: &str = "type.googleapis.com/loom.scan.v1.DecodeScan";
const FIXED: &str = "type.googleapis.com/loom.scan.v1.FixedWidthScan";

pub struct FileProgram {
    lowered: Program,
    profile: &'static str,
    hash: blake3::Hash,
    minimum: ExecutionUsage,
    digest: String,
    gather: Option<Gather>,
}

fn invalid(detail: impl ToString) -> Error {
    Error::validate("invalid_file_plan", detail.to_string())
}

fn unsupported(detail: &str) -> Error {
    Error::new(Stage::Execute, "backend_unavailable", detail)
}

impl FileProgram {
    /// Recognize only file-bound wire profiles. Portable plans (including
    /// malformed ones) remain exclusively the responsibility of Program::load.
    pub fn parse(bytes: &[u8]) -> Result<Option<Self>> {
        if bytes.len() > MAX_PLAN_BYTES {
            return Err(Error::load(
                "invalid_plan_size",
                "file plan exceeds size limit",
            ));
        }
        let Ok(plan) = Plan::decode(bytes) else {
            return Ok(None);
        };
        if plan
            .version
            .as_ref()
            .is_some_and(|v| v.producer == builder::PRODUCER)
        {
            return Ok(None);
        }
        let Ok(read) = runtime::source_read(&plan) else {
            return Ok(None);
        };
        let Some(ReadType::ExtensionTable(table)) = &read.read_type else {
            return Ok(None);
        };
        let url = table.detail.as_ref().map(|d| d.type_url.as_str());
        if matches!(url, Some(DECODE | FIXED | crate::indexed::URL))
            && plan.encoded_len() != bytes.len()
        {
            return Err(invalid("noncanonical or unknown protobuf fields"));
        }
        let (profile, lowered, minimum, digest, gather) = match url {
            Some(DECODE) => {
                let (lowered, scan) = decode(bytes)?;
                (
                    DECODE,
                    lowered,
                    decode_usage(&scan),
                    format!("blake3:{}", scan.hash),
                    None,
                )
            }
            Some(FIXED) => {
                let projection = loom_decode::decode(bytes).map_err(invalid)?;
                let (lowered, gather) = Gather::new(projection.ranges, projection.rows)?;
                (
                    FIXED,
                    lowered,
                    gather.usage(projection.file_size)?,
                    format!("blake3:{}", projection.hash),
                    Some(gather),
                )
            }
            Some(crate::indexed::URL) => {
                let overlay =
                    SidecarOverlay::decode(bytes).map_err(|e| invalid(format!("{e:?}")))?;
                let (ranges, rows) = Ranges::verified(&overlay).map_err(invalid)?;
                if ranges.version.is_some() || ranges.sources != [""] || overlay.bindings.len() != 1
                {
                    return Err(unsupported(
                        "file execution requires one anonymous file, not a snapshot",
                    ));
                }
                let binding = &overlay.bindings[0];
                let (lowered, gather) = Gather::new(ranges, rows)?;
                (
                    crate::indexed::URL,
                    lowered,
                    gather.usage(binding.host_data_range.1)?,
                    binding.content_hash.clone(),
                    Some(gather),
                )
            }
            _ => return Ok(None),
        };
        if gather.is_some() {
            let base = read
                .base_schema
                .as_ref()
                .ok_or_else(|| invalid("missing scan schema"))?;
            let types = &base
                .r#struct
                .as_ref()
                .ok_or_else(|| invalid("missing scan types"))?
                .types;
            if lowered.schema().names != base.names || &lowered.schema().types != types {
                return Err(invalid("file scan output schema changed during import"));
            }
        }
        Ok(Some(Self {
            lowered,
            profile,
            hash: blake3::hash(bytes),
            minimum,
            digest,
            gather,
        }))
    }

    pub fn profile(&self) -> &'static str {
        self.profile
    }
    pub fn hash(&self) -> &blake3::Hash {
        &self.hash
    }
    pub fn input_size(&self) -> usize {
        self.minimum.input_bytes
    }
    pub fn input_digest(&self) -> &str {
        &self.digest
    }
    pub fn schema(&self) -> &Schema {
        self.lowered.schema()
    }
    pub fn requirements(&self) -> &Requirements {
        self.lowered.requirements()
    }
    pub fn fallibility(&self) -> Fallibility {
        self.lowered.fallibility()
    }
    pub fn static_bounds(&self) -> StaticBounds {
        let mut bounds = self.lowered.static_bounds();
        bounds.max_input_bytes = Some(self.minimum.input_bytes);
        if let Some(gather) = &self.gather {
            bounds.max_scratch_bytes = bounds
                .max_scratch_bytes
                .and_then(|n| n.checked_add(gather.bytes));
        } else {
            bounds.max_scratch_bytes = bounds
                .max_scratch_bytes
                .map(|n| n.max(self.minimum.scratch_bytes));
        }
        bounds
    }

    pub fn preflight(&self, policy: &HostPolicy) -> Result<()> {
        // A gathered file can lower to a different anonymous byte layout.
        policy
            .ensure_no_aggregate_policy()
            .map_err(|e| Error::bind("policy_denied", e.to_string()))?;
        let catalog = HostCatalog::new()
            .with_policy(policy.clone())
            .with_input(Vec::new());
        self.lowered.preflight(&catalog, Backend::Jit)?;
        Ok(())
    }

    /// Check the external file and staging costs before opening the host input.
    pub fn check_limits(&self, limits: &RunLimits) -> Result<()> {
        limits.check_usage(self.minimum)
    }

    pub fn run(
        &self,
        bytes: Vec<u8>,
        policy: &HostPolicy,
        limits: &RunLimits,
    ) -> Result<Vec<Vec<Cell>>> {
        self.preflight(policy)?;
        self.check_limits(limits)?;
        if bytes.len() != self.minimum.input_bytes || compute_chunk_hash(&bytes) != self.digest {
            return Err(Error::bind(
                "input_mismatch",
                "file size or BLAKE3 does not match the plan",
            ));
        }
        let mut remaining = *limits;
        let input = if let Some(gather) = &self.gather {
            remaining.max_scratch_bytes -= gather.bytes;
            // The JIT sees staged record bytes. The original file was charged
            // against the host input limit and the full staging buffer is scratch.
            remaining.max_input_bytes = gather.bytes;
            gather.pack(&bytes)?
        } else {
            bytes
        };
        let catalog = HostCatalog::new()
            .with_policy(policy.clone())
            .with_input(input);
        self.lowered.run(&catalog, &remaining)
    }
}

// The verified fold has at most program::MAX_ROWS rows. Reserve the same
// full scan grant for the file runner and the windowed DecodeProgram API.
pub(crate) fn decode_usage(scan: &program::Program) -> ExecutionUsage {
    let rows = scan.rows as usize;
    let bytes = rows * size_of::<i32>();
    ExecutionUsage {
        steps: rows,
        input_bytes: scan.size as usize,
        output_cells: rows,
        output_bytes: bytes,
        scratch_bytes: bytes,
    }
}

fn decode(bytes: &[u8]) -> Result<(Program, program::Program)> {
    let mut scan = None;
    let checked = loom_ir::substrait::plan::validate(bytes, 0, |leaf| {
        scan = Some(program::verify(leaf)?);
        Ok(())
    })
    .map_err(invalid)?;
    checked.authorize_buffer(true).map_err(invalid)?;
    let scan = scan.ok_or_else(|| invalid("missing DecodeScan"))?;
    let mut plan = checked.plan().clone();
    // An omitted mapping on a global aggregate means direct measure order.
    // L2S1 requires this identity mapping to be explicit.
    if let Some(RelType::Aggregate(agg)) = runtime::root_mut(&mut plan)?
        .input
        .as_mut()
        .and_then(|r| r.rel_type.as_mut())
    {
        if agg.common.is_none() && agg.groupings.is_empty() && agg.grouping_expressions.is_empty() {
            use substrait_prost::{
                rel_common::{Emit, EmitKind},
                RelCommon,
            };
            agg.common = Some(RelCommon {
                emit_kind: Some(EmitKind::Emit(Emit {
                    output_mapping: (0..agg.measures.len() as i32).collect(),
                })),
                ..Default::default()
            });
        }
    }
    let read = builder::decode(&scan.first, &scan.next)?;
    let portable = PlanBuilder::new().root(read.clone(), vec!["value".into()]);
    let Some(RelType::Read(anonymous)) = read.rel_type else {
        return Err(invalid("missing DecodeInput"));
    };
    runtime::replace_read(runtime::root_mut(&mut plan)?.input.as_mut(), |original| {
        if original.base_schema != anonymous.base_schema {
            return Err(invalid("DecodeScan schema mismatch"));
        }
        original.read_type = anonymous.read_type;
        Ok(())
    })?;
    plan.version = portable.version;
    if plan.execution_behavior.is_none() {
        plan.execution_behavior = portable.execution_behavior;
    }
    if !plan.expected_type_urls.is_empty() && plan.expected_type_urls != [DECODE] {
        return Err(invalid("unexpected physical declarations"));
    }
    plan.expected_type_urls = portable.expected_type_urls;
    let lowered = Program::load(&plan.encode_to_vec())?;
    if lowered.schema().types != checked.output_types()
        || lowered.schema().names != checked.root().names
    {
        return Err(invalid("file plan output schema changed during import"));
    }
    Ok((lowered, scan))
}
