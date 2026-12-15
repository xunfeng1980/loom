use crate::{
    files::{Batch, FileVersion, CODECS},
    native,
    wasm::Guest,
};
use anyhow::{ensure, Context, Result};
use loom_ffi::jit::physical::duckdb::{BoundVectors, DuckDbCache};
use loom_ffi::{interp::physical::VerifiedKernel, jit::physical::KernelCache};
use serde_json::{json, Value};
use std::{path::PathBuf, rc::Rc, time::Instant};
use wasmtime::{Engine, Module};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Native,
    Wasm,
    Interp,
    Jit,
    DuckDb,
    DuckDbCached,
}

impl Backend {
    fn direct(self) -> bool {
        matches!(self, Self::DuckDb | Self::DuckDbCached)
    }
}

// A slot belongs to exactly one batch index in this scan's immutable
// manifest. BoundVectors owns both the compiled code and the checked bytes.
struct VerifiedBatch {
    version: FileVersion,
    vectors: Vec<BoundVectors>,
}

#[derive(Default)]
pub struct Timings {
    read_hash: u128,
    batch_cache: u128,
    batch_hits: usize,
    batch_misses: usize,
    verify: u128,
    bind: u128,
    compile: u128,
    guest_setup: u128,
    decode: u128,
    pub bridge: u128,
    pub fused: u128,
    pub direct_chunks: usize,
    pub heap_strings: usize,
    checks: usize,
    templates: usize,
    compilations: usize,
    hits: usize,
}

impl Timings {
    pub fn result(&self, elapsed: u128) -> Value {
        let measured = self.read_hash
            + self.batch_cache
            + self.verify
            + self.bind
            + self.compile
            + self.guest_setup
            + self.decode
            + self.bridge
            + self.fused;
        json!({"total_ns":elapsed, "file_read_hash_ns":self.read_hash,"program_verify_ns":self.verify,
            "batch_cache_ns":self.batch_cache,"batch_cache_hits":self.batch_hits,
            "batch_cache_misses":self.batch_misses,
            "input_check_ns":self.bind,"compile_ns":self.compile,"guest_setup_ns":self.guest_setup,
            "decode_ns":self.decode,"bridge_ns":self.bridge,
            "fused_decode_write_ns":self.fused,"direct_chunks":self.direct_chunks,
            "heap_strings":self.heap_strings,"sql_and_other_ns":elapsed.saturating_sub(measured),
            "input_checks":self.checks,"program_verifications":self.templates,
            "compilations":self.compilations,"cache_hits":self.hits})
    }
}

