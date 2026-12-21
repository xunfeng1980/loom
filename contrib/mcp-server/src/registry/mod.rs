//! Runtime registration only narrows host grants. The MCP side never receives
//! management tokens or constructs a URL from client arguments.
mod admin;
mod policy;

use crate::{
    gateway::{self, Backend},
    http::LocalApi,
};
use rmcp::schemars;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, RwLock},
};

const INVALID: &str = "invalid_response";
const MAX_OPERATIONS: usize = 32;
const MAX_MANIFEST: usize = 8192;
type Error = Box<dyn std::error::Error>;

#[derive(clap::Args)]
pub struct Config {
    /// Private JSON file with loopback services, registrar tokens and read grants.
    #[arg(long)]
    grants: PathBuf,
    /// Loopback-only management listener. MCP remains on stdio.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    admin_port: u16,
    /// Optional initial operation manifest. Repeat for additional operations.
    #[arg(long)]
    manifest: Vec<PathBuf>,
    /// Host-approved order policy compiled with loom compile --transition.
    #[arg(long, requires = "tenant_id")]
    policy: Option<PathBuf>,
    /// Trusted tenant for this single-agent stdio session.
    #[arg(long, requires = "policy", value_parser = clap::value_parser!(i64).range(1..))]
    tenant_id: Option<i64>,
}

pub async fn serve(config: Config) -> Result<(), Error> {
    let services = admin::load(&config.grants, config.admin_port)?;
    for grant in services.values() {
        policy::check_scope(grant, config.policy.is_some())?;
    }
    let policy = match (config.policy, config.tenant_id) {
        (Some(path), Some(tenant)) => Some(Arc::new(policy::Policy::start(path, tenant).await?)),
        (None, None) => None,
        _ => return Err("policy and tenant ID must be provided together".into()),
    };
    let registry = Registry {
        policy,
        ..Registry::default()
    };
    for path in config.manifest {
        let manifest = Manifest::parse(&std::fs::read(path)?)?;
        let service = services
            .get(&manifest.executor.service)
            .ok_or("unknown service")?;
        registry.register(service, manifest)?;
    }
    let listener =
        tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, config.admin_port)).await?;
    tokio::select! {
        result = admin::listen(listener, services, registry.clone()) => result,
        result = gateway::serve(registry) => result,
    }
}

// Every service has one resource in this MVP. The host supplies the complete
// path components and the maximum set of releasable, typed business fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    service: String,
    tenant_id: Option<i64>,
    port: u16,
    collection: String,
    key: String,
    value: Value,
    fields: BTreeMap<String, Field>,
    token: String,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "lowercase")]
enum Field {
    Uint,
    Enum(Vec<String>),
}

impl Field {
    fn accepts(&self, value: &Value) -> bool {
        match self {
            Self::Uint => value.is_u64(),
            Self::Enum(options) => options.iter().any(|s| value == s),
        }
    }
}

