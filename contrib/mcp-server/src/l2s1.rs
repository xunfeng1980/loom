//! Only the host selects the stdio principal, executable, files and budgets.
//! Client IR is a reference into immutable, inspected L2S1 bytes.
use crate::gateway::Backend;
use loom_host::{PinnedSession, PROFILE};
use rmcp::schemars;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{error::Error, path::PathBuf, sync::Arc};
use tokio::sync::Mutex;

#[derive(clap::Args)]
pub struct Host {
    /// Trusted compute policy with a plan path for each authorized hash.
    #[arg(long)]
    config: PathBuf,
    /// Select the host principal by token_env name. No bearer is needed on stdio.
    #[arg(long)]
    principal_env: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    dataset: String,
    hash: String,
}

pub struct Session {
    host: Arc<PinnedSession>,
    worker: Arc<Mutex<()>>,
}

impl Host {
    pub fn connect(self) -> Result<Session, Box<dyn Error>> {
        Ok(Session {
            host: Arc::new(PinnedSession::open(&self.config, &self.principal_env)?),
            worker: Arc::new(Mutex::new(())),
        })
    }
}

impl Backend for Session {
    type Ir = Request;
    type Plan = usize;
    const DESCRIPTION: &'static str =
        "Run a host-approved Substrait plan with the host's input and limits.";

    fn capabilities(&self) -> Value {
        let plans: Vec<_> = self
            .host
            .plans()
            .map(|(dataset, hash)| json!({"ir":{"dataset":dataset, "hash":hash}}))
            .collect();
        json!({"profile":PROFILE,"plans":plans})
    }

    fn verify(&self, ir: Request) -> Result<usize, &'static str> {
        self.host.verify(&ir.dataset, &ir.hash).ok_or("plan_denied")
    }

    async fn execute(&self, index: usize) -> Result<Value, &'static str> {
        // Retain the permit in the worker even if an MCP cancellation drops the future.
        let permit = self.worker.clone().try_lock_owned().map_err(|_| "busy")?;
        let host = self.host.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let bytes = host.execute(index).map_err(|_| "execution_failed")?;
            let result: Value = serde_json::from_slice(&bytes).map_err(|_| "execution_failed")?;
            if !result["columns"].is_array() || !result["rows"].is_array() {
                return Err("execution_failed");
            }
            Ok(json!({
                "verified": true, "executed": true,
                "data": {"columns": result["columns"], "rows": result["rows"]},
            }))
        })
        .await
        .map_err(|_| "execution_failed")?
    }
}
