//! Shared host grants and bounded worker for loopback HTTP and stdio MCP.
#![forbid(unsafe_code)]

mod worker;
pub use worker::launch;
pub const PROFILE: &str = "substrait-l2core/1";
use serde::Deserialize;
use std::{
    collections::HashSet,
    error::Error,
    fs::File,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
};

pub const MAX_PLAN_BYTES: usize = 64 << 10;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(skip)]
    legacy: bool,
    #[serde(default = "loopback")]
    pub listen: SocketAddrV4,
    runtime: PathBuf,
    datasets: Vec<Dataset>,
    #[serde(default)]
    principals: Vec<Principal>,
    max_scratch_bytes: Option<u64>,
    timeout_ms: u64,
    max_steps: u64,
    max_cells: u64,
    max_bytes: u64,
    max_response_bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dataset {
    pub id: String,
    #[serde(default)]
    pub plans: Vec<Plan>,
    allow_capabilities: Option<String>,
    allow_functions: Option<String>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    pub hash: String,
    pub path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    token_env: String,
    datasets: Vec<String>,
}

fn loopback() -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)
}

impl Config {
    pub fn load(path: &Path, legacy: bool) -> Result<Self, Box<dyn Error>> {
        let mut config: Self = serde_json::from_reader(File::open(path)?)?;
        if legacy {
            if !config.principals.is_empty() || config.datasets.iter().any(|d| !d.plans.is_empty())
            {
                return Err("legacy mode cannot override scoped grants".into());
            }
            config.principals.push(Principal {
                token_env: "LOOM_NODE_TOKEN".into(),
                datasets: config.datasets.iter().map(|d| d.id.clone()).collect(),
            });
        }
        config.legacy = legacy;
        config.validate()?;
        Ok(config)
    }

    pub fn principals(&self) -> impl Iterator<Item = &Principal> {
        self.principals.iter()
    }

    /// Authenticate the principal in the transport before requesting a grant.
    /// An identity from a different policy snapshot cannot be used here.
    pub fn grant(&self, principal: &Principal, id: &str) -> Option<Grant<'_>> {
        if !self.principals.iter().any(|p| std::ptr::eq(p, principal)) {
            return None;
        }
        self.dataset(principal, id).map(|dataset| Grant {
            config: self,
            dataset,
        })
    }

    fn dataset(&self, principal: &Principal, id: &str) -> Option<&Dataset> {
        if !principal.datasets.iter().any(|d| d == id) {
            return None;
        }
        self.datasets.iter().find(|d| d.id == id)
    }

    fn validate(&self) -> Result<(), &'static str> {
        if *self.listen.ip() != Ipv4Addr::LOCALHOST
            || !self.runtime.is_absolute()
            || !self.runtime.is_file()
            || self.datasets.is_empty()
            || self.principals.is_empty()
            || self.max_scratch_bytes == Some(0)
            || !(1..=300_000).contains(&self.timeout_ms)
            || !(1..=16 << 20).contains(&self.max_response_bytes)
            || !(1..=1 << 50).contains(&self.max_steps)
            || !(1..=1 << 24).contains(&self.max_cells)
            || !(1..=64 << 20).contains(&self.max_bytes)
        {
            return Err("invalid compute node policy");
        }
        let mut ids = HashSet::new();
        for d in &self.datasets {
            let mut hashes = HashSet::new();
            if (!self.legacy && d.plans.is_empty())
                || d.plans.iter().any(|p| {
                    !hashes.insert(&p.hash)
                        || p.hash.len() != 64
                        || !p
                            .hash
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                        || p.path.as_ref().is_some_and(|path| !path.is_absolute())
                })
                || !(1..=64).contains(&d.id.len())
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
        let mut names = HashSet::new();
        for principal in &self.principals {
            let mut scope = HashSet::new();
            if principal.token_env.is_empty()
                || !principal
                    .token_env
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || !names.insert(&principal.token_env)
                || principal.datasets.is_empty()
                || principal
                    .datasets
                    .iter()
                    .any(|id| !ids.contains(id) || !scope.insert(id))
            {
                return Err("invalid principal grant");
            }
        }
        Ok(())
    }
}

impl Principal {
    pub fn token_env(&self) -> &str {
        &self.token_env
    }
}

/// A dataset bound to the immutable configuration that authorized it.
pub struct Grant<'a> {
    config: &'a Config,
    dataset: &'a Dataset,
}

impl Grant<'_> {
    pub fn execute(&self, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
        worker::execute(self.config, self.dataset, bytes)
    }
}

