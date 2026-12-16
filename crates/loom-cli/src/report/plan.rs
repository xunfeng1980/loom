//! One closed workflow. The plan can name resources but cannot supply a data
//! path, a URL, HTTP headers, or a body template.
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use loom_ir_core::full_verifier::verify_l2_core;
use loom_ir_core::l2_core::{Capability, L2CoreProgram, L2DataType};
use reqwest::Url;
use serde::{de::IgnoredAny, Deserialize};

use super::{regular_file, Check, Status, SIZE};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
enum Step {
    #[serde(rename = "file.read")]
    Read {
        id: String,
        resource: String,
        offset: u64,
        length: u64,
    },
    #[serde(rename = "ir.execute")]
    Compute {
        id: String,
        program: String,
        input: String,
    },
    #[serde(rename = "http.post")]
    Post {
        id: String,
        target: String,
        body: Binding,
    },
}

#[derive(Deserialize)]
struct Binding {
    status: String,
    #[serde(flatten)]
    other: BTreeMap<String, IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    files: BTreeMap<String, FileGrant>,
    network: BTreeMap<String, Endpoint>,
    compute: Budget,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileGrant {
    path: PathBuf,
    access: String,
    offset: u64,
    length: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    url: String,
    method: String,
    max_requests: u64,
    allow_redirect: bool,
    body: AllowedBody,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowedBody {
    status: Vec<Status>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Budget {
    max_steps: u64,
    max_rows: u64,
}

/// Execution uses the parsed, verified program and the host's resolved
/// resources. It never re-opens the plan, policy or IR.
pub(super) struct Verified {
    pub(super) program: L2CoreProgram,
    pub(super) path: PathBuf,
    pub(super) offset: u64,
    pub(super) url: Url,
    pub(super) allowed: Vec<Status>,
}

fn control_file(path: &Path) -> Check<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    regular_file(path)
        .map_err(|_| "control_file")?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "control_file")?;
    if bytes.len() as u64 > LIMIT {
        return Err("control_size");
    }
    Ok(bytes)
}

pub(super) fn verify(plan_path: &Path, policy_path: &Path) -> Check<Verified> {
    let policy: Policy =
        serde_json::from_slice(&control_file(policy_path)?).map_err(|_| "invalid_policy")?;
    let plan: Plan =
        serde_json::from_slice(&control_file(plan_path)?).map_err(|_| "invalid_plan")?;
    if plan
        .steps
        .iter()
        .filter(|s| matches!(s, Step::Post { .. }))
        .count()
        > 1
    {
        return Err("request_budget");
    }
    let [Step::Read {
        id: first,
        resource,
        offset,
        length,
    }, Step::Compute {
        id: second,
        program,
        input,
    }, Step::Post {
        id: third,
        target,
        body,
    }] = plan.steps.as_slice()
    else {
        return Err("step_order");
    };
    if [first, second, third].iter().any(|s| s.is_empty())
        || first == second
        || first == third
        || second == third
        || first != input
    {
        return Err("step_binding");
    }
    if !body.other.is_empty() || body.status != format!("${second}.status") {
        return Err("report_body");
    }
    let file = policy.files.get(resource).ok_or("file_resource")?;
    if file.access != "read"
        || *offset != file.offset
        || *length != SIZE as u64
        || *length > file.length
        || offset.checked_add(*length).is_none()
    {
        return Err("file_range");
    }
    let endpoint = policy.network.get(target).ok_or("report_target")?;
    if endpoint.max_requests == 0 {
        return Err("request_budget");
    }
    let url = Url::parse(&endpoint.url).map_err(|_| "report_target")?;
    if endpoint.method != "POST"
        || endpoint.allow_redirect
        || endpoint.body.status.is_empty()
        || url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("report_target");
    }

    // Only sibling RON documents in the staged plan directory are programs.
    let name = Path::new(program);
    if name.file_name() != Some(name.as_os_str()) || name.extension().is_none_or(|e| e != "ron") {
        return Err("program_path");
    }
    let ir = control_file(&plan_path.with_file_name(name))?;
    let program: L2CoreProgram = ron::de::from_bytes(&ir).map_err(|_| "invalid_ir")?;
    check_program(&program, &policy.compute)?;
    Ok(Verified {
        program,
        path: policy_path.with_file_name(&file.path),
        offset: *offset,
        url,
        allowed: endpoint.body.status.clone(),
    })
}

fn check_program(program: &L2CoreProgram, budget: &Budget) -> Check<()> {
    let b = &program.resource_budget;
    if b.max_steps > budget.max_steps
        || b.max_rows > budget.max_rows
        || b.max_rows != 1
        || b.max_builder_events != 1
        || b.max_scratch_bytes != 0
        || b.max_input_bytes_read > SIZE as u64
    {
        return Err("compute_budget");
    }
    crate::execute::authorize(program, SIZE).map_err(|_| "ir_capability")?;
    let [Capability::InputSlice(s), Capability::OutputBuilder(out)] =
        program.capabilities.as_slice()
    else {
        return Err("ir_capability");
    };
    if s.id != "sensor"
        || s.offset != 0
        || s.length != SIZE as u64
        || out.id != "status"
        || out.arrow_type != L2DataType::Utf8
        || out.nullable
        || out.max_events != 1
    {
        return Err("ir_capability");
    }
    if let Some(error) = verify_l2_core(program).first_error() {
        return Err(error.code.as_str());
    }
    Ok(())
}
