//! A deterministic comparison of one compiled program with a hand-written
//! loop over the same fixed record bytes. No file I/O inside timed regions.
use anyhow::{ensure, Result};
use loom_sql::{
    distribution::{compile_with_schema, HostPolicy, Program},
    Backend, Limits,
};
use serde_json::json;
use std::{hint::black_box, time::Instant};

const SCHEMA: &str = include_str!("../../../assets/program-distribution/kaitai/fixed.ksy");
const SQL: &str = include_str!("../../../assets/program-distribution/kaitai/analyze.sql");
const SAMPLE: &[u8; 80] = include_bytes!("../../../assets/program-distribution/kaitai/fixed.bin");
const ROWS: usize = 1_000_000;
const ROUNDS: usize = 9;

#[inline(never)]
fn native(data: &[u8], limits: &Limits) -> Result<(usize, f64, i16)> {
    ensure!(
        !data.is_empty() && data.len().is_multiple_of(16),
        "invalid data size"
    );
    ensure!(
        data.len() / 16 <= limits.max_steps / 12,
        "step budget exceeded"
    );
    let (mut count, mut sum, mut max) = (0_usize, 0_i64, i16::MIN);
    for row in data.chunks_exact(16) {
        let t = i16::from_le_bytes([row[12], row[13]]);
        ensure!((-100..=150).contains(&t), "invalid temperature");
        if t >= 20 {
            count += 1;
            sum += i64::from(t);
            max = max.max(t);
        }
    }
    ensure!(count > 0, "the benchmark requires matching records");
    Ok((count, sum as f64 / count as f64, max))
}

fn main() -> Result<()> {
    let plan = compile_with_schema(SQL, SCHEMA)?;
    let data = SAMPLE.repeat(ROWS / 5);
    let limits = Limits {
        max_steps: ROWS * 12,
        ..Limits::default()
    };
    let policy = HostPolicy::only(&["decode", "compare", "boolean", "aggregate"])?;
    let expected = native(&data, &limits)?;
    ensure!(expected == (600_000, 25.0, 31));
    let result = json!([expected]);
    let engines = [
        Backend::Interpreter,
        #[cfg(feature = "jit")]
        Backend::Jit,
        Backend::DuckDbNative,
    ];
    println!(
        "{ROWS} rows, {} bytes, {} plan bytes, expected {result}",
        data.len(),
        plan.len()
    );
    // First pass for each backend includes load, prepare, authorization and
    // execution. LLVM compiles lazily. DuckDB opens a private DB every time.
    let mut prepared = Vec::new();
    let mut programs = Vec::new();
    for backend in engines {
        let start = Instant::now();
        let program = Program::load(&plan)?;
        let q = program.prepare(backend)?;
        let out = q.run_authorized(Some(&data), &limits, &policy)?;
        let elapsed = start.elapsed();
        ensure!(out.backend == backend && json!(out.rows) == result);
        println!(
            "{backend:?} first run {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
        programs.push(program);
    }
    for (p, backend) in programs.iter().zip(engines) {
        prepared.push(p.prepare(backend)?);
    }

    let mut samples = vec![Vec::new(); engines.len() + 1];
    let names = [
        "Interpreter",
        #[cfg(feature = "jit")]
        "LLVM JIT",
        "DuckDB native",
        "Hand-written Rust",
    ];
    for turn in 0..ROUNDS {
        for offset in 0..names.len() {
            let i = (turn + offset) % names.len();
            let start = Instant::now();
            if let Some(q) = prepared.get(i) {
                let out = q.run_authorized(Some(black_box(&data)), &limits, &policy)?;
                samples[i].push(start.elapsed());
                ensure!(out.backend == engines[i] && json!(out.rows) == result);
                if out.backend == Backend::Jit {
                    ensure!(out.cache_hit == Some(true), "expected a warm JIT");
                }
            } else {
                let out = native(black_box(&data), &limits)?;
                samples[i].push(start.elapsed());
                ensure!(out == expected);
            }
        }
    }
    for (name, mut runs) in names.iter().zip(samples) {
        runs.sort();
        println!(
            "{name} median of {ROUNDS}: {:.3} ms (min {:.3}, max {:.3})",
            runs[ROUNDS / 2].as_secs_f64() * 1000.0,
            runs[0].as_secs_f64() * 1000.0,
            runs[ROUNDS - 1].as_secs_f64() * 1000.0
        );
    }
    Ok(())
}
