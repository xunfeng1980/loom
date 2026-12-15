use crate::{
    files::{Batch, CODECS},
    native,
    wasm::Guest,
};
use anyhow::{ensure, Result};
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
}

#[derive(Default)]
pub struct Timings {
    read_hash: u128,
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
            + self.verify
            + self.bind
            + self.compile
            + self.guest_setup
            + self.decode
            + self.bridge
            + self.fused;
        json!({"total_ns":elapsed, "file_read_hash_ns":self.read_hash,"program_verify_ns":self.verify,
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
    batch: usize,
    pub pos: usize,
    pub buffers: [Vec<u8>; 3],
    pub times: Timings,
}

impl Scan {
    pub fn new(backend: Backend, files: Rc<Vec<Batch>>, wasm_dir: PathBuf) -> Self {
        Self {
            backend,
            files,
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
    // Called only from the DuckDB table function. Every query rereads and
    // decodes the bytes, including on warm executions.
    pub fn current(&mut self) -> Result<Option<BatchView<'_>>> {
        if self.batch == 0 || self.pos == self.files[self.batch - 1].rows {
            if self.batch == self.files.len() {
                return Ok(None);
            }
            self.decode_next()?;
            self.batch += 1;
            self.pos = 0;
        }
        let output = if self.backend == Backend::DuckDb {
            Output::Direct(&self.vectors)
        } else {
            Output::Buffered(&self.buffers)
        };
        Ok(Some((&self.files[self.batch - 1], output, self.pos)))
    }

    fn decode_next(&mut self) -> Result<()> {
        let batch = &self.files[self.batch];
        let times = &mut self.times;
        let t = Instant::now();
        self.vectors.clear();
        let raw = Rc::new(batch.read()?);
        let mut offset = 0;
        times.read_hash += t.elapsed().as_nanos();
        for (i, input) in batch.columns(&raw).into_iter().enumerate() {
            let (kind, name) = CODECS[i];
            let out = &mut self.buffers[i];
            if self.backend != Backend::DuckDb {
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
                Backend::Interp | Backend::Jit | Backend::DuckDb => {
                    if self.templates[i].is_none() {
                        let t = Instant::now();
                        self.templates[i] =
                            Some(VerifiedKernel::verify(kind).map_err(anyhow::Error::msg)?);
                        times.verify += t.elapsed().as_nanos();
                        times.templates += 1;
                    }
                    let verified = self.templates[i].as_ref().unwrap();
                    if self.backend == Backend::DuckDb {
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
        Ok(())
    }
}
