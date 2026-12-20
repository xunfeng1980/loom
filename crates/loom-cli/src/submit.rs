use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use reqwest::{blocking::Client, header::CONTENT_TYPE, redirect::Policy, StatusCode};
use substrait_l2core::MAX_PLAN_BYTES;

pub const USAGE: &str =
    "loom submit PROGRAM.substrait --endpoint http://127.0.0.1:PORT --dataset ID";
const MAX_RESPONSE: u64 = 16 << 20;

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let path = args.next().ok_or(USAGE)?;
    if matches!(path.as_str(), "--help" | "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut endpoint = None;
    let mut dataset = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "--endpoint" if endpoint.is_none() => endpoint = Some(value),
            "--dataset" if dataset.is_none() => dataset = Some(value),
            _ => return Err(USAGE.into()),
        }
    }
    let addr = endpoint
        .as_deref()
        .and_then(|s| s.strip_prefix("http://"))
        .and_then(|s| s.parse::<SocketAddrV4>().ok())
        .filter(|a| *a.ip() == Ipv4Addr::LOCALHOST && a.port() != 0)
        .ok_or(USAGE)?;
    let id = dataset
        .filter(|id| {
            (1..=64).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .ok_or(USAGE)?;
    let token = std::env::var("LOOM_NODE_TOKEN")
        .ok()
        .filter(|s| (32..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or("expected LOOM_NODE_TOKEN (32 to 128 visible ASCII characters)")?;

    let file = File::open(&path).map_err(|e| format!("open {path}: {e}"))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected a regular plan file".into());
    }
    let mut plan = Vec::new();
    file.take(MAX_PLAN_BYTES as u64 + 1)
        .read_to_end(&mut plan)
        .map_err(|e| e.to_string())?;
    if plan.is_empty() || plan.len() > MAX_PLAN_BYTES {
        return Err(format!("expected 1 to {MAX_PLAN_BYTES} plan bytes"));
    }

    // No DNS, proxy, redirect or server-provided URL may receive the credential.
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(320))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(format!("http://{addr}/v1/datasets/{id}/execute"))
        .bearer_auth(token)
        .header(CONTENT_TYPE, "application/x-protobuf")
        .body(plan)
        .send()
        .map_err(|e| e.to_string())?;
    if response.status() != StatusCode::OK {
        return Err(format!("compute node returned {}", response.status()));
    }
    let mut result = Vec::new();
    response
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut result)
        .map_err(|e| e.to_string())?;
    if result.len() as u64 > MAX_RESPONSE {
        return Err("compute response too large".into());
    }
    let json: serde_json::Value =
        serde_json::from_slice(&result).map_err(|_| "invalid compute response")?;
    if !json["columns"].is_array() || !json["rows"].is_array() {
        return Err("invalid compute response".into());
    }
    io::stdout()
        .lock()
        .write_all(&result)
        .map_err(|e| e.to_string())
}
