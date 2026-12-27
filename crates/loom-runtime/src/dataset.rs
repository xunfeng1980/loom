//! One original file and its Substrait decoder, transported in a regular tar.
//! The host supplies the reader and all authority. No entry is ever extracted.
//! Checksums detect corruption, not a malicious publisher.
use crate::{
    Backend, Cell, Error, FileProgram, HostCatalog, HostPolicy, Program, Result, RunLimits, Schema,
    Stage, StreamOptions,
};
use std::io::{self, Read, Seek, SeekFrom, Write};

mod archive;

fn invalid(detail: impl ToString) -> Error {
    Error::load("invalid_dataset", detail.to_string())
}

// Keep file pins and anonymous inputs distinct even after lowering.
enum Decoder {
    Pinned(Box<FileProgram>),
    Anonymous(Box<Program>),
}

impl Decoder {
    fn load(plan: &[u8]) -> Result<Self> {
        if let Some(file) = FileProgram::parse(plan)? {
            return Ok(Self::Pinned(Box::new(file)));
        }
        let program = Program::load(plan)?;
        if !program.expects_anonymous_input() {
            return Err(Error::bind(
                "invalid_dataset_input",
                "a dataset requires one anonymous byte input or a single pinned file",
            ));
        }
        Ok(Self::Anonymous(Box::new(program)))
    }

    fn preflight(
        &self,
        size: Option<u64>,
        policy: &HostPolicy,
        limits: &RunLimits,
        stream: Option<StreamOptions>,
    ) -> Result<()> {
        let budget = |message| Error::new(Stage::ResourceLimit, "input_budget", message);
        if size.is_some_and(|n| n > limits.max_input_bytes as u64) {
            return Err(budget("dataset exceeds host input budget"));
        }
        if stream.is_some_and(|options| options.window_rows.is_some()) {
            return Err(Error::new(
                Stage::Execute,
                "unsupported_streaming",
                "a dataset publishes only a final result after verification",
            ));
        }
        match self {
            Self::Pinned(file) => {
                if size.is_some_and(|n| n != file.input_size() as u64) {
                    return Err(Error::bind(
                        "input_mismatch",
                        "dataset length differs from file plan",
                    ));
                }
                if stream.is_some() {
                    return Err(Error::new(
                        Stage::Execute,
                        "unsupported_streaming",
                        "file-bound datasets require buffered execution",
                    ));
                }
                file.preflight(policy)?;
                file.check_limits(limits)
            }
            Self::Anonymous(program) => {
                let catalog = HostCatalog::new()
                    .with_policy(policy.clone())
                    .with_input(Vec::new());
                let bound = program.bind(&catalog)?;
                bound.preflight(Backend::Jit)?;
                if let Some(options) = stream {
                    if size.is_some_and(|n| n > options.max_input_bytes) {
                        return Err(budget("dataset exceeds stream input budget"));
                    }
                    bound.stream(Backend::Jit, limits, options)?;
                } else if let Some(size) = size {
                    check_buffered_size(program, size, limits)?;
                }
                Ok(())
            }
        }
    }
}

fn check_buffered_size(program: &Program, size: u64, limits: &RunLimits) -> Result<()> {
    let plan_max = program
        .static_bounds()
        .max_input_bytes
        .unwrap_or(usize::MAX);
    if size > limits.max_input_bytes as u64 {
        return Err(Error::new(
            Stage::ResourceLimit,
            "input_budget",
            "dataset exceeds host input budget",
        ));
    }
    if size > plan_max.min(RunLimits::default().max_input_bytes) as u64 {
        return Err(Error::new(
            Stage::ResourceLimit,
            "input_budget",
            "dataset exceeds buffered plan limit, use a supported streaming aggregate",
        ));
    }
    Ok(())
}

// The caller has already checked the effective plan, grants and byte limit.
fn verified_bytes<R: Read>(
    mut payload: archive::Payload<R>,
    meta: &archive::Metadata,
) -> Result<Vec<u8>> {
    // Never reserve an untrusted declared size before receiving the bytes.
    let mut data = Vec::new();
    payload.read_to_end(&mut data).map_err(invalid)?;
    payload.finish(meta)?;
    Ok(data)
}

/// A single-use cursor positioned immediately before the first data byte.
pub struct Dataset<R> {
    meta: archive::Metadata,
    decoder: Decoder,
    reader: R,
}

impl<R: Read> Dataset<R> {
    /// Read bounded metadata only. No byte from the original file is requested.
    pub fn open(mut reader: R) -> Result<Self> {
        let meta = archive::open(&mut reader)?;
        let decoder = Decoder::load(&meta.plan)?;
        if let Decoder::Pinned(file) = &decoder {
            if file.input_size() as u64 != meta.size
                || file.input_digest() != format!("blake3:{}", meta.digest)
            {
                return Err(Error::bind(
                    "input_mismatch",
                    "dataset length or checksum differs from file plan",
                ));
            }
        }
        Ok(Self {
            meta,
            decoder,
            reader,
        })
    }

    pub fn schema(&self) -> &Schema {
        match &self.decoder {
            Decoder::Pinned(file) => file.schema(),
            Decoder::Anonymous(program) => program.schema(),
        }
    }

    pub fn plan_bytes(&self) -> &[u8] {
        &self.meta.plan
    }

    /// Identifies the exact original Substrait bytes, including file pins.
    pub fn plan_digest(&self) -> blake3::Hash {
        *match &self.decoder {
            Decoder::Pinned(file) => file.hash(),
            Decoder::Anonymous(program) => program.hash(),
        }
    }

