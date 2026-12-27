//! Batch handoff. A corrupt file is never counted as a successful zero-row
//! result. Each input receives a fresh host grant and a full execution budget.
use super::{is_dataset, open, options, publish, read_plan, Options, EXPORT_USAGE};
use crate::{check_plan, read_input};
use loom_runtime::{Backend, Cell, HostCatalog, Program};
use serde::Serialize;
use std::{fs, io::Seek, path::Path};

use tempfile::NamedTempFile;

const CSV_NULL: &str = r"\N";

#[derive(Serialize)]
struct Receipt<'a> {
    input: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_plan_blake3: Option<String>,
    input_bytes: Option<u64>,
    input_blake3: Option<String>,
    status: &'static str,
    output_rows: Option<usize>,
    csv: Option<String>,
    csv_blake3: Option<String>,
    error: Option<String>,
}

impl<'a> Receipt<'a> {
    fn new(path: &'a str) -> Self {
        Self {
            input: path,
            source_plan_blake3: None,
            input_bytes: None,
            input_blake3: None,
            status: "rejected",
            output_rows: None,
            csv: None,
            csv_blake3: None,
            error: None,
        }
    }

    fn finish(
        &mut self,
        dir: &Path,
        index: usize,
        names: &[String],
        result: Result<Vec<Vec<Cell>>, String>,
    ) {
        let rows = match result {
            Ok(rows) => rows,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };
        // Use the argument position, never a possibly untrusted file or column
        // name. Same-named inputs from different directories stay distinct.
        let name = format!("{index:04}.csv");
        match write_csv(dir, &name, names, &rows) {
            Ok(hash) => self.csv_blake3 = Some(hash.to_string()),
            Err(err) => {
                self.status = "write_failed";
                self.error = Some(err);
                return;
            }
        }
        self.status = if rows.is_empty() { "empty" } else { "ok" };
        self.csv = Some(name);
        self.output_rows = Some(rows.len());
    }
}

#[derive(Serialize)]
struct Report<'a> {
    plan_blake3: String,
    columns: Vec<String>,
    max_steps_per_file: usize,
    csv_null: &'static str,
    files: Vec<Receipt<'a>>,
    succeeded: usize,
    failed: usize,
}

fn check_text(text: &str) -> Result<(), String> {
    // CSV quoting alone does not stop spreadsheet formula interpretation.
    // Do not silently prefix or otherwise edit a measurement.
    if text.trim_start().starts_with(['=', '+', '-', '@']) || text.contains('\0') {
        return Err("unsafe spreadsheet text. Use JSON output to preserve this value".into());
    }
    Ok(())
}

fn write_csv(
    dir: &Path,
    name: &str,
    names: &[String],
    rows: &[Vec<Cell>],
) -> Result<blake3::Hash, String> {
    let mut stage = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    {
        for name in names {
            check_text(name)?;
        }
        let mut writer = csv::WriterBuilder::new()
            .has_headers(false)
            .from_writer(stage.as_file_mut());
        writer.write_record(names).map_err(|e| e.to_string())?;
        // Preserve the difference between NULL and an empty text value.
        let null = Cell::Text(CSV_NULL.into());
        let mut fields = Vec::with_capacity(names.len());
        for row in rows {
            fields.clear();
            for value in row {
                if let Cell::Text(text) = value {
                    check_text(text)?;
                    if text.as_ref() == CSV_NULL {
                        return Err("text collides with CSV null marker. Use JSON output".into());
                    }
                }
                fields.push(if matches!(value, Cell::Null) {
                    &null
                } else {
                    value
                });
            }
            writer.serialize(&fields).map_err(|e| e.to_string())?;
        }
        writer.flush().map_err(|e| e.to_string())?;
    }
    let file = stage.as_file_mut();
    file.rewind().map_err(|e| e.to_string())?;
    let hash = blake3::Hasher::new()
        .update_reader(file)
        .map_err(|e| e.to_string())?
        .finalize();
    publish(stage, &dir.join(name))?;
    Ok(hash)
}

