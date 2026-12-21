//! Standalone JSON Lines host. The caller owns any side effect of a granted action.
use crate::{host_policy, read_plan};
use loom_runtime::{RunLimits, TransitionProgram, MAX_TRANSITION_EVENTS};
use std::collections::HashSet;
use std::io::{self, BufRead, Read, Write};

pub const TRANSITION_USAGE: &str = "loom-runtime transition PLAN --state '[0]' --allow-actions '[0,1]' --max-events N [--until-action ID] [--max-steps N] [--max-input-bytes N] [--max-cells N] [--max-bytes N] [--max-scratch-bytes N] [--allow-capabilities CSV] [--allow-functions CSV]\n  stdin: one integer array per line (4096 bytes including newline). stdout: state, action and args per accepted event.";
const MAX_LINE: usize = 4096;

pub(super) fn words(input: &[u8]) -> Result<Vec<i64>, String> {
    if input.len() > MAX_LINE {
        return Err(format!("integer array exceeds {MAX_LINE} bytes"));
    }
    serde_json::from_slice(input).map_err(|e| format!("expected an array of integers: {e}"))
}

fn read_event(input: &mut impl BufRead, line: &mut Vec<u8>) -> Result<Option<Vec<i64>>, String> {
    line.clear();
    let n = input
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', line)
        .map_err(|e| format!("read event: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    words(line).map(Some)
}

pub fn transition(args: Vec<String>) -> Result<(), String> {
    let Some((path, options)) = args.split_first() else {
        return Err(TRANSITION_USAGE.into());
    };
    if matches!(path.as_str(), "-h" | "--help") && options.is_empty() {
        println!("{TRANSITION_USAGE}");
        return Ok(());
    }
    if path.starts_with('-') {
        return Err(TRANSITION_USAGE.into());
    }
    let (mut state, mut actions, mut events) = (None, None, None);
    let mut seen = HashSet::new();
    let mut limits = RunLimits::default();
    let mut capabilities = "arithmetic,compare,boolean";
    let mut functions = None;
    let mut until = None;
    for pair in options.chunks(2) {
        let [flag, value] = pair else {
            return Err(TRANSITION_USAGE.into());
        };
        if !seen.insert(flag) {
            return Err(format!("duplicate option {flag}"));
        }
        match flag.as_str() {
            "--state" => state = Some(words(value.as_bytes())?),
            "--allow-actions" => actions = Some(words(value.as_bytes())?),
            "--max-events" => {
                let n = value.parse::<usize>().map_err(|_| TRANSITION_USAGE)?;
                if !(1..=MAX_TRANSITION_EVENTS).contains(&n) {
                    return Err(format!(
                        "--max-events must be in 1..={MAX_TRANSITION_EVENTS}"
                    ));
                }
                events = Some(n)
            }
            "--until-action" => until = Some(value.parse::<i64>().map_err(|_| TRANSITION_USAGE)?),
            "--max-steps" => limits.max_steps = value.parse().map_err(|_| TRANSITION_USAGE)?,
            "--max-input-bytes" => {
                limits.max_input_bytes = value.parse().map_err(|_| TRANSITION_USAGE)?
            }
            "--max-cells" => {
                limits.max_output_cells = value.parse().map_err(|_| TRANSITION_USAGE)?
            }
            "--max-bytes" => {
                limits.max_output_bytes = value.parse().map_err(|_| TRANSITION_USAGE)?
            }
            "--max-scratch-bytes" => {
                limits.max_scratch_bytes = value.parse().map_err(|_| TRANSITION_USAGE)?
            }
            "--allow-capabilities" => capabilities = value,
            "--allow-functions" => functions = Some(value.as_str()),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    let state = state.ok_or("missing --state")?;
    let actions = actions.ok_or("missing --allow-actions")?;
    let events = events.ok_or("missing --max-events")?;
    if until.is_some_and(|id| !actions.contains(&id)) {
        return Err("stop action requires a host grant".into());
    }
    let policy = host_policy(Some(capabilities), functions)?;
    let mut session = TransitionProgram::load_authorized(&read_plan(path)?, &policy)
        .and_then(|program| program.start(&state, limits, events))
        .map_err(|e| e.to_string())?;

    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    while let Some(event) = read_event(&mut input, &mut line)? {
        let results = match until {
            Some(id) => session.repeat_until(&event, id, &policy, &actions),
            None => session.fold(&[&event], &policy, &actions),
        }
        .map_err(|e| e.to_string())?;
        for result in results {
            let row = serde_json::json!({
                "state": result.state, "action": result.action, "args": result.args,
            });
            writeln!(output, "{row}")
                .and_then(|()| output.flush())
                .map_err(|e| format!("write transition: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_reader_stops_at_newline_eof_or_the_byte_limit() {
        let mut line = Vec::new();
        let mut input = &b"[1,-2]\r\n[3]"[..];
        assert_eq!(
            read_event(&mut input, &mut line).unwrap(),
            Some(vec![1, -2])
        );
        assert_eq!(read_event(&mut input, &mut line).unwrap(), Some(vec![3]));
        assert_eq!(read_event(&mut input, &mut line).unwrap(), None);

        let large = vec![b' '; MAX_LINE * 2];
        let mut input = large.as_slice();
        assert!(read_event(&mut input, &mut line)
            .unwrap_err()
            .contains("exceeds"));
        assert_eq!(line.len(), MAX_LINE + 1);
        assert_eq!(input.len(), MAX_LINE - 1);
        for invalid in ["\n", "[null]", "[1.0]", "[9223372036854775808]", "[1][2]"] {
            assert!(read_event(&mut invalid.as_bytes(), &mut line).is_err());
        }
    }

    #[test]
    fn malformed_options_fail_before_plan_access() {
        for (flags, expected) in [
            ("--state [0] --max-events 1", "missing --allow-actions"),
            ("--state [0] --allow-actions [1]", "missing --max-events"),
            ("--max-events 1 --allow-actions [1]", "missing --state"),
            (
                "--allow-actions [1] --allow-actions [2]",
                "duplicate option",
            ),
            ("--other 1", "unknown"),
            ("--state [true]", "array of integers"),
            ("--max-events 0", "--max-events must"),
            ("--max-events 65537", "--max-events must"),
            ("--max-steps -1", "loom-runtime transition"),
        ] {
            let args = std::iter::once("unused.substrait")
                .chain(flags.split_whitespace())
                .map(str::to_owned)
                .collect();
            assert!(transition(args).unwrap_err().contains(expected));
        }
    }
}