    /// A pinned file plan cannot be turned into a generic decoder by unpacking it.
    pub fn reusable(&self) -> bool {
        matches!(self.decoder, Decoder::Anonymous(_))
    }

    pub fn input_size(&self) -> u64 {
        self.meta.size
    }

    /// Declared digest only. Reading through EOF is required to check it.
    pub fn input_digest(&self) -> &blake3::Hash {
        &self.meta.digest
    }

    /// Useful at schema binding. Execution always repeats this check.
    pub fn preflight(
        &self,
        policy: &HostPolicy,
        limits: &RunLimits,
        stream: Option<StreamOptions>,
    ) -> Result<()> {
        self.decoder
            .preflight(Some(self.meta.size), policy, limits, stream)
    }

    /// Confirm the entire transport before reusing the recipe. The sample is
    /// hashed and discarded. This checks no measurement values and grants no
    /// authority over the next input.
    pub fn into_reusable_plan(
        self,
        policy: &HostPolicy,
        limits: &RunLimits,
        stream: Option<StreamOptions>,
    ) -> Result<Program> {
        self.preflight(policy, limits, stream)?;
        let Decoder::Anonymous(program) = self.decoder else {
            return Err(Error::bind(
                "input_mismatch",
                "cannot reuse a file-bound decoder",
            ));
        };
        let mut payload = archive::Payload::new(self.reader, self.meta.size);
        io::copy(&mut payload, &mut io::sink()).map_err(invalid)?;
        payload.finish(&self.meta)?;
        Ok(*program)
    }

    /// Apply a separately supplied anonymous plan to the original bytes.
    /// The archived decoder is never executed and supplies no authority.
    /// The caller must explicitly choose the new plan and the source package.
    pub fn run_with(
        self,
        program: &Program,
        policy: &HostPolicy,
        limits: &RunLimits,
    ) -> Result<Vec<Vec<Cell>>> {
        if !program.expects_anonymous_input() {
            return Err(Error::bind(
                "invalid_dataset_input",
                "a replacement program requires one anonymous byte input",
            ));
        }
        let mut catalog = HostCatalog::new()
            .with_policy(policy.clone())
            .with_input(Vec::new());
        program.preflight(&catalog, Backend::Jit)?;
        check_buffered_size(program, self.meta.size, limits)?;
        let payload = archive::Payload::new(self.reader, self.meta.size);
        catalog.set_input(verified_bytes(payload, &self.meta)?);
        program.run(&catalog, limits)
    }

    /// No rows escape until the final record, both checksums, padding and EOF
    /// have been accepted. The same reader supplies metadata and payload.
    pub fn run(
        self,
        policy: &HostPolicy,
        limits: &RunLimits,
        stream: Option<StreamOptions>,
    ) -> Result<Vec<Vec<Cell>>> {
        self.preflight(policy, limits, stream)?;
        let mut payload = archive::Payload::new(self.reader, self.meta.size);
        if let (Decoder::Anonymous(program), Some(options)) = (&self.decoder, stream) {
            let catalog = HostCatalog::new()
                .with_policy(policy.clone())
                .with_input(Vec::new());
            let bound = program.bind(&catalog)?;
            let mut rows = None;
            bound
                .stream(Backend::Jit, limits, options)?
                .read_from(&mut payload, |execution| {
                    if rows.replace(execution.rows).is_some() {
                        return Err(io::Error::other("expected one final stream result"));
                    }
                    Ok(())
                })?;
            payload.finish(&self.meta)?;
            return rows.ok_or_else(|| invalid("missing final stream result"));
        }

        let data = verified_bytes(payload, &self.meta)?;
        match self.decoder {
            Decoder::Pinned(file) => file.run(data, policy, limits),
            Decoder::Anonymous(program) => {
                let catalog = HostCatalog::new()
                    .with_policy(policy.clone())
                    .with_input(data);
                program.run(&catalog, limits)
            }
        }
    }
}

/// Check the producer's decoder and grants before opening a source file.
pub fn preflight_pack(
    plan: &[u8],
    policy: &HostPolicy,
    limits: &RunLimits,
    stream: Option<StreamOptions>,
) -> Result<()> {
    pack_decoder(plan, policy)?.preflight(None, policy, limits, stream)
}

fn pack_decoder(plan: &[u8], policy: &HostPolicy) -> Result<Decoder> {
    // Publishing the whole input cannot satisfy an aggregate-only restriction.
    policy
        .ensure_no_aggregate_policy()
        .map_err(|e| Error::bind("policy_denied", e.to_string()))?;
    Decoder::load(plan)
}

/// Prepare a dataset in private, empty staging storage. Read back and actually
/// decode the staged bytes before allowing the caller to publish them. On
/// failure the caller must discard the staging file.
pub fn pack(
    plan: &[u8],
    mut source: impl Read + Seek,
    staging: &mut (impl Read + Write + Seek),
    policy: &HostPolicy,
    limits: &RunLimits,
    stream: Option<StreamOptions>,
) -> Result<usize> {
    let decoder = pack_decoder(plan, policy)?;
    let size = source.seek(SeekFrom::End(0)).map_err(invalid)?;
    source.rewind().map_err(invalid)?;
    decoder.preflight(Some(size), policy, limits, stream)?;
    archive::write(staging, plan, source, size)?;
    let dataset = Dataset::open(staging)?;
    Ok(dataset.run(policy, limits, stream)?.len())
}
