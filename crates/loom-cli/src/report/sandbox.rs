//! Host-side transport. One fresh container per verified invocation. The
//! worker cannot request a second slice or specify where a result goes.
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use loom_ir_core::l2_core::L2CoreProgram;
use loom_sensor::{Status, SIZE};

use super::Check;

const DEADLINE: Duration = Duration::from_secs(5);
const IMAGE: &str = "loom-sensor:local";

pub(super) fn evaluate(program: &L2CoreProgram, data: &[u8; SIZE]) -> Check<Status> {
    let frame = loom_sensor::request(program, data)?;
    loom_sensor::response(&run(IMAGE, frame)?)
}

fn run(image: &str, frame: Vec<u8>) -> Check<Vec<u8>> {
    let dir = tempfile::tempdir().map_err(|_| "sandbox_setup")?;
    let cid = dir.path().join("cid");
    let mut cmd = Command::new("docker");
    cmd.args([
        "run",
        "--rm",
        "--pull=never",
        "-i",
        "--network=none",
        "--ipc=none",
        "--cap-drop=ALL",
        "--user=65532:65532",
        "--read-only",
        "--security-opt=no-new-privileges=true",
        "--log-driver=none",
        "--memory=128m",
        "--memory-swap=128m",
        "--pids-limit=16",
        "--cpus=0.5",
        "--ulimit=core=0",
        "--cidfile",
    ])
    .arg(&cid);
    // Docker's client can otherwise inject proxy credentials from config.json.
    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "FTP_PROXY",
    ] {
        cmd.arg("-e")
            .arg(format!("{var}="))
            .arg("-e")
            .arg(format!("{}=", var.to_ascii_lowercase()));
    }
    cmd.arg(image);
    let result = exchange(&mut cmd, frame, DEADLINE);
    if result.is_err() {
        // Terminating the local Docker client alone may leave its container alive.
        if let Ok(id) = std::fs::read_to_string(cid) {
            let id = id.trim();
            if id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()) {
                let mut cleanup = Command::new("docker");
                cleanup
                    .args(["rm", "-f", id])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Ok(mut child) = cleanup.spawn() {
                    let _ = wait(&mut child, Instant::now() + Duration::from_secs(2));
                }
            }
        }
    }
    result
}

fn wait(child: &mut Child, deadline: Instant) -> Check<()> {
    let error = loop {
        match child.try_wait() {
            Ok(Some(exit)) => {
                return if exit.success() {
                    Ok(())
                } else {
                    Err("sandbox_exit")
                }
            }
            Err(_) => break "sandbox_io",
            Ok(None) if Instant::now() >= deadline => break "sandbox_timeout",
            Ok(None) => thread::sleep(Duration::from_millis(5)),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error)
}

fn exchange(cmd: &mut Command, frame: Vec<u8>, limit: Duration) -> Check<Vec<u8>> {
    let deadline = Instant::now() + limit;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "sandbox_spawn")?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    // Keep the deadline effective even if the other end stops reading or writing.
    thread::spawn(move || {
        let mut reply = Vec::new();
        let sent = input.write_all(&frame);
        drop(input);
        // A second byte suffices to reject a duplicate, oversized or trailing reply.
        let received = output.take(2).read_to_end(&mut reply);
        let _ = tx.send(sent.and(received).map(|_| reply));
    });
    wait(&mut child, deadline)?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "sandbox_timeout")?
        .map_err(|_| "sandbox_io")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Docker and sandbox/build.sh --probe"]
    fn docker_isolation() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"host-only").unwrap();
        let input = format!(
            "{}\n{}",
            file.path().display(),
            listener.local_addr().unwrap()
        );
        assert_eq!(
            run("loom-sensor-probe:local", input.into_bytes()).unwrap(),
            b"P"
        );
        assert_eq!(std::fs::read(file.path()).unwrap(), b"host-only");
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(run(IMAGE, vec![0; 8]), Err("sandbox_exit"));
    }

    #[cfg(unix)]
    #[test]
    fn fail_closed_transport() {
        let simulate = |script: &str, limit| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            exchange(&mut cmd, vec![], limit).and_then(|reply| loom_sensor::response(&reply))
        };
        assert_eq!(simulate("printf A", DEADLINE), Ok(Status::Alert));
        assert_eq!(simulate("printf AA", DEADLINE), Err("sandbox_protocol"));
        assert_eq!(simulate("printf A; exit 1", DEADLINE), Err("sandbox_exit"));
        assert_eq!(
            simulate("exec sleep 3", Duration::from_millis(50)),
            Err("sandbox_timeout")
        );
    }
}
