use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

use crate::{Config, Dataset, Plan, MAX_PLAN_BYTES};

enum Action {
    Inspect,
    Run,
}

// Re-enter the host executable in a fresh process so resource limits apply before the
// runtime loads, without unsafe post-fork callbacks or changing the supervisor.
pub fn launch(params: &[String]) -> Result<(), Box<dyn Error>> {
    let [cpu, size, runtime, args @ ..] = params else {
        return Err("missing worker arguments".into());
    };
    let (cpu, size) = (cpu.parse::<u64>()?, size.parse::<u64>()?);
    for (resource, cap) in [
        (Resource::Core, 0),
        (Resource::Cpu, cpu),
        (Resource::Fsize, size),
        (Resource::Nofile, 64),
        #[cfg(target_os = "linux")]
        (Resource::As, 2 << 30),
    ] {
        let limit = Some(getrlimit(resource).current.unwrap_or(cap).min(cap));
        setrlimit(
            resource,
            Rlimit {
                current: limit,
                maximum: limit,
            },
        )?;
    }
    Err(Command::new(runtime).args(args).exec().into())
}

pub(crate) fn execute(config: &Config, dataset: &Dataset, plan: &[u8]) -> io::Result<Vec<u8>> {
    if plan.is_empty() || plan.len() > MAX_PLAN_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if !config.legacy {
        let hash = blake3::hash(plan).to_hex();
        if !dataset.plans.iter().any(|p| p.hash == hash.as_str()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    invoke(config, dataset, plan, Action::Run)
}

/// Pin and inspect the exact bytes the stdio host will retain. No input is opened.
pub(crate) fn inspect(config: &Config, dataset: &Dataset, plan: &Plan) -> io::Result<Vec<u8>> {
    let file = File::open(plan.path.as_ref().ok_or(io::ErrorKind::InvalidInput)?)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_PLAN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty()
        || bytes.len() > MAX_PLAN_BYTES
        || blake3::hash(&bytes).to_hex().as_str() != plan.hash
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let inspected: serde_json::Value =
        serde_json::from_slice(&invoke(config, dataset, &bytes, Action::Inspect)?)?;
    let stream = match inspected["anonymous_input_access"].as_str() {
        Some("sequential") => true,
        Some("buffered") => false,
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    if inspected["hash"] != plan.hash
        || inspected["profile"] != crate::PROFILE
        || (dataset.stream.is_some() && !stream)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

fn invoke(config: &Config, dataset: &Dataset, plan: &[u8], action: Action) -> io::Result<Vec<u8>> {
    // Inspection emits internal metadata, independent of the row release budget.
    let (verb, max_output) = match action {
        Action::Inspect => ("inspect", 1 << 20),
        Action::Run => ("run", config.max_response_bytes),
    };
    let deadline = Instant::now() + Duration::from_millis(config.timeout_ms);
    let mut input = tempfile::NamedTempFile::new()?;
    input.write_all(plan)?;
    let mut output = tempfile::tempfile()?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(output.try_clone()?)
        .arg("--worker")
        .arg(config.timeout_ms.div_ceil(1000).to_string())
        .arg(max_output.to_string())
        .arg(&config.runtime)
        .arg(verb)
        .arg(input.path());
    if let Some(capabilities) = &dataset.allow_capabilities {
        command.arg("--allow-capabilities").arg(capabilities);
    }
    if let Some(functions) = &dataset.allow_functions {
        command.arg("--allow-functions").arg(functions);
    }
    if let Action::Run = action {
        command
            .arg("--input")
            .arg(&dataset.path)
            .arg("--max-input-bytes")
            .arg(dataset.max_input_bytes.to_string())
            .arg("--max-steps")
            .arg(config.max_steps.to_string())
            .arg("--max-cells")
            .arg(config.max_cells.to_string())
            .arg("--max-bytes")
            .arg(config.max_bytes.to_string());
        if let Some(stream) = &dataset.stream {
            command
                .arg("--stream")
                .arg("--chunk-bytes")
                .arg(stream.chunk_bytes.to_string())
                .arg("--max-record-bytes")
                .arg(stream.max_record_bytes.to_string());
        }
        if let Some(limit) = config.max_scratch_bytes {
            command.arg("--max-scratch-bytes").arg(limit.to_string());
        }
    }
    let mut child = command.spawn()?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = child.kill();
            child.wait()?;
            return Err(io::ErrorKind::TimedOut.into());
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(io::ErrorKind::InvalidData.into()),
            Ok(None) => std::thread::sleep(remaining.min(Duration::from_millis(2))),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    }
    // Publish nothing on failure, including a partial write at RLIMIT_FSIZE.
    output.rewind()?;
    let mut result = Vec::new();
    output.take(max_output + 1).read_to_end(&mut result)?;
    if result.is_empty() || result.len() as u64 > max_output {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(result)
}