fn segment(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

impl Grant {
    fn valid(&self, admin_port: u16) -> bool {
        self.port != 0
            && self.port != admin_port
            && self.service != "loom"
            && segment(&self.service)
            && segment(&self.collection)
            && segment(&self.key)
            && self.key != "op"
            && (self.value.is_u64() || self.value.as_str().is_some_and(segment))
            && !self.fields.contains_key(&self.key)
            && !self.fields.is_empty()
            && self.fields.keys().all(|k| segment(k))
            && self.token.len() == 64
            && self.token.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    name: String,
    effect: String,
    input: BTreeMap<String, Input>,
    executor: Executor,
    output: Output,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "lowercase")]
enum Input {
    Integer {
        minimum: u64,
    },
    String {
        #[serde(rename = "maxLength")]
        max_length: usize,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Executor {
    #[serde(rename = "type")]
    kind: String,
    service: String,
    method: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    fields: Vec<String>,
}

struct Operation {
    name: String,
    tenant_id: Option<i64>,
    key: String,
    value: Value,
    api: LocalApi,
    path: String,
    fields: BTreeMap<String, Field>,
}

impl Manifest {
    fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        // Serde can also decode positional arrays as structs. Require an object.
        if bytes.len() > MAX_MANIFEST || !bytes.trim_ascii_start().starts_with(b"{") {
            return Err("invalid_manifest");
        }
        serde_json::from_slice(bytes).map_err(|_| "invalid_manifest")
    }

    fn bind(self, grant: &Grant) -> Result<Operation, &'static str> {
        let key = &grant.key;
        let exec = self.executor;
        let output = self.output.fields;
        let input_ok = match self.input.get(key) {
            Some(Input::Integer { minimum }) => grant.value.as_u64().is_some_and(|n| n >= *minimum),
            Some(Input::String { max_length }) => {
                grant.value.as_str().is_some_and(|s| s.len() <= *max_length)
            }
            None => false,
        };
        if !self
            .name
            .split_once('.')
            .is_some_and(|(ns, op)| ns == grant.service && segment(op))
            || self.effect != "read"
            || self.input.len() != 1
            || !input_ok
            || exec.kind != "http"
            || exec.service != grant.service
            || exec.method != "GET"
            || exec.path != format!("/{}/{{{key}}}", grant.collection)
            || !output.contains(key)
            || output.len() < 2
        {
            return Err("manifest_denied");
        }

        let mut fields = BTreeMap::new();
        for name in output.iter().filter(|k| *k != key) {
            let field = grant.fields.get(name).ok_or("manifest_denied")?;
            fields.insert(name.clone(), field.clone());
        }
        if fields.len() + 1 != output.len() {
            return Err("manifest_denied");
        }
        let id = grant
            .value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| grant.value.to_string());
        Ok(Operation {
            name: self.name,
            tenant_id: grant.tenant_id,
            key: key.clone(),
            value: grant.value.clone(),
            api: LocalApi::new(grant.port, INVALID, "api_unavailable")
                .map_err(|_| "api_unavailable")?,
            path: format!("/{}/{id}", grant.collection),
            fields,
        })
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Invocation {
    /// Use a plan from loom.capabilities, including its exact resource key.
    op: String,
    #[serde(flatten)]
    args: BTreeMap<String, Value>,
}

#[derive(Default, Clone)]
struct Registry {
    entries: Arc<RwLock<BTreeMap<String, Arc<Operation>>>>,
    policy: Option<Arc<policy::Policy>>,
}

impl Registry {
    fn register(&self, grant: &Grant, manifest: Manifest) -> Result<(), &'static str> {
        let op = manifest.bind(grant)?;
        let mut entries = self.entries.write().unwrap();
        if entries.contains_key(&op.name) {
            return Err("already_registered");
        }
        if entries.len() >= MAX_OPERATIONS {
            return Err("registry_full");
        }
        entries.insert(op.name.clone(), Arc::new(op));
        Ok(())
    }

    fn unregister(&self, grant: &Grant, name: &str) -> bool {
        name.split_once('.')
            .is_some_and(|(ns, _)| ns == grant.service)
            && self.entries.write().unwrap().remove(name).is_some()
    }

    // A remove followed by registration of the same name must invalidate old plans too.
    fn current(&self, op: &Arc<Operation>) -> Result<(), &'static str> {
        match self.entries.read().unwrap().get(&op.name) {
            Some(active) if Arc::ptr_eq(active, op) => Ok(()),
            _ => Err("operation_denied"),
        }
    }

    fn in_scope(&self, op: &Operation) -> bool {
        op.tenant_id == self.policy.as_ref().map(|p| p.tenant)
    }
}

impl Backend for Registry {
    type Ir = Invocation;
    type Plan = Arc<Operation>;
    const DESCRIPTION: &'static str =
        "Verify and read a currently registered host-granted resource.";

    fn capabilities(&self) -> Value {
        let entries = self.entries.read().unwrap();
        let plans: Vec<_> = entries
            .values()
            .filter(|op| self.in_scope(op))
            .map(|op| {
                let fields: Vec<_> = std::iter::once(&op.key).chain(op.fields.keys()).collect();
                json!({"ir":{"op":op.name, (op.key.clone()):op.value}, "fields":fields})
            })
            .collect();
        json!({"plans":plans})
    }

