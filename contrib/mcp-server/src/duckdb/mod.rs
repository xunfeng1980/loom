//! Trusted host configuration and the DuckDB loom_scan release boundary.
mod plan;

use crate::gateway::Backend;
use plan::{OrderIr, Plan};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

const MAX_GROUPS: usize = 64;
const SCAN_ERROR: &str = "scan_failed";

#[derive(clap::Args)]
pub struct Host {
    /// Absolute path to a trusted DuckDB v1.5.3 executable.
    #[arg(long)]
    duckdb: PathBuf,
    /// Absolute path to the host-built loom.duckdb_extension.
    #[arg(long)]
    extension: PathBuf,
    /// Local, immutable Parquet or Lance data file with a trusted .substrait.
    #[arg(long)]
    orders: PathBuf,
    /// Minimum distinct customers required in every released group.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(2..))]
    min_customers: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    region_id: Option<i32>,
    customers: u64,
    total_cents: Option<i64>,
    valid: bool,
}

#[derive(Serialize, Debug)]
struct Released {
    #[serde(skip_serializing_if = "Option::is_none")]
    region_id: Option<i32>,
    total_cents: i64,
}

impl Host {
    pub fn check_paths(&self) -> Result<(), &'static str> {
        for path in [&self.duckdb, &self.extension, &self.orders] {
            if !path.is_absolute() || path.to_str().is_none_or(|s| s.contains(['\r', '\n'])) {
                return Err("expected absolute UTF-8 host paths without line breaks");
            }
        }
        Ok(())
    }

    fn sql(&self, plan: Plan) -> String {
        let (region, group) = match plan {
            Plan::Total => ("NULL::INTEGER", ""),
            Plan::ByRegion => (
                "region_id::INTEGER",
                "GROUP BY region_id ORDER BY region_id",
            ),
        };
        let extension = self.extension.to_string_lossy().replace('\'', "''");
        let orders = self.orders.to_string_lossy().replace('\'', "''");
        // The scanner opens both files through DuckDB's filesystem policy.
        // Only the host supplies the dataset path and its adjacent plan.
        let limit = MAX_GROUPS + 1;
        format!(
            "SET autoinstall_known_extensions=false;
             SET autoload_known_extensions=false;
             SET threads=1;
             SET memory_limit='256MB';
             SET max_temp_directory_size='0B';
             LOAD '{extension}';
             SET allowed_paths=['{orders}', '{orders}.substrait'];
             SET enable_external_access=false;
             SELECT {region} AS region_id,
                    count(DISTINCT customer_id) AS customers,
                    sum(amount_cents)::BIGINT AS total_cents,
                    (typeof(any_value(amount_cents))='BIGINT'
                     AND typeof(any_value(customer_id))='BIGINT'
                     AND typeof(any_value(region_id))='INTEGER'
                     AND count(*)=count(amount_cents)
                     AND count(*)=count(customer_id)
                     AND count(*)=count(region_id)) AS valid
             FROM loom_scan('{orders}') {group} LIMIT {limit};"
        )
    }
}

impl Backend for Host {
    type Ir = OrderIr;
    type Plan = Plan;
    const DESCRIPTION: &'static str = "Verify and sum orders in cents, optionally by region_id.";

    fn capabilities(&self) -> Value {
        json!({
            "plans": [Plan::Total.example(), Plan::ByRegion.example()],
            "min_distinct_customers": self.min_customers,
            "max_groups": MAX_GROUPS,
        })
    }

    fn verify(&self, ir: OrderIr) -> Result<Plan, &'static str> {
        Plan::verify(ir)
    }

    async fn execute(&self, plan: Plan) -> Result<Value, &'static str> {
        let mut command = Command::new(&self.duckdb);
        command
            .env_clear()
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .args(["-no-init", "-unsigned", "-batch", "-bail", "-json", "-c"])
            .arg(self.sql(plan));
        let output = timeout(Duration::from_secs(5), command.output())
            .await
            .map_err(|_| "scan_timeout")?
            .map_err(|_| SCAN_ERROR)?;
        if !output.status.success() {
            return Err(SCAN_ERROR);
        }
        let rows = serde_json::from_slice(&output.stdout).map_err(|_| SCAN_ERROR)?;
        let rows = release(plan, self.min_customers, rows)?;
        Ok(json!({"verified":true, "executed":true, "rows":rows}))
    }
}

// Reject the entire response, including large groups, if any group fails.
// Returning partial results alongside an overall total would expose the remainder.
fn release(plan: Plan, minimum: u32, rows: Vec<Candidate>) -> Result<Vec<Released>, &'static str> {
    if rows.is_empty() || rows.len() > MAX_GROUPS || (plan == Plan::Total && rows.len() != 1) {
        return Err("group_count");
    }
    rows.into_iter()
        .map(|row| {
            if !row.valid || row.region_id.is_some() != (plan == Plan::ByRegion) {
                return Err(SCAN_ERROR);
            }
            if row.customers < u64::from(minimum) {
                return Err("small_group");
            }
            Ok(Released {
                region_id: row.region_id,
                total_cents: row.total_cents.ok_or(SCAN_ERROR)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(id: i32, customers: u64) -> Candidate {
        Candidate {
            region_id: Some(id),
            customers,
            total_cents: Some(500),
            valid: true,
        }
    }

    #[test]
    fn all_or_nothing_and_no_private_counts() {
        let rows = vec![group(1, 3), group(2, 2)];
        assert_eq!(release(Plan::ByRegion, 3, rows).unwrap_err(), "small_group");
        let rows = release(Plan::ByRegion, 3, vec![group(1, 3)]).unwrap();
        assert_eq!(
            serde_json::to_value(rows).unwrap(),
            serde_json::json!([{"region_id":1,"total_cents":500}])
        );
    }

    #[test]
    fn reject_wrong_shape_and_excess_groups() {
        assert!(release(Plan::Total, 3, vec![group(1, 4)]).is_err());
        let rows = (0..=MAX_GROUPS).map(|i| group(i as i32, 4)).collect();
        assert_eq!(release(Plan::ByRegion, 3, rows).unwrap_err(), "group_count");
    }
}
