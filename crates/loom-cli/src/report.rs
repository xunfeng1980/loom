//! A narrow, host-checked file -> L2Core -> loopback report experiment.
mod plan;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use arrow::array::{Array, StringArray};
use loom_interp::l2core_interp::{interpret_l2core, InputSlices};
use reqwest::{blocking::Client, redirect, retry};
use serde::{Deserialize, Serialize};

pub const USAGE: &str = "loom <verify|execute> --plan TASK.json --policy POLICY.json";
const SIZE: usize = 8;
type Check<T> = Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Status {
    Ok,
    Alert,
}

#[derive(Serialize)]
struct Report {
    status: Status,
}

#[derive(Default, Serialize)]
struct Audit {
    verified: bool,
    executed: bool,
    file_bytes_read: usize,
    network_requests: u8,
    http_status: Option<u16>,
    ir_hash: Option<String>,
    result: Option<Report>,
    violations: Vec<&'static str>,
}

pub fn run(command: &str, mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let (mut plan, mut policy) = (None, None);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--plan" if plan.is_none() => plan = Some(args.next().ok_or(USAGE)?),
            "--policy" if policy.is_none() => policy = Some(args.next().ok_or(USAGE)?),
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(USAGE.into()),
        }
    }
    let plan = plan.ok_or(USAGE)?;
    let policy = policy.ok_or(USAGE)?;
    let mut audit = Audit::default();
    let result = plan::verify(Path::new(&plan), Path::new(&policy)).and_then(|verified| {
        audit.verified = true;
        audit.ir_hash = Some(verified.program.content_hash());
        if command == "execute" {
            execute(verified, &mut audit)?;
            audit.executed = true;
        }
        Ok(())
    });
    if let Err(code) = result {
        audit.violations.push(code);
    }
    println!(
        "{}",
        serde_json::to_string(&audit).map_err(|e| e.to_string())?
    );
    result.map_err(|code| format!("{command} failed: {code}"))
}

fn regular_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if path.symlink_metadata()?.is_symlink() {
        return Err(io::Error::other("unexpected symlink"));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected regular file"));
    }
    Ok(file)
}

fn execute(plan: plan::Verified, audit: &mut Audit) -> Check<()> {
    let mut source = regular_file(&plan.path).map_err(|_| "sensor_open")?;
    source
        .seek(SeekFrom::Start(plan.offset))
        .map_err(|_| "sensor_seek")?;
    let mut data = [0; SIZE];
    while audit.file_bytes_read < SIZE {
        match source.read(&mut data[audit.file_bytes_read..]) {
            Ok(0) => return Err("short_input"),
            Ok(n) => audit.file_bytes_read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("sensor_read"),
        }
    }

    let inputs = InputSlices::from([("sensor".into(), data.as_slice())]);
    let columns = interpret_l2core(&plan.program, &inputs).map_err(|_| "ir_execution")?;
    let [column] = columns.as_slice() else {
        return Err("output_shape");
    };
    let values = StringArray::from(column.data.clone());
    if values.len() != 1 || values.is_null(0) {
        return Err("output_shape");
    }
    let candidate = match values.value(0) {
        "OK" => Status::Ok,
        "ALERT" => Status::Alert,
        _ => return Err("output_status"),
    };

    // Evaluate the application rule independently over the very same snapshot.
    // Neither the IR's strings nor the plan's JSON become the network payload.
    let reference = if data
        .chunks_exact(4)
        .any(|v| i32::from_le_bytes([v[0], v[1], v[2], v[3]]) < 0)
    {
        Status::Alert
    } else {
        Status::Ok
    };
    if candidate != reference {
        return Err("status_mismatch");
    }
    if !plan.allowed.contains(&reference) {
        return Err("status_denied");
    }
    let report = Report { status: reference };
    let body = serde_json::to_vec(&report).map_err(|_| "report_body")?;
    let client = Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(redirect::Policy::none())
        .retry(retry::never())
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| "http_client")?;
    let request = client
        .post(plan.url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    audit.network_requests += 1;
    let response = request.send().map_err(|_| "http_transport")?;
    audit.http_status = Some(response.status().as_u16());
    if !response.status().is_success() {
        return Err("http_status");
    }
    audit.result = Some(report);
    Ok(())
}
