//! Only the host selects the stdio principal, executable, files and budgets.
//! Client IR is a reference into immutable, inspected L2S1 bytes.
use crate::gateway::Backend;
use loom_compute_node::{worker, Config};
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

struct Pinned {
    dataset: usize,
    hash: String,
    bytes: Vec<u8>,
}

pub struct Session {
    config: Arc<Config>,
    plans: Arc<Vec<Pinned>>,
    worker: Arc<Mutex<()>>,
}

impl Host {
    pub fn connect(self) -> Result<Session, Box<dyn Error>> {
        let config = Config::load(&self.config, false)?;
        let principal = config
            .principals
            .iter()
            .find(|p| p.token_env == self.principal_env)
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
        Ok(Session {
            config: Arc::new(config),
            plans: Arc::new(plans),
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
            .plans
            .iter()
            .map(|p| json!({"ir":{"dataset":self.config.datasets[p.dataset].id, "hash":p.hash}}))
            .collect();
        json!({"profile":"substrait-l2core/1","plans":plans})
    }

    fn verify(&self, ir: Request) -> Result<usize, &'static str> {
        self.plans
            .iter()
            .position(|p| self.config.datasets[p.dataset].id == ir.dataset && p.hash == ir.hash)
            .ok_or("plan_denied")
    }

    async fn execute(&self, index: usize) -> Result<Value, &'static str> {
        // Retain the permit in the worker even if an MCP cancellation drops the future.
        let permit = self.worker.clone().try_lock_owned().map_err(|_| "busy")?;
        let config = self.config.clone();
        let plans = self.plans.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let plan = &plans[index];
            let bytes = worker::execute(&config, &config.datasets[plan.dataset], &plan.bytes)
                .map_err(|_| "execution_failed")?;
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
