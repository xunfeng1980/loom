//! Transport is selected explicitly by the host. No input path, command or
//! output name is taken from a package.
use super::{aggregate_policy, open_regular, read_plan, write_rows, Settings};
use loom_runtime::{
    dataset::{self, Dataset},
    HostPolicy, RunLimits, StreamOptions,
};
use std::{collections::HashSet, fs::File, path::Path};
use tempfile::NamedTempFile;

mod export;
pub use export::export;

pub const PACK_USAGE: &str =
    "loom pack PROGRAM.substrait|SAMPLE.loom.tar --input FILE -o FILE.loom.tar [--stream] [--expect-plan HASH] [limits and grants]";
pub const EXPORT_USAGE: &str =
    "loom export PROGRAM.substrait|FILE.loom.tar [--input FILE ... | --data-from FILE.loom.tar ...] -o NEW_DIRECTORY [--expect-plan HASH] [limits and grants]";

pub(super) fn is_dataset(path: &str) -> bool {
    path.ends_with(".loom.tar")
}

pub(super) fn open(path: &str) -> Result<Dataset<File>, String> {
    Dataset::open(open_regular(path)?).map_err(|e| e.to_string())
}

struct Options<'a> {
    policy: HostPolicy,
    expected: Option<blake3::Hash>,
    limits: RunLimits,
    stream: Option<StreamOptions>,
    inputs: Vec<&'a str>,
    data_from: bool,
    output: Option<&'a Path>,
}

enum Action {
    Read,
    Verify,
    Pack,
    Export,
}

fn options(args: &[String], action: Action) -> Result<Options<'_>, String> {
    let usage = match action {
        Action::Pack => PACK_USAGE,
        Action::Export => EXPORT_USAGE,
        Action::Read => super::READ_USAGE,
        Action::Verify => super::VERIFY_USAGE,
    };
    let mut settings = Settings::default();
    let mut inputs = vec![];
    let mut output = None;
    let mut streaming = false;
    let mut seen = HashSet::new();
    let mut args = args.iter().map(String::as_str).peekable();
    while let Some(flag) = args.next() {
        if !seen.insert(flag) {
            return Err(format!("duplicate option {flag}"));
        }
        match flag {
            "--stream" => streaming = true,
            "-o" => output = Some(Path::new(args.next().ok_or(usage)?)),
            "--input" | "--data-from" => {
                if !inputs.is_empty() {
                    return Err("choose --input or --data-from, not both".into());
                }
                if flag == "--data-from" && !matches!(action, Action::Export) {
                    return Err(usage.into());
                }
                while let Some(path) = args.next_if(|s| !s.starts_with('-')) {
                    inputs.push(path);
                }
                if inputs.is_empty() {
                    return Err(usage.into());
                }
            }
            _ => settings.set(flag, args.next().ok_or(usage)?, usage)?,
        }
    }
    let data_from = seen.contains("--data-from");
    if data_from && inputs.iter().any(|path| !is_dataset(path)) {
        return Err("--data-from requires .loom.tar packages".into());
    }
    let mut policy = settings.policy(streaming, usage)?;
    if matches!(action, Action::Pack) && settings.aggregate_policy.is_some() {
        return Err(
            "bind_input/policy_denied: cannot publish a whole input under an aggregate policy"
                .into(),
        );
    }
    if let Some(path) = settings.aggregate_policy {
        policy = aggregate_policy::load(path, policy)?;
    }
    Ok(Options {
        policy,
        expected: settings.expected,
        limits: settings.limits,
        stream: streaming.then(|| settings.stream_options()).transpose()?,
        inputs,
        data_from,
        output,
    })
}

pub(super) fn read(path: &str, args: &[String], verify: bool) -> Result<(), String> {
    let opts = options(args, if verify { Action::Verify } else { Action::Read })?;
    if !opts.inputs.is_empty() || opts.output.is_some() {
        return Err("a dataset supplies its own input. Use export to reuse its plan".into());
    }
    let dataset = open(path)?;
    super::check_plan(dataset.plan_bytes(), opts.expected)?;
    if verify {
        dataset
            .preflight(&opts.policy, &opts.limits, opts.stream)
            .map_err(|e| e.to_string())?;
        println!("Verified dataset metadata, plan and JIT binding only. Use read or export to check the input and its digest.");
        return Ok(());
    }
    let names = dataset.schema().names.clone();
    let rows = dataset
        .run(&opts.policy, &opts.limits, opts.stream)
        .map_err(|e| e.to_string())?;
    write_rows(&names, rows)
}

fn publish(file: NamedTempFile, path: &Path) -> Result<(), String> {
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist_noclobber(path)
        .map(|_| ())
        .map_err(|e| format!("publish {}: {}", path.display(), e.error))
}

fn reuse(path: &str, opts: &Options<'_>) -> Result<loom_runtime::Program, String> {
    let dataset = open(path)?;
    super::check_plan(dataset.plan_bytes(), opts.expected)?;
    dataset
        .into_reusable_plan(&opts.policy, &opts.limits, opts.stream)
        .map_err(|e| e.to_string())
}

pub fn pack(args: Vec<String>) -> Result<(), String> {
    let plan_path = args.first().ok_or(PACK_USAGE)?;
    if matches!(plan_path.as_str(), "--help" | "-h") {
        println!("{PACK_USAGE}");
        return Ok(());
    }
    let opts = options(&args[1..], Action::Pack)?;
    let [input] = opts.inputs.as_slice() else {
        return Err(PACK_USAGE.into());
    };
    let output = opts.output.ok_or(PACK_USAGE)?;
    if !is_dataset(output.to_str().ok_or(PACK_USAGE)?) {
        return Err("output must end in .loom.tar".into());
    }
    let plan = if is_dataset(plan_path) {
        reuse(plan_path, &opts)?.encoded().to_owned()
    } else {
        let bytes = read_plan(plan_path)?;
        super::check_plan(&bytes, opts.expected)?;
        bytes
    };
    dataset::preflight_pack(&plan, &opts.policy, &opts.limits, opts.stream)
        .map_err(|e| e.to_string())?;
    let file = open_regular(input)?;
    let mut stage =
        NamedTempFile::new_in(output.parent().ok_or(PACK_USAGE)?).map_err(|e| e.to_string())?;
    let rows = dataset::pack(
        &plan,
        file,
        stage.as_file_mut(),
        &opts.policy,
        &opts.limits,
        opts.stream,
    )
    .map_err(|e| e.to_string())?;
    publish(stage, output)?;
    println!(
        "Packed original input and decoder into {} ({rows} output rows).",
        output.display()
    );
    Ok(())
}
