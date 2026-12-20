use std::error::Error;
use std::io::{self, Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

use crate::{Config, Dataset};

// Re-enter the node in a fresh process so resource limits apply before the
// runtime loads, without unsafe post-fork callbacks or changing the supervisor.
pub fn launch(cpu: u64, size: u64, runtime: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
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

pub fn execute(config: &Config, dataset: &Dataset, plan: &[u8]) -> io::Result<Vec<u8>> {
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
        .arg(config.max_response_bytes.to_string())
        .arg(&config.runtime)
        .arg("run")
        .arg(input.path())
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
    output
        .take(config.max_response_bytes + 1)
        .read_to_end(&mut result)?;
    if result.is_empty() || result.len() as u64 > config.max_response_bytes {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(result)
}
