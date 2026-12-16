//! Only command-line arguments select a source. Parsing never opens a file
//! or connects to a remote endpoint.
use std::fs::File;
use std::io::{self, Read};
use std::time::Duration;

use reqwest::{blocking::Client, redirect::Policy, Url, Version};

use super::USAGE;

pub(super) enum Operation {
    Stdin,
    File(String),
    Text(String),
    Hex(Vec<u8>),
    HttpStatus(Url),
    HttpGet(Url),
}

impl Operation {
    pub(super) fn parse(args: &mut impl Iterator<Item = String>) -> Result<Self, String> {
        let name = args.next().ok_or(USAGE)?;
        let mut value = || args.next().ok_or(USAGE);
        match name.as_str() {
            "stdin" => Ok(Self::Stdin),
            "file" => Ok(Self::File(value()?)),
            "text" => Ok(Self::Text(value()?)),
            "hex" => hex::decode(value()?)
                .map(Self::Hex)
                .map_err(|e| format!("invalid hex: {e}")),
            "http-status" => http_url(&value()?).map(Self::HttpStatus),
            "http-get" => http_url(&value()?).map(Self::HttpGet),
            _ => Err(format!("unknown operation '{name}'. {USAGE}")),
        }
    }

    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::File(_) => "file",
            Self::Text(_) => "text",
            Self::Hex(_) => "hex",
            Self::HttpStatus(_) => "http-status",
            Self::HttpGet(_) => "http-get",
        }
    }

    pub(super) fn check_length(&self, needed: usize) -> Result<(), String> {
        match self {
            Self::Text(text) => check_len(text.len(), needed),
            Self::Hex(bytes) => check_len(bytes.len(), needed),
            Self::HttpStatus(_) => check_len(b"HTTP/1.1 200".len(), needed),
            _ => Ok(()),
        }
    }

    pub(super) fn read_prefix(self, needed: usize) -> Result<Vec<u8>, String> {
        if needed == 0 {
            return Ok(Vec::new());
        }
        let mut source: Box<dyn Read> = match self {
            Self::Stdin => Box::new(io::stdin().lock()),
            Self::File(path) => {
                Box::new(File::open(&path).map_err(|e| format!("open {path}: {e}"))?)
            }
            Self::Text(text) => Box::new(io::Cursor::new(text)),
            Self::Hex(bytes) => Box::new(io::Cursor::new(bytes)),
            Self::HttpGet(url) => {
                let response = client()?
                    .get(url)
                    .header("Accept-Encoding", "identity")
                    .send()
                    .map_err(http_error)?;
                if !response.status().is_success() {
                    return Err(format!("http-get: {}", response.status()));
                }
                Box::new(response)
            }
            Self::HttpStatus(url) => {
                let response = client()?.head(url).send().map_err(http_error)?;
                let version = match response.version() {
                    Version::HTTP_10 => "HTTP/1.0",
                    Version::HTTP_11 => "HTTP/1.1",
                    _ => return Err("expected an HTTP/1.x response".into()),
                };
                // Only the normalized version and status are visible to the IR.
                let prefix = format!("{version} {}", response.status().as_str());
                Box::new(io::Cursor::new(prefix))
            }
        };
        let mut bytes = Vec::new();
        source
            .by_ref()
            .take(needed as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read input: {e}"))?;
        check_len(bytes.len(), needed)?;
        Ok(bytes)
    }
}

fn check_len(available: usize, needed: usize) -> Result<(), String> {
    if available < needed {
        return Err(format!("short input: need {needed} bytes, got {available}"));
    }
    Ok(())
}

fn http_url(value: &str) -> Result<Url, String> {
    let url = Url::parse(value).map_err(|e| format!("invalid HTTP URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("expected an HTTP(S) URL without credentials".into());
    }
    Ok(url)
}

fn client() -> Result<Client, String> {
    Client::builder()
        .http1_only()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(http_error)
}

fn http_error(err: reqwest::Error) -> String {
    format!("HTTP operation failed: {}", err.without_url())
}
