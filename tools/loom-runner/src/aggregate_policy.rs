use std::path::Path;

use loom_runtime::{HostPolicy, Program};
use serde::Deserialize;

const MAX_POLICY_BYTES: usize = 64 * 1024;
const INVALID: &str = "bind_input/policy_denied: invalid aggregate policy or trusted plan";
pub(super) const UNSUPPORTED: &str =
    "bind_input/policy_denied: aggregate policy requires an external RecordInput plan";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    trusted_plan: String,
    allow_columns: Vec<String>,
    allow_aggregates: Vec<String>,
    max_output_rows: u64,
}

fn parse(bytes: &[u8]) -> Result<Config, &'static str> {
    // Derived struct decoding also accepts positional arrays. Require named fields.
    if bytes.len() > MAX_POLICY_BYTES || !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(INVALID);
    }
    let config: Config = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    if config.max_output_rows != 1
        || config.trusted_plan.trim().is_empty()
        || config.trusted_plan.len() > 4096
    {
        return Err(INVALID);
    }
    Ok(config)
}

pub(super) fn load(path: &str, policy: HostPolicy) -> Result<HostPolicy, String> {
    let bytes = super::read_bounded_file(path, MAX_POLICY_BYTES, "policy").map_err(|_| INVALID)?;
    let config = parse(&bytes)?;
    let parent = Path::new(path).parent().ok_or(INVALID)?;
    let trusted = parent.join(config.trusted_plan);
    let bytes = super::read_plan(trusted.to_str().ok_or(INVALID)?).map_err(|_| INVALID)?;
    let program = Program::load(&bytes).map_err(|_| INVALID)?;
    let columns = config
        .allow_columns
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let aggregates = config
        .allow_aggregates
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    policy
        .with_aggregate_policy(&program, &columns, &aggregates)
        .map_err(|_| INVALID.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_plan;

    const VALID: &str = r#"{
        "trusted_plan": "sensor.substrait",
        "allow_columns": ["reading"],
        "allow_aggregates": ["count","sum","avg"],
        "max_output_rows": 1
    }"#;

    #[test]
    fn requires_one_strict_bounded_object() {
        assert!(parse(VALID.as_bytes()).is_ok());
        for invalid in [
            r#"["sensor.substrait",["reading"],["sum"],1]"#.to_owned(),
            VALID.replace("\"allow_columns\": [\"reading\"],", ""),
            VALID.replace("sensor.substrait", ""),
            VALID.replace("sensor.substrait", &"x".repeat(4097)),
            VALID.replace("1", "0"),
            VALID.replace("1", "2"),
            VALID.replace("1", "1.0"),
            VALID.replace("1", "1, \"extra\": true"),
            VALID.replace("1", "1, \"max_output_rows\": 1"),
            format!("{VALID} {VALID}"),
            format!("{VALID}{}", " ".repeat(MAX_POLICY_BYTES)),
        ] {
            assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn invalid_config_is_denied_before_input_access() {
        let plan = include_bytes!("../../../conformance/v1/plans/packets.substrait");
        for verify in [false, true] {
            for stream in [false, true] {
                let mut args = ["--input", "/missing", "--aggregate-policy", "Cargo.toml"]
                    .map(String::from)
                    .to_vec();
                if stream {
                    args.push("--stream".into());
                }
                let err = run_plan(plan, &args, verify).unwrap_err();
                assert!(err.starts_with("bind_input/policy_denied"), "{err}");
            }
        }
    }

    #[test]
    fn alternate_routes_cannot_ignore_policy() {
        let args = ["--aggregate-policy", "missing"].map(String::from);
        let file = include_bytes!("../../../assets/foozip/foozip.substrait");
        for verify in [false, true] {
            assert_eq!(run_plan(file, &args, verify).unwrap_err(), UNSUPPORTED);
            #[cfg(feature = "jit")]
            for plan in [crate::tcp::PLAN, &loom_runtime::QwenProgram::encode()] {
                assert_eq!(run_plan(plan, &args, verify).unwrap_err(), UNSUPPORTED);
            }
        }
    }
}
