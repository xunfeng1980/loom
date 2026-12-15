mod db;
mod files;
mod scan;

use anyhow::{ensure, Result};
use db::Database;
use loom_decoder_bench::{native, wasm};
use scan::{Backend, Scan};
use serde_json::{json, Value};
use std::{cell::RefCell, env, fs, rc::Rc, time::Instant};

fn query(source: &str) -> String {
    format!(
        "SELECT origin, carrier, count(*) AS n, sum(day_no) AS day_total,
        count(*) FILTER (WHERE late) AS delayed, count(DISTINCT dest) AS destinations
        FROM {source} GROUP BY origin,carrier ORDER BY origin,carrier"
    )
}

const REF: &str = "read_parquet('ref.parquet')";
const ROUNDS: usize = 9;
const BUFFERED: usize = 4;
const DIRECT: usize = 5;
const CACHED: usize = 6;
const MODES: [&str; 7] = [
    "parquet",
    "native",
    "anyblox_wasm",
    "loom_interp",
    "loom_jit",
    "loom_duckdb",
    "loom_duckdb_cached",
];

fn median(samples: &[Value], key: &str) -> u64 {
    let mut values: Vec<_> = samples.iter().map(|v| v[key].as_u64().unwrap()).collect();
    values.sort_unstable();
    values[values.len() / 2]
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    ensure!(
        args.len() == 4,
        "expected WASM_DIR FLIGHTS_CSV NEW_WORK_DIR"
    );
    let direct_first = env::var("LOOM_DIRECT_FIRST").as_deref() == Ok("1");
    let wasm_dir = fs::canonicalize(&args[1])?;
    let csv = fs::canonicalize(&args[2])?;
    fs::create_dir(&args[3])?;
    env::set_current_dir(&args[3])?;
    let db = Database::open()?;
    let csv = csv.to_string_lossy().replace('\'', "''");
    db.query(
        &format!(
            "CREATE TEMP TABLE ref AS SELECT
        dayofyear(make_date(year,month,day))::INTEGER AS day_no,
        coalesce(dep_delay>0,false) AS late,carrier,origin,dest
        FROM read_csv_auto('{csv}') ORDER BY rownames"
        ),
        None,
    )?;
    db.query(
        "COPY ref TO 'projected.tsv' (FORMAT CSV, DELIMITER '\t', HEADER false)",
        None,
    )?;
    db.query(
        "COPY ref TO 'ref.parquet' (FORMAT PARQUET, COMPRESSION SNAPPY)",
        None,
    )?;
    let expected = db.query(&query("ref"), None)?;
    let files = Rc::new(files::prepare()?);
    let mut scans = vec![None];
    for backend in [
        Backend::Native,
        Backend::Wasm,
        Backend::Interp,
        Backend::Jit,
        Backend::DuckDb,
        Backend::DuckDbCached,
    ] {
        scans.push(Some(Rc::new(RefCell::new(Scan::new(
            backend,
            files.clone(),
            wasm_dir.clone(),
        )))));
    }

    let mut samples: [Vec<Value>; MODES.len()] = Default::default();
    // Time the first execution before any correctness scans can warm LLVM.
    // Rotate warm runs to reduce sensitivity to order and clock variation.
    for round in 0..=ROUNDS {
        for k in 0..MODES.len() {
            // In a separate fresh process, invert only the cold JIT order
            // so either code generator can pay first-use LLVM initialization.
            let i = match (round, direct_first, k) {
                (0, true, BUFFERED) => DIRECT,
                (0, true, DIRECT) => BUFFERED,
                _ => (k + round) % MODES.len(),
            };
            let handle = scans[i].as_ref();
            if let Some(h) = handle {
                h.borrow_mut().reset();
            }
            let sql = query(if i == 0 { REF } else { "flight_scan()" });
            let start = Instant::now();
            let got = db.query(&sql, handle)?;
            let elapsed = start.elapsed().as_nanos();
            ensure!(got == expected, "{} aggregate mismatch", MODES[i]);
            let timing = if let Some(h) = handle {
                h.borrow().times.result(elapsed)
            } else {
                json!({"total_ns":elapsed})
            };
            if matches!(i, BUFFERED | DIRECT | CACHED) {
                let compiled = if round == 0 { 3 } else { 0 };
                let cached = i == CACHED && round > 0;
                let calls = if cached {
                    0
                } else {
                    files.len() * files::CODECS.len()
                };
                let hits = if cached { files.len() } else { 0 };
                let misses = if i == CACHED && round == 0 {
                    files.len()
                } else {
                    0
                };
                ensure!(
                    timing["input_checks"] == calls
                        && timing["program_verifications"] == compiled
                        && timing["compilations"] == compiled
                        && timing["cache_hits"] == calls - compiled
                        && timing["batch_cache_hits"] == hits
                        && timing["batch_cache_misses"] == misses,
                    "unexpected cache statistics: {timing}"
                );
                if cached {
                    ensure!(
                        timing["file_read_hash_ns"] == 0 && timing["input_check_ns"] == 0,
                        "verified batch was reloaded: {timing}"
                    );
                }
            }
            if matches!(i, DIRECT | CACHED) {
                let direct = handle.unwrap().borrow();
                ensure!(
                    direct.buffers.iter().all(|b| b.capacity() == 0),
                    "unexpected decoded intermediate"
                );
                ensure!(
                    timing["direct_chunks"].as_u64().unwrap() > 0 && timing["heap_strings"] == 0,
                    "expected only inline flight codes"
                );
            }
            samples[i].push(timing);
        }
    }

    let mut results = Vec::new();
    for (i, handle) in scans.iter().enumerate() {
        if let Some(h) = handle {
            h.borrow_mut().reset();
        }
        let source = if i == 0 { REF } else { "flight_scan()" };
        // Include row position and duplicates. Materialize the table function
        // once because its state is a forward-only stream.
        let exact = db.query(
            &format!(
                "WITH actual AS MATERIALIZED (SELECT row_number() OVER () AS id,* FROM {source}),
            truth AS (SELECT row_number() OVER () AS id,* FROM ref)
            SELECT count(*) FROM ((FROM actual EXCEPT ALL FROM truth)
            UNION ALL (FROM truth EXCEPT ALL FROM actual))"
            ),
            handle.as_ref(),
        )?;
        ensure!(exact[0][0] == "0", "{} row mismatch", MODES[i]);
        let first = samples[i].remove(0);
        let warm = &samples[i];
        let mut medians = json!({});
        for key in warm[0].as_object().unwrap().keys() {
            medians[key] = json!(median(warm, key));
        }
        eprintln!(
            "{:14} first {:7.2} ms   warm {:7.2} ms   exact match",
            MODES[i],
            first["total_ns"].as_u64().unwrap() as f64 / 1e6,
            median(warm, "total_ns") as f64 / 1e6
        );
        results.push(
            json!({"backend":MODES[i],"first":first,"median":medians,"warm":warm,
            "verified_rows":336776,"verified_groups":expected.len()}),
        );
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "dataset":"nycflights13/flights","rows":336776,"duckdb":"1.5.3","threads":1,
            "first_jit":if direct_first{"loom_duckdb"}else{"loom_jit"}, "sql":query("flight_scan()"),"warm_samples":ROUNDS,
            "batches":files.iter().map(|b|json!({"file":b.file,"rows":b.rows})).collect::<Vec<_>>(),
            "parquet_bytes":fs::metadata("ref.parquet")?.len(),
            "encoded_bytes":fs::metadata("flights-0.bin")?.len()+fs::metadata("flights-1.bin")?.len(),
            "results":results
        }))?
    );
    Ok(())
}
