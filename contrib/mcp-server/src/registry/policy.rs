//! A single trusted stdio session owns a single, fail-closed transition worker.
//! The plan decides when to spend a permit and which approved fields to release.
use super::{Error, Field, Grant, Operation};
use serde::Deserialize;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

const UNAVAILABLE: &str = "policy_unavailable";
const DENIED: &str = "policy_denied";
const DISPATCH: i64 = 1;
const RELEASE: i64 = 2;

// A policy may narrow this envelope. A scoped grant must never fall through
// to the ordinary registry, even if the launcher omits both policy options.
pub(super) fn check_scope(grant: &Grant, enabled: bool) -> Result<(), &'static str> {
    if !enabled && grant.tenant_id.is_none() {
        return Ok(());
    }
    if enabled
        && grant.tenant_id.is_some_and(|id| id > 0)
        && grant.collection == "orders"
        && grant.key == "order_id"
        && grant.value.as_u64().is_some_and(|id| id > 0)
        && grant
            .fields
            .iter()
            .all(|(key, field)| match (key.as_str(), field) {
                ("status", Field::Enum(options)) => {
                    !options.is_empty()
                        && options.iter().all(|s| {
                            matches!(s.as_str(), "pending" | "paid" | "shipped" | "cancelled")
                        })
                }
                ("item_count", Field::Uint) => true,
                _ => false,
            })
    {
        return Ok(());
    }
    Err("order policy requires scoped order grants with approved fields")
}

pub(super) fn permits(mask: u8, key: &str) -> bool {
    match key {
        "status" => mask & 1 != 0,
        "item_count" => mask & 2 != 0,
        _ => false,
    }
}

pub(super) struct Policy {
    pub(super) tenant: i64,
    worker: Mutex<Option<Worker>>,
}

struct Worker {
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    used: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    state: [u64; 1],
    action: i64,
    args: [u8; 1],
}

#[derive(Debug, PartialEq)]
enum Decision {
    Deny,
    Dispatch,
    Release(u8),
}

impl Reply {
    fn validate(&self, phase: i64, used: u64) -> Option<Decision> {
        match (phase, self.action, self.args[0], self.state[0]) {
            (_, 0, 0, n) if n == used => Some(Decision::Deny),
            (DISPATCH, DISPATCH, 0, n) if n == used + 1 => Some(Decision::Dispatch),
            (RELEASE, RELEASE, mask @ 1..=3, n) if n == used => Some(Decision::Release(mask)),
            _ => None,
        }
    }
}

impl Worker {
    async fn step(&mut self, event: [i64; 5]) -> Option<Decision> {
        let mut request = serde_json::to_vec(&event).ok()?;
        request.push(b'\n');
        self.input.write_all(&request).await.ok()?;
        let mut line = Vec::new();
        (&mut self.output)
            .take(513)
            .read_until(b'\n', &mut line)
            .await
            .ok()?;
        if line.len() > 512 || !line.ends_with(b"\n") {
            return None;
        }
        let reply: Reply = serde_json::from_slice(&line).ok()?;
        let decision = reply.validate(event[0], self.used)?;
        self.used = reply.state[0];
        Some(decision)
    }
}

impl Policy {
    pub(super) async fn start(path: PathBuf, tenant: i64) -> Result<Self, Error> {
        let path = path.canonicalize()?;
        if !path.is_file() || path.metadata()?.len() > 65536 {
            return Err("expected a regular transition plan of at most 64 KiB".into());
        }
        let executable = std::env::current_exe()?
            .with_file_name(format!("loom-runtime{}", std::env::consts::EXE_SUFFIX));
        let mut child = Command::new(executable)
            .env_clear()
            .arg("transition")
            .arg(path)
            .args([
                "--state",
                "[0]",
                "--allow-actions",
                "[0,1,2]",
                "--max-events",
                "1024",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let worker = Worker {
            input: child.stdin.take().ok_or(UNAVAILABLE)?,
            output: BufReader::new(child.stdout.take().ok_or(UNAVAILABLE)?),
            _child: child,
            used: 0,
        };
        let policy = Self {
            tenant,
            worker: Mutex::new(Some(worker)),
        };
        // Validate the plan and the shape of the deny response before listening.
        policy.decide([0; 5]).await?;
        Ok(policy)
    }

    async fn decide(&self, event: [i64; 5]) -> Result<Decision, &'static str> {
        let mut slot = self.worker.lock().await;
        // Taking ownership also handles cancellation. Never reuse an ambiguous
        // reply or restart with a fresh quota after an incomplete exchange.
        let mut worker = slot.take().ok_or(UNAVAILABLE)?;
        let decision = timeout(Duration::from_secs(3), worker.step(event))
            .await
            .ok()
            .flatten()
            .ok_or(UNAVAILABLE)?;
        *slot = Some(worker);
        Ok(decision)
    }

    pub(super) async fn dispatch(&self, op: &Operation) -> Result<(), &'static str> {
        let tenant = op.tenant_id.ok_or(DENIED)?;
        if self.decide([DISPATCH, self.tenant, tenant, 0, 1]).await? != Decision::Dispatch {
            return Err(DENIED);
        }
        Ok(())
    }

    pub(super) async fn release(
        &self,
        op: &Operation,
        reply: i64,
        active: bool,
    ) -> Result<u8, &'static str> {
        let tenant = op.tenant_id.ok_or(DENIED)?;
        let decision = self
            .decide([RELEASE, self.tenant, tenant, reply, active.into()])
            .await?;
        match decision {
            Decision::Release(mask) if active && reply == tenant => Ok(mask),
            _ => Err(DENIED),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_phase_confusion_and_malformed_accounting() {
        let validate = |phase, action, mask, n| {
            Reply {
                action,
                args: [mask],
                state: [n],
            }
            .validate(phase, 4)
        };
        assert_eq!(validate(DISPATCH, DISPATCH, 0, 5), Some(Decision::Dispatch));
        assert_eq!(validate(RELEASE, RELEASE, 2, 4), Some(Decision::Release(2)));
        assert_eq!(validate(RELEASE, 0, 0, 4), Some(Decision::Deny));
        for (phase, action, mask, n) in [
            (0, DISPATCH, 0, 5),
            (DISPATCH, RELEASE, 1, 4),
            (RELEASE, DISPATCH, 0, 5),
            (DISPATCH, DISPATCH, 0, 4),
            (DISPATCH, DISPATCH, 1, 5),
            (DISPATCH, 0, 0, 0),
            (RELEASE, RELEASE, 0, 4),
            (RELEASE, RELEASE, 4, 4),
            (RELEASE, RELEASE, 1, 5),
            (RELEASE, 0, 1, 4),
        ] {
            assert_eq!(validate(phase, action, mask, n), None);
        }
        assert!(permits(1, "status") && !permits(1, "item_count"));
        assert!(permits(2, "item_count") && !permits(2, "status"));
        assert!(!permits(3, "national_id"));
    }
}