fn preflight(program: &Program, opts: &Options<'_>) -> Result<(), String> {
    if !program.expects_anonymous_input() {
        return Err("export with external inputs requires an anonymous byte-input plan".into());
    }
    let catalog = HostCatalog::new()
        .with_policy(opts.policy.clone())
        .with_input(Vec::new());
    program
        .preflight(&catalog, Backend::Jit)
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn run_one(
    program: &Program,
    opts: &Options<'_>,
    receipt: &mut Receipt<'_>,
) -> Result<Vec<Vec<Cell>>, String> {
    preflight(program, opts)?;
    if opts.data_from {
        let dataset = open(receipt.input)?;
        let size = dataset.input_size();
        let digest = dataset.input_digest().to_string();
        receipt.source_plan_blake3 = Some(dataset.plan_digest().to_string());
        let rows = dataset
            .run_with(program, &opts.policy, &opts.limits)
            .map_err(|e| e.to_string())?;
        receipt.input_bytes = Some(size);
        receipt.input_blake3 = Some(digest);
        return Ok(rows);
    }
    let max = program
        .static_bounds()
        .max_input_bytes
        .unwrap_or(usize::MAX)
        .min(opts.limits.max_input_bytes)
        .min(loom_runtime::RunLimits::default().max_input_bytes);
    let input = read_input(receipt.input, max)?;
    receipt.input_bytes = Some(input.len() as u64);
    receipt.input_blake3 = Some(blake3::hash(&input).to_string());
    let catalog = HostCatalog::new()
        .with_policy(opts.policy.clone())
        .with_input(input);
    program
        .run(&catalog, &opts.limits)
        .map_err(|e| e.to_string())
}

pub fn export(args: Vec<String>) -> Result<(), String> {
    let path = args.first().ok_or(EXPORT_USAGE)?;
    if matches!(path.as_str(), "--help" | "-h") {
        println!("{EXPORT_USAGE}");
        return Ok(());
    }
    let opts = options(&args[1..], super::Action::Export)?;
    if opts.stream.is_some() {
        return Err("CSV export requires buffered execution".into());
    }
    if opts.data_from && is_dataset(path) {
        return Err("--data-from requires a standalone replacement plan".into());
    }
    let dir = opts.output.ok_or(EXPORT_USAGE)?;
    let create = || fs::create_dir(dir).map_err(|e| format!("create {}: {e}", dir.display()));
    let mut files = Vec::new();
    let (plan_blake3, columns) = if opts.inputs.is_empty() {
        if !is_dataset(path) {
            return Err(
                "a standalone plan needs --input FILE ... or --data-from FILE.loom.tar ...".into(),
            );
        }
        let dataset = open(path)?;
        check_plan(dataset.plan_bytes(), opts.expected)?;
        dataset
            .preflight(&opts.policy, &opts.limits, None)
            .map_err(|e| e.to_string())?;
        let hash = dataset.plan_digest().to_string();
        let names = dataset.schema().names.clone();
        let mut receipt = Receipt::new(path);
        let size = dataset.input_size();
        let digest = dataset.input_digest().to_string();
        create()?;
        let result = dataset
            .run(&opts.policy, &opts.limits, None)
            .map_err(|e| e.to_string());
        if result.is_ok() {
            receipt.input_bytes = Some(size);
            receipt.input_blake3 = Some(digest);
        }
        receipt.finish(dir, 1, &names, result);
        files.push(receipt);
        (hash, names)
    } else {
        let program = if is_dataset(path) {
            super::reuse(path, &opts)?
        } else {
            let plan = read_plan(path)?;
            check_plan(&plan, opts.expected)?;
            Program::load(&plan).map_err(|e| e.to_string())?
        };
        preflight(&program, &opts)?;
        let names = program.schema().names.clone();
        create()?;
        for (index, input) in opts.inputs.iter().enumerate() {
            let mut receipt = Receipt::new(input);
            let result = run_one(&program, &opts, &mut receipt);
            receipt.finish(dir, index + 1, &names, result);
            files.push(receipt);
        }
        (program.hash().to_string(), names)
    };
    let failed = files.iter().filter(|r| r.error.is_some()).count();
    let succeeded = files.len() - failed;
    let report = Report {
        plan_blake3,
        columns,
        max_steps_per_file: opts.limits.max_steps,
        csv_null: CSV_NULL,
        files,
        succeeded,
        failed,
    };
    let mut stage = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    serde_json::to_writer_pretty(stage.as_file_mut(), &report).map_err(|e| e.to_string())?;
    let receipt = dir.join("report.json");
    publish(stage, &receipt)?;
    let summary = format!(
        "{succeeded} exported, {failed} failed. See {}",
        receipt.display()
    );
    if failed != 0 {
        return Err(summary);
    }
    println!("{summary}");
    Ok(())
}
