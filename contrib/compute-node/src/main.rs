#![forbid(unsafe_code)]

mod http;
mod worker;

use std::env;
use std::error::Error;
use std::fs::File;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddrV4,
    runtime: PathBuf,
    datasets: Vec<Dataset>,
    timeout_ms: u64,
    max_steps: u64,
    max_cells: u64,
    max_bytes: u64,
    max_response_bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dataset {
    id: String,
    path: PathBuf,
    max_input_bytes: u64,
    // Omission explicitly selects buffered execution. Streaming never retries buffered.
    stream: Option<Stream>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stream {
    chunk_bytes: u64,
    max_record_bytes: u64,
}

impl Config {
    fn validate(&self) -> Result<(), &'static str> {
        if *self.listen.ip() != Ipv4Addr::LOCALHOST
            || !self.runtime.is_absolute()
            || !self.runtime.is_file()
            || self.datasets.is_empty()
            || !(1..=300_000).contains(&self.timeout_ms)
            || !(1..=16 << 20).contains(&self.max_response_bytes)
            || !(1..=1 << 50).contains(&self.max_steps)
            || !(1..=1 << 24).contains(&self.max_cells)
            || !(1..=64 << 20).contains(&self.max_bytes)
        {
            return Err("invalid compute node policy");
        }
        let mut ids = std::collections::HashSet::new();
        for d in &self.datasets {
            if !(1..=64).contains(&d.id.len())
                || !d
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                || !ids.insert(&d.id)
                || !d.path.is_absolute()
                || d.path.to_str().is_none()
                || d.max_input_bytes == 0
                || match &d.stream {
                    Some(s) => {
                        d.max_input_bytes > 1 << 40
                            || !(1..=1 << 20).contains(&s.chunk_bytes)
                            || !(1..=64 << 20).contains(&s.max_record_bytes)
                    }
                    None => d.max_input_bytes > 64 << 20,
                }
            {
                return Err("invalid dataset grant");
            }
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let config_path = match &args[..] {
        [flag, path] if flag == "--config" => path,
        [flag, cpu, size, runtime, rest @ ..] if flag == "--worker" => {
            return worker::launch(cpu.parse()?, size.parse()?, runtime, rest);
        }
        _ => return Err("usage: loom-compute-node --config FILE.json".into()),
    };
    let config: Config = serde_json::from_reader(File::open(config_path)?)?;
    config.validate()?;
    let token = env::var("LOOM_NODE_TOKEN")?;
    if !(32..=128).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("expected LOOM_NODE_TOKEN (32 to 128 visible ASCII characters)".into());
    }
    let auth = format!("Bearer {token}");
    let server = TcpListener::bind(config.listen)?;
    println!("http://{}", server.local_addr()?);
    // No task queue or unbounded fan-out. Only one plan and one worker at a time.
    for socket in server.incoming() {
        http::serve(socket?, auth.as_bytes(), &config);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reject_public_listener_duplicate_grants_and_unsafe_limits() {
        let value = json!({
            "listen": "127.0.0.1:0", "runtime": env::current_exe().unwrap(),
            "datasets": [{"id":"sensor", "path":"/host/sample", "max_input_bytes":8}],
            "timeout_ms":500, "max_steps":1000, "max_cells":4,
            "max_bytes":100, "max_response_bytes":1000
        });
        let mut config: Config = serde_json::from_value(value.clone()).unwrap();
        config.validate().unwrap();
        config.listen = "0.0.0.0:8971".parse().unwrap();
        assert!(config.validate().is_err());
        config.listen = "127.0.0.1:8971".parse().unwrap();
        config
            .datasets
            .push(serde_json::from_value(value["datasets"][0].clone()).unwrap());
        assert!(config.validate().is_err());
        config.datasets.pop();
        config.datasets[0].max_input_bytes = 1 << 30;
        assert!(config.validate().is_err());
        config.datasets[0].stream = Some(Stream {
            chunk_bytes: 4096,
            max_record_bytes: 1024,
        });
        config.validate().unwrap();
        config.max_response_bytes = 0;
        assert!(config.validate().is_err());
    }
}
