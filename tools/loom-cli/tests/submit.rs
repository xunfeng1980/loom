use std::process::Command;

const CLI: &str = env!("CARGO_BIN_EXE_loom");
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn submit_rejects_nonlocal_urls_path_ids_and_policy_overrides() {
    for (url, id, flags) in [
        ("http://192.0.2.1:8080", "ok", vec![]),
        ("http://127.0.0.1:8080@localhost", "ok", vec![]),
        ("http://127.0.0.1:8080", "../etc", vec![]),
        (
            "http://127.0.0.1:8080",
            "ok",
            vec!["--input", "/tmp/example"],
        ),
        ("http://127.0.0.1:8080", "ok", vec!["--max-steps", "9"]),
    ] {
        let output = Command::new(CLI)
            .args(["submit", "missing", "--endpoint", url, "--dataset", id])
            .args(flags)
            .env("LOOM_NODE_TOKEN", TOKEN)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("loom submit"));
    }
}

#[cfg(all(unix, feature = "jit"))]
mod integration {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::path::Path;
    use std::process::{Child, Output, Stdio};

    const PAIR: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/int32-pair.substrait"
    );
    const SAMPLE: &[u8] =
        include_bytes!("../../../assets/program-distribution/kaitai/variable.bin");

    struct Node {
        process: Child,
        endpoint: String,
    }

    impl Drop for Node {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    impl Node {
        fn start(dir: &Path, overrides: Value) -> Self {
            let mut config = json!({
                "listen":"127.0.0.1:0",
                "runtime":std::env::var("LOOM_RUNTIME").unwrap_or_else(|_| CLI.into()),
                "datasets":[
                    {"id":"pair","path":dir.join("numbers"),"max_input_bytes":8},
                    {"id":"sensor","path":dir.join("samples"),"max_input_bytes":SAMPLE.len(),
                     "stream":{"chunk_bytes":1,"max_record_bytes":35}},
                    {"id":"too_small","path":dir.join("samples"),"max_input_bytes":SAMPLE.len()-1,
                     "stream":{"chunk_bytes":1,"max_record_bytes":35}}
                ],
                "timeout_ms":10000, "max_steps":1000000, "max_cells":1000,
                "max_bytes":1048576, "max_response_bytes":1048576
            });
            for (key, value) in overrides.as_object().unwrap() {
                config[key] = value.clone();
            }
            let file = dir.join("node.json");
            fs::write(&file, config.to_string()).unwrap();
            let mut process = Command::new(Path::new(CLI).with_file_name("loom-compute-node"))
                .arg("--config")
                .arg(file)
                .arg("--legacy-all-datasets")
                .env("LOOM_NODE_TOKEN", TOKEN)
                .stdout(Stdio::piped())
                .spawn()
                .expect("build loom-compute-node first");
            let mut endpoint = String::new();
            BufReader::new(process.stdout.take().unwrap())
                .read_line(&mut endpoint)
                .unwrap();
            let node = Self {
                process,
                endpoint: endpoint.trim().to_owned(),
            };
            assert!(node.endpoint.starts_with("http://127.0.0.1:"));
            node
        }

        fn submit(&self, file: impl AsRef<Path>, dataset: &str, token: &str) -> Output {
            Command::new(CLI)
                .arg("submit")
                .arg(file.as_ref())
                .args(["--endpoint", &self.endpoint, "--dataset", dataset])
                .env("LOOM_NODE_TOKEN", token)
                .output()
                .unwrap()
        }

        fn check_framing(&self, framing: &str, status: &str) {
            let addr = self.endpoint.strip_prefix("http://").unwrap();
            let mut stream = TcpStream::connect(addr).unwrap();
            write!(stream, "POST /v1/datasets/pair/execute HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/x-protobuf\r\n{framing}\r\n\r\n").unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
            assert!(response.ends_with("\r\n\r\n"));
        }
    }

    fn denied(out: Output, status: &str) {
        assert!(!out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(status), "{stderr}");
        assert!(!stderr.contains(TOKEN));
    }

    fn rows(out: Output) -> Value {
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["rows"].clone()
    }

    #[test]
    #[ignore = "requires sibling loom-compute-node executable"]
    fn authenticated_jit_rebinds_and_enforces_host_policy() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let numbers = dir.join("numbers");
        let program = dir.join("aggregate.substrait");
        fs::write(&numbers, [42_i32, -7].map(i32::to_le_bytes).concat()).unwrap();
        fs::write(dir.join("samples"), SAMPLE).unwrap();
        let bytes = loom_sql::distribution::compile_with_schema(
            "SELECT count(*), sum(temperature) FROM sensor WHERE temperature >= 20",
            include_str!("../../../assets/program-distribution/kaitai/variable.ksy"),
        )
        .unwrap();
        fs::write(&program, bytes).unwrap();
        let node = Node::start(dir, json!({}));
        denied(node.submit(PAIR, "pair", &"x".repeat(32)), "401");
        denied(node.submit(PAIR, "unknown", TOKEN), "403");
        node.check_framing("Content-Length: 65537", "413");
        node.check_framing("Content-Length: 1\r\nContent-Length: 2", "400");
        node.check_framing("Content-Length: 1\r\nTransfer-Encoding: chunked", "400");
        denied(node.submit(&numbers, "pair", TOKEN), "422");
        denied(
            node.submit(
                Path::new(PAIR).with_file_name("quickstart.substrait"),
                "pair",
                TOKEN,
            ),
            "422",
        );
        denied(node.submit(PAIR, "sensor", TOKEN), "422");
        denied(node.submit(&program, "too_small", TOKEN), "422");
        assert_eq!(
            rows(node.submit(&program, "sensor", TOKEN)),
            json!([[3, 201]])
        );
        assert_eq!(rows(node.submit(PAIR, "pair", TOKEN)), json!([[42], [-7]]));
        fs::write(&numbers, [0; 9]).unwrap();
        denied(node.submit(PAIR, "pair", TOKEN), "422");
        fs::write(&numbers, 9_i32.to_le_bytes()).unwrap();
        assert_eq!(rows(node.submit(PAIR, "pair", TOKEN)), json!([[9]]));
    }

    #[test]
    #[ignore = "requires sibling loom-compute-node executable"]
    fn worker_failures_publish_no_partial_rows() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("numbers"), [0; 8]).unwrap();
        for limits in [
            json!({"max_steps":1}),
            json!({"max_cells":1}),
            json!({"max_bytes":1}),
            json!({"max_response_bytes":4}),
        ] {
            denied(Node::start(dir, limits).submit(PAIR, "pair", TOKEN), "422");
        }
        // Opening a path should reject special files promptly. In particular
        // a FIFO without a writer must not occupy the worker until timeout.
        let fifo = dir.join("blocked");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let node = Node::start(
            dir,
            json!({
                "timeout_ms":500,
                "datasets":[
                    {"id":"blocked","path":fifo,"max_input_bytes":8},
                    {"id":"pair","path":dir.join("numbers"),"max_input_bytes":8}
                ]
            }),
        );
        // Neither an incompatible plan nor a valid plan can read this FIFO.
        denied(
            node.submit(
                Path::new(PAIR).with_file_name("quickstart.substrait"),
                "blocked",
                TOKEN,
            ),
            "422",
        );
        denied(node.submit(PAIR, "blocked", TOKEN), "422");
        assert_eq!(rows(node.submit(PAIR, "pair", TOKEN)), json!([[0], [0]]));

        // Exercise the timeout separately, with an actual partial response.
        // exec keeps the sleeper in the supervised process, without orphans.
        use std::os::unix::fs::PermissionsExt;
        let delayed = dir.join("delayed-runtime");
        fs::write(
            &delayed,
            b"#!/bin/sh\nprintf '{\"rows\":[[1]]'\nexec /bin/sleep 5\n",
        )
        .unwrap();
        fs::set_permissions(&delayed, fs::Permissions::from_mode(0o700)).unwrap();
        let slow = Node::start(dir, json!({"timeout_ms":500, "runtime":delayed}));
        denied(slow.submit(PAIR, "pair", TOKEN), "504");
    }
}
