use loom_decoder_bench::{data, native, wasm};

use anyhow::{ensure, Context, Result};
use data::Case;
use loom_ffi::{
    interp::physical::{Encoding, Program, VerifiedKernel},
    jit::physical::{Compiled, MachineCode},
};
use serde_json::{json, Value};
use std::{env, fs, hint::black_box, path::Path, time::Instant};
use wasmtime::{Engine, Module};

const NAMES: [&str; 4] = ["native", "anyblox_wasm", "loom_interp", "loom_jit"];

fn check(case: &Case, bytes: &[u8], name: &str) -> Result<()> {
    for (column, buffers) in case.columns.iter().enumerate() {
        for (index, buf) in buffers.iter().enumerate() {
            let range = buf.start..buf.start + buf.bytes.len();
            ensure!(
                bytes.get(range) == Some(buf.bytes.as_slice()),
                "{name} mismatch in column {column} buffer {index}"
            );
        }
    }
    Ok(())
}

fn setup<'a>(
    case: &'a Case,
    engine: &Engine,
    raw: &[u8],
) -> Result<(Program<'a>, Compiled<'a>, wasm::Guest, Value)> {
    let start = Instant::now();
    let template = VerifiedKernel::verify(case.encoding).map_err(anyhow::Error::msg)?;
    let verify_ns = start.elapsed().as_nanos();
    let start = Instant::now();
    let plan = template
        .bind(&case.input, case.rows)
        .map_err(anyhow::Error::msg)?;
    let bind_ns = start.elapsed().as_nanos();
    let start = Instant::now();
    let kernel = Compiled::compile(&plan).map_err(anyhow::Error::msg)?;
    let jit_ns = start.elapsed().as_nanos();

    let start = Instant::now();
    Module::validate(engine, raw)?;
    let validate_ns = start.elapsed().as_nanos();
    let start = Instant::now();
    let module = Module::from_binary(engine, raw)?;
    let compile_ns = start.elapsed().as_nanos();
    let start = Instant::now();
    let guest = wasm::Guest::new(engine, &module, case)?;
    let instantiate_ns = start.elapsed().as_nanos();
    let times = json!({
        "loom_verify_program":verify_ns, "loom_bind_input":bind_ns,
        "loom_verify_and_plan":verify_ns+bind_ns, "loom_compile_and_lookup":jit_ns,
        "wasm_validate_standalone": validate_ns, "wasm_compile_including_validation":compile_ns,
        "wasm_instantiate_and_stage":instantiate_ns
    });
    Ok((plan, kernel, guest, times))
}

