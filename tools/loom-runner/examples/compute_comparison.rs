//! In-process host for scripts/compute-comparison/run.py. No SQL parser.
use loom_runtime::{Backend, HostCatalog, HostPolicy, Program, RunLimits};
use serde_json::json;
use std::{env, error::Error, fs, hint::black_box, io::Read, time::Instant};

const REFERENCE: &[u8] = include_bytes!("../../../assets/aggregate-policy/sensor.substrait");
const AUTH_REPEATS: u32 = 10_000;

fn main() -> Result<(), Box<dyn Error>> {
    let [mode, plan, input, repeats]: [String; 4] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "expected MODE PLAN INPUT REPEATS")?;
    let repeats: usize = repeats.parse()?;
    if !(1..=10000).contains(&repeats) {
        return Err("invalid repeat count".into());
    }

    let bytes = fs::read(plan)?;
    let start = Instant::now();
    let program = Program::load(&bytes)?;
    let policy = HostPolicy::only(&["decode", "compare", "aggregate"])?.with_functions(&[
        "count:",
        "gte:any_any",
        "sum:i32",
    ])?;
    let policy = match mode.as_str() {
        "baseline" => policy,
        "semantic" => policy.with_aggregate_policy(
            &Program::load(REFERENCE)?,
            &["reading"],
            &["count", "sum", "avg"],
        )?,
        _ => return Err("unknown policy mode".into()),
    };
    policy.authorize(&program)?;
    let validate_ns = start.elapsed().as_nanos();

    // Probe independently: the physical schema comes from the sender.
    let column_check = HostPolicy::portable()
        .with_columns(&["reading"])?
        .authorize(&program)
        .err()
        .map(|e| e.to_string());

    let limits = RunLimits {
        max_input_bytes: 8 << 20,
        max_output_cells: 2,
        ..RunLimits::default()
    };
    let mut data = Vec::new();
    fs::File::open(input)?
        .take(limits.max_input_bytes as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > limits.max_input_bytes {
        return Err("input exceeds 8 MiB".into());
    }
    let checker = policy.clone();
    let binding = Instant::now();
    let catalog = HostCatalog::new().with_input(data).with_policy(policy);
    let bound = program.bind(&catalog)?;
    bound.preflight(Backend::Jit)?;
    let bind_jit_ns = binding.elapsed().as_nanos();
    let run = || {
        let t = Instant::now();
        let output = bound.run_with_backend(Backend::Jit, &limits)?;
        let elapsed = t.elapsed().as_nanos();
        assert_eq!(output.backend, Backend::Jit);
        Ok::<_, loom_runtime::Error>((elapsed, output.rows))
    };
    let (first_ns, rows) = run()?;
    assert_eq!(rows.len(), 1);
    let mut warm_ns = Vec::with_capacity(repeats);
    for i in 0..repeats + 5 {
        let (ns, actual) = run()?;
        assert_eq!(actual, rows);
        if i >= 5 {
            warm_ns.push(ns);
        }
    }
    // Time repeated checks on an already loaded plan separately from execution.
    let start = Instant::now();
    for _ in 0..AUTH_REPEATS {
        black_box(&checker).authorize(black_box(&program))?;
    }
    let auth_ns = start.elapsed().as_nanos() as f64 / f64::from(AUTH_REPEATS);
    println!(
        "{}",
        json!({
            "row": rows[0], "first_ns": first_ns, "warm_ns": warm_ns,
            "validate_ns": validate_ns, "bind_jit_ns": bind_jit_ns, "auth_ns": auth_ns,
            "setup_ns": validate_ns + bind_jit_ns, "copy_ns": 0,
            "reading_only_grant_denial": column_check,
        })
    );
    Ok(())
}
