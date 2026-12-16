//! Docker-free stdio MCP service. The client never selects paths or SQL.
mod backend;
mod plan;

use backend::{Host, MAX_GROUPS};
use clap::Parser;
use plan::{Plan, Request};
use rmcp::{
    handler::server::common::schema_for_type,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    schemars,
    service::RequestContext,
    transport::{async_rw::AsyncRwTransport, stdio_pipes},
    ErrorData, RoleServer, ServerHandler, ServiceExt,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

#[derive(schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Empty {}

struct Gateway {
    host: Host,
    scan: Mutex<()>,
}

impl Gateway {
    fn capabilities(&self) -> Value {
        json!({
            "plans": [Plan::Total.example(), Plan::ByRegion.example()],
            "min_distinct_customers": self.host.min_customers,
            "max_groups": MAX_GROUPS,
        })
    }

    async fn execute(&self, plan: Plan) -> Result<Value, &'static str> {
        let _permit = self.scan.try_lock().map_err(|_| "busy")?;
        let rows = self.host.execute(plan).await?;
        Ok(json!({"verified":true, "executed":true, "rows":rows}))
    }
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("loom-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions("Use loom.capabilities for granted order plans. Only aggregate results can be released.")
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if request.is_some_and(|p| p.cursor.is_some()) {
            return Err(ErrorData::invalid_params("Unknown cursor", None));
        }
        let tools = vec![
            Tool::new(
                "loom.capabilities",
                "List granted orders IR examples and release limits.",
                schema_for_type::<Empty>(),
            ),
            Tool::new(
                "loom.verify",
                "Check IR against static grants without opening the data. Runtime checks still apply.",
                schema_for_type::<Request>(),
            ),
            Tool::new(
                "loom.execute",
                "Verify and run orders IR. Return total_cents, optionally grouped by region_id.",
                schema_for_type::<Request>(),
            ),
        ];
        let annotations = ToolAnnotations::new().read_only(true).open_world(false);
        Ok(ListToolsResult::with_all_items(
            tools
                .into_iter()
                .map(|t| t.with_annotations(annotations.clone()))
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool = request.name.as_ref();
        let args = Value::Object(request.arguments.unwrap_or_default());
        // No saved approvals. Every execute checks the actual arguments.
        let result = match tool {
            "loom.capabilities" if args == json!({}) => Ok(self.capabilities()),
            "loom.capabilities" => Err("invalid_arguments"),
            "loom.verify" => Plan::verify(args)
                .map(|_| json!({"verified":true, "stage":"static", "executed":false})),
            "loom.execute" => match Plan::verify(args) {
                Ok(plan) => self.execute(plan).await,
                Err(reason) => Err(reason),
            },
            _ => return Err(ErrorData::invalid_params("Unknown tool", None)),
        };
        // Stdout belongs to MCP. Never log arguments, results, paths or DuckDB diagnostics.
        eprintln!(
            "{}",
            json!({"tool":tool, "outcome":result.as_ref().err().copied().unwrap_or("ok")})
        );
        Ok(match result {
            Ok(value) => CallToolResult::structured(value),
            Err(reason) => CallToolResult::structured_error(json!({"error":reason})),
        }
        .into())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = Host::parse();
    host.check_paths()?;
    let gateway = Gateway {
        host,
        scan: Mutex::new(()),
    };
    let (read, write) = stdio_pipes();
    let transport =
        AsyncRwTransport::<RoleServer, _, _>::new(read, write).with_max_line_length(64 * 1024);
    gateway.serve(transport).await?.waiting().await?;
    Ok(())
}