pub enum Output<'a> {
    Buffered(&'a [Vec<u8>; 3]),
    Direct(&'a [BoundVectors]),
}
type BatchView<'a> = (&'a Batch, Output<'a>, usize);

pub struct Scan {
    backend: Backend,
    files: Rc<Vec<Batch>>,
    wasm_dir: PathBuf,
    engine: Option<Engine>,
    guests: [Option<Module>; 3],
    templates: [Option<VerifiedKernel>; 3],
    cache: KernelCache,
    direct_cache: DuckDbCache,
    vectors: Vec<BoundVectors>,
    verified_batches: Vec<Option<VerifiedBatch>>,
    batch: usize,
    pub pos: usize,
    pub buffers: [Vec<u8>; 3],
    pub times: Timings,
}

impl Scan {
    pub fn new(backend: Backend, files: Rc<Vec<Batch>>, wasm_dir: PathBuf) -> Self {
        let mut verified_batches = Vec::new();
        if backend == Backend::DuckDbCached {
            verified_batches.resize_with(files.len(), || None);
        }
        Self {
            backend,
            files,
            verified_batches,
            wasm_dir,
            engine: None,
            guests: Default::default(),
            templates: Default::default(),
            cache: KernelCache::default(),
            direct_cache: DuckDbCache::default(),
            vectors: Vec::with_capacity(3),
            batch: 0,
            pos: 0,
            buffers: Default::default(),
            times: Timings::default(),
        }
    }
    pub fn reset(&mut self) {
        self.pos = 0;
        self.batch = 0;
        self.times = Timings::default();
    }
    // Every query decodes into fresh DuckDB chunks, including on cache hits.
    pub fn current(&mut self) -> Result<Option<BatchView<'_>>> {
        if self.batch == 0 || self.pos == self.files[self.batch - 1].rows {
            if self.batch == self.files.len() {
                return Ok(None);
            }
            self.decode_next()?;
            self.batch += 1;
            self.pos = 0;
        }
        let output = match self.backend {
            Backend::DuckDbCached => {
                let batch = self.verified_batches[self.batch - 1]
                    .as_ref()
                    .context("missing verified batch")?;
                Output::Direct(&batch.vectors)
            }
            Backend::DuckDb => Output::Direct(&self.vectors),
            _ => Output::Buffered(&self.buffers),
        };
        Ok(Some((&self.files[self.batch - 1], output, self.pos)))
    }

    fn decode_next(&mut self) -> Result<()> {
        let batch = &self.files[self.batch];
        let times = &mut self.times;
        let version = if self.backend == Backend::DuckDbCached {
            let t = Instant::now();
            let slot = &mut self.verified_batches[self.batch];
            let previous = slot.take();
            let version = batch.version()?;
            if let Some(hit) = previous.filter(|entry| entry.version == version) {
                *slot = Some(hit);
                times.batch_hits += 1;
                times.batch_cache += t.elapsed().as_nanos();
                return Ok(());
            }
            times.batch_misses += 1;
            times.batch_cache += t.elapsed().as_nanos();
            Some(version)
        } else {
            None
        };
        let t = Instant::now();
        self.vectors.clear();
        let raw = Rc::new(batch.read()?);
        let mut offset = 0;
        times.read_hash += t.elapsed().as_nanos();
        for (i, input) in batch.columns(&raw).into_iter().enumerate() {
            let (kind, name) = CODECS[i];
            let out = &mut self.buffers[i];
            if !self.backend.direct() {
                out.resize(batch.output[i], 0);
            }
            match self.backend {
                Backend::Native => {
                    let t = Instant::now();
                    native::decode(kind, input, batch.rows, out);
                    times.decode += t.elapsed().as_nanos();
                }
                Backend::Wasm => {
                    if self.guests[i].is_none() {
                        let t = Instant::now();
                        let engine = self.engine.get_or_insert_with(Engine::default);
                        let bin = std::fs::read(self.wasm_dir.join(format!("{name}.wasm")))?;
                        self.guests[i] = Some(Module::from_binary(engine, &bin)?);
                        times.compile += t.elapsed().as_nanos();
                        times.compilations += 1;
                    } else {
                        times.hits += 1;
                    }
                    // AnyBlox guest state retains pointers to file metadata.
                    // Instantiate a fresh guest for a new input, reusing code.
                    let t = Instant::now();
                    let mut guest = Guest::instantiate(
                        self.engine.as_ref().unwrap(),
                        self.guests[i].as_ref().unwrap(),
                        input,
                        batch.rows,
                        if i == 2 { 3 } else { 1 },
                    )?;
                    times.guest_setup += t.elapsed().as_nanos();
                    let t = Instant::now();
                    guest.decode()?;
                    times.decode += t.elapsed().as_nanos();
                    let t = Instant::now();
                    if i == 2 {
                        for (col, l) in batch.strings.iter().enumerate() {
                            guest.copy_column(col, 0, &mut out[l.valid..l.offsets])?;
                            guest.copy_column(col, 1, &mut out[l.offsets..l.payload])?;
                            guest.copy_column(col, 2, &mut out[l.payload..l.payload + l.len])?;
                        }
                    } else {
                        guest.copy_column(0, 1, out)?;
                    }
                    times.bridge += t.elapsed().as_nanos();
                }
                Backend::Interp | Backend::Jit | Backend::DuckDb | Backend::DuckDbCached => {
                    if self.templates[i].is_none() {
                        let t = Instant::now();
                        self.templates[i] =
                            Some(VerifiedKernel::verify(kind).map_err(anyhow::Error::msg)?);
                        times.verify += t.elapsed().as_nanos();
                        times.templates += 1;
                    }
                    let verified = self.templates[i].as_ref().unwrap();
                    if self.backend.direct() {
                        let before = self.direct_cache.compilations();
                        let t = Instant::now();
                        let code = self
                            .direct_cache
                            .get(verified)
                            .map_err(anyhow::Error::msg)?;
                        if self.direct_cache.compilations() != before {
                            times.compile += t.elapsed().as_nanos();
                            times.compilations += 1;
                        } else {
                            times.hits += 1;
                        }
                        let t = Instant::now();
                        let end = offset + input.len();
                        self.vectors.push(
                            code.bind(raw.clone(), offset..end, batch.rows)
                                .map_err(anyhow::Error::msg)?,
                        );
                        times.bind += t.elapsed().as_nanos();
                        times.checks += 1;
                        offset = end;
                        continue;
                    }
                    let t = Instant::now();
                    let bound = verified
                        .bind(input, batch.rows)
                        .map_err(anyhow::Error::msg)?;
                    ensure!(bound.output_len() == out.len(), "output layout mismatch");
                    times.bind += t.elapsed().as_nanos();
                    times.checks += 1;
                    if self.backend == Backend::Jit {
                        let before = self.cache.compilations();
                        let t = Instant::now();
                        let code = self.cache.get(verified).map_err(anyhow::Error::msg)?;
                        let lookup = t.elapsed().as_nanos();
                        let t = Instant::now();
                        code.decode(&bound, out).map_err(anyhow::Error::msg)?;
                        times.decode += t.elapsed().as_nanos();
                        if self.cache.compilations() != before {
                            times.compile += lookup;
                            times.compilations += 1;
                        } else {
                            times.hits += 1;
                        }
                    } else {
                        let t = Instant::now();
                        bound.interpret(out).map_err(anyhow::Error::msg)?;
                        times.decode += t.elapsed().as_nanos();
                    }
                }
            }
        }
        if let Some(version) = version {
            // Publish only after the digest and all three bindings succeed.
            let t = Instant::now();
            ensure!(
                batch.version()? == version,
                "file changed during verification"
            );
            self.verified_batches[self.batch] = Some(VerifiedBatch {
                version,
                vectors: std::mem::take(&mut self.vectors),
            });
            times.batch_cache += t.elapsed().as_nanos();
        }
        Ok(())
    }
}