/// Only the approved identity and exact bytes are retained, never an open input.
struct Pinned {
    dataset: usize,
    hash: String,
    bytes: Vec<u8>,
}

pub struct PinnedSession {
    config: Config,
    plans: Vec<Pinned>,
}

impl PinnedSession {
    /// For transports that select one principal at startup. Every plan must
    /// pass inspection before any capabilities can be advertised.
    pub fn open(path: &Path, token_env: &str) -> Result<Self, Box<dyn Error>> {
        let config = Config::load(path, false)?;
        let principal = config
            .principals()
            .find(|p| p.token_env() == token_env)
            .ok_or("unknown principal")?;
        let mut plans = Vec::new();
        for (index, dataset) in config.datasets.iter().enumerate() {
            if config.dataset(principal, &dataset.id).is_none() {
                continue;
            }
            for plan in &dataset.plans {
                let bytes = worker::inspect(&config, dataset, plan)
                    .map_err(|_| "invalid L2S1 grant or runtime inspection failed")?;
                plans.push(Pinned {
                    dataset: index,
                    hash: plan.hash.clone(),
                    bytes,
                });
            }
        }
        Ok(Self { config, plans })
    }

    pub fn plans(&self) -> impl Iterator<Item = (&str, &str)> {
        self.plans
            .iter()
            .map(|p| (self.config.datasets[p.dataset].id.as_str(), p.hash.as_str()))
    }

    pub fn verify(&self, dataset: &str, hash: &str) -> Option<usize> {
        self.plans()
            .position(|(id, digest)| id == dataset && digest == hash)
    }

    pub fn execute(&self, index: usize) -> std::io::Result<Vec<u8>> {
        let plan = self
            .plans
            .get(index)
            .ok_or(std::io::ErrorKind::PermissionDenied)?;
        worker::execute(
            &self.config,
            &self.config.datasets[plan.dataset],
            &plan.bytes,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::env;

    fn policy() -> serde_json::Value {
        json!({
            "listen": "127.0.0.1:0", "runtime": env::current_exe().unwrap(),
            "principals": [{"token_env":"TOKEN_A","datasets":["sensor"]}],
            "datasets": [{"id":"sensor", "plans":[{"hash":"a".repeat(64)}], "path":"/host/sample", "max_input_bytes":8}],
            "timeout_ms":500, "max_steps":1000, "max_cells":4,
            "max_bytes":100, "max_response_bytes":1000
        })
    }

    #[test]
    fn grants_are_scoped_to_one_policy_and_recheck_plan_bytes() {
        let config: Config = serde_json::from_value(policy()).unwrap();
        let other: Config = serde_json::from_value(policy()).unwrap();
        let principal = config.principals().next().unwrap();
        assert!(other.grant(principal, "sensor").is_none());
        assert!(config.grant(principal, "other").is_none());
        let grant = config.grant(principal, "sensor").unwrap();
        assert_eq!(
            grant.execute(b"changed").unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn scoped_configuration_rejects_missing_or_ambiguous_authority() {
        let mut value = policy();
        for invalid in [
            json!([]),
            json!([{"hash":"*"}]),
            json!([{"hash":"a".repeat(64)},{"hash":"a".repeat(64)}]),
        ] {
            value["datasets"][0]["plans"] = invalid;
            let config: Config = serde_json::from_value(value.clone()).unwrap();
            assert!(config.validate().is_err());
        }
        let mut value = policy();
        for invalid in [json!([]), json!(["sensor", "sensor"]), json!(["unknown"])] {
            value["principals"][0]["datasets"] = invalid;
            let config: Config = serde_json::from_value(value.clone()).unwrap();
            assert!(config.validate().is_err());
        }
    }

    #[test]
    fn legacy_requires_explicit_opt_in_and_cannot_override_a_scope() {
        let mut value = policy();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), value.to_string()).unwrap();
        assert!(Config::load(file.path(), true).is_err());
        value.as_object_mut().unwrap().remove("principals");
        value["datasets"][0]
            .as_object_mut()
            .unwrap()
            .remove("plans");
        std::fs::write(file.path(), value.to_string()).unwrap();
        assert!(Config::load(file.path(), false).is_err());
        let config = Config::load(file.path(), true).unwrap();
        assert!(config.legacy);
        assert!(config.dataset(&config.principals[0], "sensor").is_some());
    }

    #[test]
    fn reject_public_listener_duplicate_grants_and_unsafe_limits() {
        let value = policy();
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
