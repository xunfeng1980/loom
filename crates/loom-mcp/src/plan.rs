//! The only input to the SQL backend is a closed, verified plan.
//! No client-provided strings, including column names, reach the backend.
use rmcp::schemars;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    ir: OrderIr,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct OrderIr {
    /// The logical resource "orders".
    source: String,
    /// Only "sum" is granted.
    op: String,
    /// Only "amount_cents" is granted.
    column: String,
    /// Use [] for the total or ["region_id"] for regional totals.
    group_by: Vec<String>,
    /// Only "mcp" is granted.
    release: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Total,
    ByRegion,
}

impl Plan {
    pub fn verify(arguments: Value) -> Result<Self, &'static str> {
        // Serde also accepts positional arrays for structs. MCP exposes only objects.
        if !arguments["ir"].is_object() {
            return Err("invalid_ir");
        }
        let Request { ir } = serde_json::from_value(arguments).map_err(|_| "invalid_ir")?;
        if ir.source != "orders" {
            return Err("source_denied");
        }
        if ir.release != "mcp" {
            return Err("release_denied");
        }
        if ir.op != "sum" {
            return Err("operation_denied");
        }
        if ir.column != "amount_cents" {
            return Err("column_denied");
        }
        match ir.group_by.as_slice() {
            [] => Ok(Self::Total),
            [key] if key == "region_id" => Ok(Self::ByRegion),
            _ => Err("group_denied"),
        }
    }

    pub fn example(self) -> Value {
        let group_by: &[&str] = match self {
            Self::Total => &[],
            Self::ByRegion => &["region_id"],
        };
        json!({"ir": {
            "source":"orders", "op":"sum", "column":"amount_cents",
            "group_by":group_by, "release":"mcp"
        }})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_cover_both_grants() {
        for plan in [Plan::Total, Plan::ByRegion] {
            assert_eq!(Plan::verify(plan.example()), Ok(plan));
        }
    }

    #[test]
    fn reject_positional_ir_even_for_authorized_fields() {
        let positional = json!({"ir":["orders", "sum", "amount_cents", [], "mcp"]});
        assert_eq!(Plan::verify(positional), Err("invalid_ir"));
    }

    #[test]
    fn no_overrides_expressions_or_alternate_sinks() {
        for (field, value, reason) in [
            ("source", json!("/tmp/data"), "source_denied"),
            ("release", json!("http.post"), "release_denied"),
            ("op", json!("project"), "operation_denied"),
            ("column", json!("national_id"), "column_denied"),
            (
                "column",
                json!("amount_cents + customer_id"),
                "column_denied",
            ),
            ("column", json!({"op":"cast"}), "invalid_ir"),
            (
                "group_by",
                json!(["region_id", "customer_id"]),
                "group_denied",
            ),
            ("group_by", json!(null), "invalid_ir"),
            ("filter", json!("customer_id=1"), "invalid_ir"),
            ("min_customers", json!(1), "invalid_ir"),
        ] {
            let mut args = Plan::Total.example();
            args["ir"][field] = value;
            assert_eq!(Plan::verify(args), Err(reason));
        }
        let mut args = Plan::Total.example();
        args["policy"] = json!({});
        assert_eq!(Plan::verify(args), Err("invalid_ir"));
    }
}
