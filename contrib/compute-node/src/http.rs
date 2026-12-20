use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use subtle::ConstantTimeEq;

use crate::Credential;
use loom_compute_node::{worker, Config, MAX_PLAN_BYTES};

const BAD_REQUEST: &str = "400 Bad Request";
const TIMEOUT: &str = "408 Request Timeout";

pub fn serve(mut socket: TcpStream, auth: &[Credential<'_>], config: &Config) {
    let (status, body) = match request(&mut socket, auth, config) {
        Ok(bytes) => ("200 OK", bytes),
        Err(status) => (status, Vec::new()),
    };
    // A single Content-Length framed request per connection. Never reflect
    // program bytes, runtime diagnostics, host paths or credentials.
    let header = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    for mut part in [header.as_bytes(), &body] {
        while !part.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || socket.set_write_timeout(Some(remaining)).is_err() {
                return;
            }
            match socket.write(part) {
                Ok(0) | Err(_) => return,
                Ok(n) => part = &part[n..],
            }
        }
    }
}

fn request(
    socket: &mut TcpStream,
    auth: &[Credential<'_>],
    config: &Config,
) -> Result<Vec<u8>, &'static str> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut read = |buf: &mut [u8]| {
        socket
            .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
            .map_err(|_| TIMEOUT)?;
        match socket.read(buf) {
            Ok(0) => Err(BAD_REQUEST),
            Ok(n) => Ok(n),
            Err(_) => Err(TIMEOUT),
        }
    };
    let mut buffer = [0; 8192];
    let mut used: usize = 0;
    let end = loop {
        let start = used.saturating_sub(3);
        used += read(&mut buffer[used..])?;
        if let Some(i) = buffer[start..used]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
        {
            break start + i + 4;
        }
        if used == buffer.len() {
            return Err("431 Request Header Fields Too Large");
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(&buffer[..end]) != Ok(httparse::Status::Complete(end))
        || req.method != Some("POST")
        || req.version != Some(1)
    {
        return Err(BAD_REQUEST);
    }
    let header = |name: &str| {
        let mut values = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let first = values.next().map(|h| h.value);
        if values.next().is_some() {
            return Err(BAD_REQUEST);
        }
        Ok(first)
    };
    let bearer = header("Authorization")?.unwrap_or_default();
    let principal = auth
        .iter()
        .find(|c| bool::from(bearer.ct_eq(&c.header)))
        .ok_or("401 Unauthorized")?
        .principal;
    if header("Transfer-Encoding")?.is_some() || header("Content-Encoding")?.is_some() {
        return Err(BAD_REQUEST);
    }
    if header("Content-Type")? != Some(b"application/x-protobuf") {
        return Err("415 Unsupported Media Type");
    }
    let dataset = req
        .path
        .and_then(|p| p.strip_prefix("/v1/datasets/"))
        .and_then(|p| p.strip_suffix("/execute"))
        .and_then(|id| config.dataset(principal, id))
        .ok_or("403 Forbidden")?;
    let len = header("Content-Length")?
        .filter(|v| v.iter().all(u8::is_ascii_digit))
        .and_then(|v| std::str::from_utf8(v).ok()?.parse::<usize>().ok())
        .ok_or(BAD_REQUEST)?;
    if len > MAX_PLAN_BYTES {
        return Err("413 Payload Too Large");
    }
    if len == 0 || used - end > len {
        return Err(BAD_REQUEST);
    }
    let mut bytes = vec![0; len];
    let mut offset = used - end;
    bytes[..offset].copy_from_slice(&buffer[end..used]);
    while offset < len {
        offset += read(&mut bytes[offset..])?;
    }
    worker::execute(config, dataset, &bytes).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => "403 Forbidden",
        io::ErrorKind::TimedOut => "504 Gateway Timeout",
        io::ErrorKind::InvalidData => "422 Unprocessable Entity",
        _ => "500 Internal Server Error",
    })
}
