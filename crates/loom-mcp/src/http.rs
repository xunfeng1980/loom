//! A single read-only order status grant. The host owns the destination.
use crate::gateway::Backend;
use reqwest::{Client, StatusCode};
use rmcp::schemars;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

const INVALID: &str = "invalid_order_response";
const UNAVAILABLE: &str = "order_api_unavailable";

#[derive(clap::Args)]
pub struct Config {
    /// Port of the trusted order API on 127.0.0.1.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
    /// The only order this session may read.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    order_id: u64,
}

pub struct Orders {
    order_id: u64,
    api: LocalApi,
}

impl Config {
    pub fn connect(self) -> Result<Orders, reqwest::Error> {
        Ok(Orders {
            order_id: self.order_id,
            api: LocalApi::new(self.port, INVALID, UNAVAILABLE)?,
        })
    }
}

/// Both HTTP backends bind the authority at startup and only supply a verified path.
pub(crate) struct LocalApi {
    port: u16,
    client: Client,
    invalid: &'static str,
    unavailable: &'static str,
}

impl LocalApi {
    pub fn new(
        port: u16,
        invalid: &'static str,
        unavailable: &'static str,
    ) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(2))
            .build()?;
        Ok(Self {
            port,
            client,
            invalid,
            unavailable,
        })
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, &'static str> {
        let url = format!("http://127.0.0.1:{}{path}", self.port);
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| self.unavailable)?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err("access_denied"),
            _ => return Err(self.unavailable),
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| self.unavailable)? {
            if chunk.len() > 4096 - body.len() {
                return Err(self.invalid);
            }
            body.extend_from_slice(&chunk);
        }
        if !body.trim_ascii_start().starts_with(b"{") {
            return Err(self.invalid);
        }
        serde_json::from_slice(&body).map_err(|_| self.invalid)
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    /// Only "order.status" is granted.
    op: String,
    order_id: u64,
}

pub struct VerifiedOrder(u64);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Paid,
    Shipped,
    Cancelled,
}

#[derive(Deserialize)]
struct Reply {
    order_id: u64,
    status: Status,
}

impl Backend for Orders {
    type Ir = Lookup;
    type Plan = VerifiedOrder;
    const DESCRIPTION: &'static str = "Verify and read the status of the granted order.";

    fn capabilities(&self) -> Value {
        json!({"plans":[{"ir":{"op":"order.status", "order_id":self.order_id}}]})
    }

    fn verify(&self, ir: Lookup) -> Result<VerifiedOrder, &'static str> {
        if ir.op != "order.status" {
            return Err("operation_denied");
        }
        if ir.order_id != self.order_id {
            return Err("order_denied");
        }
        Ok(VerifiedOrder(ir.order_id))
    }

    async fn execute(&self, VerifiedOrder(id): VerifiedOrder) -> Result<Value, &'static str> {
        // Project only the requested ID and a known status. Never relay raw API data.
        let reply: Reply = self.api.get(&format!("/orders/{id}")).await?;
        if reply.order_id != id {
            return Err(INVALID);
        }
        Ok(json!({"verified":true, "executed":true, "order_id":id, "status":reply.status}))
    }
}