    fn verify(&self, ir: Invocation) -> Result<Self::Plan, &'static str> {
        let entries = self.entries.read().unwrap();
        let op = entries
            .get(&ir.op)
            .filter(|op| self.in_scope(op))
            .ok_or("operation_denied")?;
        if ir.args.len() != 1 || !ir.args.contains_key(&op.key) {
            return Err("invalid_ir");
        }
        if ir.args[&op.key] != op.value {
            return Err("resource_denied");
        }
        Ok(op.clone())
    }

    async fn execute(&self, op: Self::Plan) -> Result<Value, &'static str> {
        self.current(&op)?;
        if let Some(policy) = &self.policy {
            policy.dispatch(&op).await?;
            // The administrator can replace this operation during the policy call.
            self.current(&op)?;
        }
        let mut reply: BTreeMap<String, Value> = op.api.get(&op.path).await?;
        let mask = if let Some(policy) = &self.policy {
            let current = self.current(&op);
            let tenant = reply.get("tenant_id").and_then(Value::as_i64).unwrap_or(0);
            let decision = policy.release(&op, tenant, current.is_ok()).await;
            current?;
            Some(decision?)
        } else {
            None
        };
        self.current(&op)?;
        if reply.get(&op.key) != Some(&op.value) {
            return Err(INVALID);
        }
        let mut data = serde_json::Map::new();
        for (key, field) in &op.fields {
            if mask.is_some_and(|mask| !policy::permits(mask, key)) {
                continue;
            }
            let value = reply
                .remove(key)
                .filter(|v| field.accepts(v))
                .ok_or(INVALID)?;
            data.insert(key.clone(), value);
        }
        if data.is_empty() {
            return Err("policy_denied");
        }
        data.insert(op.key.clone(), op.value.clone());
        Ok(json!({"verified":true, "executed":true, "data":data}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant() -> Grant {
        serde_json::from_value(json!({
            "service":"demo", "port":8001, "collection":"items",
            "key":"sku", "value":"SKU-001", "fields":{"units":"uint"},
            "token":"ab".repeat(32)
        }))
        .unwrap()
    }

    #[test]
    fn order_policy_requires_scoped_and_releasable_grants() {
        let mut g = grant();
        assert!(policy::check_scope(&g, false).is_ok());
        assert!(policy::check_scope(&g, true).is_err());
        g.tenant_id = Some(7);
        assert!(policy::check_scope(&g, false).is_err());
        assert!(policy::check_scope(&g, true).is_err());
        g.collection = "orders".into();
        g.key = "order_id".into();
        g.value = json!(1001);
        g.fields = BTreeMap::from([("item_count".into(), Field::Uint)]);
        assert!(policy::check_scope(&g, true).is_ok());
        g.fields.insert("national_id".into(), Field::Uint);
        assert!(policy::check_scope(&g, true).is_err());
        g.fields.remove("national_id");
        g.fields
            .insert("status".into(), Field::Enum(vec!["secret".into()]));
        assert!(policy::check_scope(&g, true).is_err());
        g.fields.remove("status");
        for id in [None, Some(0), Some(-1)] {
            g.tenant_id = id;
            assert!(policy::check_scope(&g, true).is_err());
        }
    }

    #[test]
    fn host_inputs_are_single_segments_and_keep_management_separate() {
        let mut g = grant();
        assert!(g.valid(9000));
        assert!(!g.valid(8001));
        for bad in ["", "..", "../other", "%2e%2e", "a/b", "a?b", "a#b"] {
            g.value = json!(bad);
            assert!(!g.valid(9000));
        }
        g.value = json!(1001);
        g.collection = "items/other".into();
        assert!(!g.valid(9000));
    }

    #[tokio::test]
    async fn old_plan_cannot_dispatch_after_replacement() {
        let registry = Registry::default();
        let g = grant();
        let manifest = || {
            Manifest::parse(
                br#"{
            "name":"demo.units", "effect":"read",
            "input":{"sku":{"type":"string","maxLength":32}},
            "executor":{"type":"http","method":"GET","service":"demo","path":"/items/{sku}"},
            "output":{"fields":["sku","units"]}
        }"#,
            )
            .unwrap()
        };
        registry.register(&g, manifest()).unwrap();
        let request = serde_json::from_value(json!({"op":"demo.units","sku":"SKU-001"})).unwrap();
        let plan = registry.verify(request).unwrap();
        assert!(registry.unregister(&g, "demo.units"));
        registry.register(&g, manifest()).unwrap();
        assert_eq!(registry.execute(plan).await, Err("operation_denied"));
    }
}