fn run(case: &Case, engine: &Engine, dir: &Path, samples: usize) -> Result<Value> {
    let path = dir.join(format!("{}.wasm", case.module));
    let raw = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let (plan, kernel, mut guest, initial_setup) = setup(case, engine, &raw)?;

    let mut buffers = [
        vec![0x55; plan.output_len()],
        vec![],
        vec![0xaa; plan.output_len()],
        vec![0xbb; plan.output_len()],
    ];
    let mut first = [0u128; 4];
    let mut iterations = [1_usize; 4];
    let mut timings: [Vec<f64>; 4] = Default::default();
    let mut decode = |k: usize, count: usize, verify: bool| -> Result<u128> {
        let out = &mut buffers[k];
        let start = Instant::now();
        for _ in 0..count {
            match k {
                0 => native::decode(case.encoding, black_box(&case.input), case.rows, out),
                1 => guest.decode()?,
                2 => plan.interpret(out).map_err(anyhow::Error::msg)?,
                3 => kernel.decode(out).map_err(anyhow::Error::msg)?,
                _ => unreachable!(),
            }
            black_box(out.as_slice());
        }
        let elapsed = start.elapsed().as_nanos();
        if verify {
            if k == 1 {
                guest.check(case)?;
            } else {
                check(case, out, NAMES[k])?;
            }
        }
        Ok(elapsed)
    };
    for (k, time) in first.iter_mut().enumerate() {
        *time = decode(k, 1, true)?;
    }
    // Choose a fixed repetition count per path to avoid timing sub-ms samples.
    for (k, count) in iterations.iter_mut().enumerate() {
        loop {
            let elapsed = decode(k, *count, false)?;
            if elapsed >= 10_000_000 || *count >= 1 << 20 {
                break;
            }
            *count *= 2;
        }
    }
    for round in 0..samples {
        for offset in 0..4 {
            let k = (round + offset) % 4;
            let elapsed = decode(k, iterations[k], true)?;
            timings[k].push(elapsed as f64 / iterations[k] as f64);
        }
    }
    let median = |seq: &[f64]| {
        let mut sorted = seq.to_vec();
        sorted.sort_by(f64::total_cmp);
        sorted[sorted.len() / 2]
    };
    let native_ns = median(&timings[0]);
    let mut results = Vec::new();
    for k in 0..4 {
        let ns = median(&timings[k]);
        let mrows = case.rows as f64 * 1e3 / ns;
        eprintln!(
            "{:<11} {:<14} {:9.2} Mrows/s  {:6.3}x native",
            case.name,
            NAMES[k],
            mrows,
            native_ns / ns
        );
        results.push(json!({
            "backend": NAMES[k], "verified": true, "first_decode_ns": first[k],
            "iterations_per_sample": iterations[k], "sample_ns_per_batch": timings[k],
            "median_ns_per_batch": ns, "million_rows_s":mrows,
            "decoded_MiB_s": case.decoded_bytes() as f64 * 1e9 / ns / 1048576.0,
            "throughput_vs_native": native_ns / ns
        }));
    }
    let mut scalar_control = Value::Null;
    if case.encoding == Encoding::PackedStatus {
        let scalar = MachineCode::scalar(plan.kernel()).map_err(anyhow::Error::msg)?;
        let mut out = vec![0; plan.output_len()];
        scalar.decode(&plan, &mut out).map_err(anyhow::Error::msg)?;
        check(case, &out, "scalar control")?;
        let mut times = Vec::new();
        for _ in 0..samples {
            let start = Instant::now();
            for _ in 0..iterations[3] {
                scalar.decode(&plan, &mut out).map_err(anyhow::Error::msg)?;
                black_box(out.as_slice());
            }
            times.push(start.elapsed().as_nanos() as f64 / iterations[3] as f64);
        }
        check(case, &out, "scalar control")?;
        scalar_control = json!({"simd_speedup":median(&times)/median(&timings[3]),
            "scalar_sample_ns_per_batch":times});
    }
    // Keep first-use initialization separate from subsequent uncached compiles.
    let mut repeated_setup = Vec::new();
    for _ in 0..5 {
        repeated_setup.push(setup(case, engine, &raw)?.3);
    }
    Ok(json!({
        "encoding":case.name, "rows": case.rows, "columns":case.columns.len(),
        "input_bytes":case.input.len(), "decoded_bytes":case.decoded_bytes(),
        "input_blake3": blake3::hash(&case.input).to_hex().as_str(),
        "wasm_file":case.module, "wasm_blake3": blake3::hash(&raw).to_hex().as_str(),
        "first_setup_ns":initial_setup, "repeated_setup_ns":repeated_setup,
        "results":results, "packed_control":scalar_control
    }))
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    ensure!(
        args.len() == 4,
        "usage: loom-decoder-bench WASM_DIR ROWS ODD_SAMPLE_COUNT"
    );
    let rows: usize = args[2].parse()?;
    let samples: usize = args[3].parse()?;
    ensure!(
        rows > 0 && rows <= 1_000_000 && rows.is_multiple_of(8),
        "rows must be a multiple of 8 in 8..=1000000"
    );
    ensure!(
        samples > 0 && samples <= 101 && samples % 2 == 1,
        "choose an odd sample count from 1 to 101"
    );
    let engine = Engine::default();
    let mut cases = Vec::new();
    for build in [data::runs, data::packed, data::strings] {
        let case = build(rows);
        cases.push(run(&case, &engine, Path::new(&args[1]), samples).context(case.name)?);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "arch":env::consts::ARCH, "os":env::consts::OS, "samples":samples,
            "wasmtime":"26.0.1", "anyblox_commit":"02447f8b5dff3cee53ecc82f2992355b0600fa05",
            "cases":cases
        }))?
    );
    Ok(())
}
