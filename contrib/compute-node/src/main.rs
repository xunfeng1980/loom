#![forbid(unsafe_code)]

mod http;
use loom_compute_node::{worker, Config, Principal};
use std::{env, error::Error, net::TcpListener, path::Path};

struct Credential<'a> {
    header: Vec<u8>,
    principal: &'a Principal,
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (path, legacy) = match &args[..] {
        [flag, path] if flag == "--config" => (path, false),
        [flag, path, opt] if flag == "--config" && opt == "--legacy-all-datasets" => (path, true),
        [flag, rest @ ..] if flag == "--worker" => return worker::launch(rest),
        _ => {
            return Err(
                "usage: loom-compute-node --config FILE.json [--legacy-all-datasets]".into(),
            )
        }
    };
    let config = Config::load(Path::new(path), legacy)?;
    let mut credentials: Vec<Credential> = Vec::new();
    for principal in &config.principals {
        let token = env::var(&principal.token_env).map_err(|_| "missing bearer token")?;
        if !(32..=128).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("expected bearer token (32 to 128 visible ASCII characters)".into());
        }
        let header = format!("Bearer {token}").into_bytes();
        if credentials.iter().any(|c| c.header == header) {
            return Err("duplicate bearer token".into());
        }
        credentials.push(Credential { header, principal });
    }
    let server = TcpListener::bind(config.listen)?;
    println!("http://{}", server.local_addr()?);
    // No task queue or unbounded fan-out. Only one plan and one worker at a time.
    for socket in server.incoming() {
        http::serve(socket?, &credentials, &config);
    }
    Ok(())
}
