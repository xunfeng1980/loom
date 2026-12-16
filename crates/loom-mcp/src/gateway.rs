//! Shared stdio protocol and verification boundary for read-only backends.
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
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::future::Future;
use tokio::sync::Mutex;

#[derive(schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Request<I> {
    ir: I,
}

pub(crate) fn parse_ir<I: DeserializeOwned>(args: Value) -> Result<I, &'static str> {
    // Serde also accepts positional arrays for structs. MCP exposes only objects.
    if !args["ir"].is_object() {
        return Err("invalid_ir");
    }
    let request: Request<I> = serde_json::from_value(args).map_err(|_| "invalid_ir")?;
    Ok(request.ir)
}

pub(crate) trait Backend: Send + Sync + 'static {
    type Ir: DeserializeOwned + schemars::JsonSchema + 'static;
    type Plan: Send;
    const DESCRIPTION: &'static str;

    fn capabilities(&self) -> Value;
    fn verify(&self, ir: Self::Ir) -> Result<Self::Plan, &'static str>;
    fn execute(&self, plan: Self::Plan)
        -> impl Future<Output = Result<Value, &'static str>> + Send;
}

struct Gateway<B> {
    backend: B,
    slot: Mutex<()>,
}

impl<B: Backend> Gateway<B> {
    fn verify(&self, args: Value) -> Result<B::Plan, &'static str> {
        self.backend.verify(parse_ir(args)?)
    }

    async fn execute(&self, args: Value) -> Result<Value, &'static str> {
        let plan = self.verify(args)?;
        let _permit = self.slot.try_lock().map_err(|_| "busy")?;
        self.backend.execute(plan).await
    }
}

impl<B: Backend> ServerHandler for Gateway<B> {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("loom-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Use loom.capabilities for available plans. Execution rechecks all grants.",
            )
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
                "List available IR examples and limits.",
                schema_for_type::<Empty>(),
            ),
            Tool::new(
                "loom.verify",
                "Check static grants without calling the backend service. Runtime checks still apply.",
                schema_for_type::<Request<B::Ir>>(),
            ),
            Tool::new(
                "loom.execute",
                B::DESCRIPTION,
                schema_for_type::<Request<B::Ir>>(),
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
            "loom.capabilities" if args == json!({}) => Ok(self.backend.capabilities()),
            "loom.capabilities" => Err("invalid_arguments"),
            "loom.verify" => self
                .verify(args)
                .map(|_| json!({"verified":true, "stage":"static", "executed":false})),
            "loom.execute" => self.execute(args).await,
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

pub(crate) async fn serve<B: Backend>(backend: B) -> Result<(), Box<dyn std::error::Error>> {
    let gateway = Gateway {
        backend,
        slot: Mutex::new(()),
    };
    let (read, write) = stdio_pipes();
    let transport =
        AsyncRwTransport::<RoleServer, _, _>::new(read, write).with_max_line_length(64 * 1024);
    gateway.serve(transport).await?.waiting().await?;
    Ok(())
}
