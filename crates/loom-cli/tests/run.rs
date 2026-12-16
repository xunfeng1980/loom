use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};

const STATUS: &str = include_str!("../../../assets/http-status.ron");
const PAIR: &str = include_str!("../../../assets/int32-pair.ron");

fn loom() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom"));
    cmd.env("PATH", "");
    cmd
}

fn run(program: &str, args: &[&str], input: &[u8]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("case.ron"), program).unwrap();
    let mut child = loom()
        .current_dir(dir.path())
        .args(["run", "case.ron"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn reject(output: Output, message: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{output:?}"
    );
}

#[test]
fn status_from_stdin_and_in_bounds_semantic_error() {
    let args = ["--allow-bytes", "12"];
    let input = b"HTTP/1.1 200 OK\r\n";
    let output = run(STATUS, &args, input);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"{\"status_code\":\"200\"}\n");
    assert!(output.stderr.is_empty());

    let wrong = STATUS.replace("UInt64(9)", "UInt64(0)");
    let output = run(&wrong, &args, input);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"{\"status_code\":\"HTT\"}\n");
}

#[test]
fn binary_file_uses_slice_relative_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let padded = STATUS.replace("offset: 0", "offset: 2");
    fs::write(path.join("status.ron"), padded).unwrap();
    fs::write(path.join("input"), b"__HTTP/1.1 404 Not Found").unwrap();
    let result = loom()
        .current_dir(path)
        .args(["convert", "status.ron", "status.substrait"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let execute = |grant: &str| {
        loom()
            .current_dir(path)
            .args([
                "run",
                "status.substrait",
                "--input",
                "input",
                "--allow-bytes",
                grant,
            ])
            .output()
            .unwrap()
    };
    reject(execute("12"), "host denied");
    let output = execute("14");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"{\"status_code\":\"404\"}\n");
}

#[test]
fn verify_and_authorize_before_opening_data() {
    let args = ["--allow-bytes", "12", "--input", "missing"];
    let overrun = STATUS.replace("UInt64(9)", "UInt64(10)");
    reject(run(&overrun, &args, b""), "MissingInputCapability");

    let widened = overrun
        .replace("length: 12", "length: 13")
        .replace("max_input_bytes_read: 12", "max_input_bytes_read: 13");
    reject(run(&widened, &args, b""), "host denied");
    let overflow = STATUS.replace("offset: 0", "offset: 18446744073709551615");
    reject(run(&overflow, &args, b""), "host denied");
    let unsupported = STATUS.replace("required_features: []", "required_features: [\"future\"]");
    reject(
        run(&unsupported, &args, b""),
        "unsupported required feature",
    );
    reject(run(STATUS, &args, b""), "open missing");
}

#[test]
fn invalid_inputs_never_emit_rows() {
    let args = ["--allow-bytes", "12"];
    reject(run(STATUS, &[], b""), "--allow-bytes");
    reject(run("bad IR", &args, b""), "RON parse error");
    reject(run(STATUS, &args, b"HTTP/1.1 20"), "short input");
    let aborted = STATUS.replace(
        "value: Var(\"code\")),",
        "value: Var(\"code\")), FailClosed(code: \"stop\"),",
    );
    reject(run(&aborted, &args, b""), "ExplicitFailClosed");
    reject(run(STATUS, &args, b"HTTP/1.1 \xff00"), "not valid UTF-8");
}

#[test]
fn operations_work_with_piped_ir_and_binary_data() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("line"), b"HTTP/1.1 418 Teapot").unwrap();
    let mut child = loom()
        .current_dir(dir.path())
        .args([
            "run",
            "--ir",
            "-",
            "--op",
            "file",
            "line",
            "--allow-bytes",
            "12",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(STATUS.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"{\"status_code\":\"418\"}\n");

    let text = run(
        STATUS,
        &["--op", "text", "HTTP/1.1 418", "--allow-bytes", "12"],
        b"",
    );
    assert!(text.status.success(), "{text:?}");
    assert_eq!(text.stdout, output.stdout);
    let hex = run(
        PAIR,
        &["--op", "hex", "2a000000f9ffffff", "--allow-bytes", "8"],
        b"",
    );
    assert!(hex.status.success(), "{hex:?}");
    assert_eq!(hex.stdout, b"{\"value\":42}\n{\"value\":-7}\n");
}

#[test]
fn malformed_or_conflicting_operations_fail() {
    for (extra, reason) in [
        (vec!["--op", "unknown"], "unknown operation"),
        (vec!["--op", "stdin", "--input", "file"], "loom run"),
        (vec!["--op", "hex", "gg"], "invalid hex"),
        (vec!["--op", "text", "short", "--dry-run"], "short input"),
        (vec!["--op", "http-get", "file:///tmp/input"], "HTTP(S) URL"),
        (
            vec!["--op", "http-status", "https://u:p@example.org/"],
            "HTTP(S) URL",
        ),
    ] {
        let mut args = vec!["--allow-bytes", "12"];
        args.extend(extra);
        reject(run(STATUS, &args, b""), reason);
    }
    reject(
        loom()
            .args(["run", "--ir", "-", "--op", "stdin", "--allow-bytes", "12"])
            .output()
            .unwrap(),
        "both use stdin",
    );
}

#[test]
fn dry_run_and_rejections_make_no_request() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let args = ["--op", "http-status", &url, "--allow-bytes", "12"];
    let mut dry = args.to_vec();
    dry.push("--dry-run");
    let result = run(STATUS, &dry, b"");
    assert!(result.status.success(), "{result:?}");
    let plan: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(plan["verified"], true);
    assert_eq!(plan["required_bytes"], 12);
    assert_eq!(plan["operation"], "http-status");
    let bad = STATUS.replace("UInt64(9)", "UInt64(10)");
    reject(run(&bad, &args, b""), "MissingInputCapability");
    let wider = bad.replace("length: 12", "length: 13");
    reject(run(&wider, &args, b""), "host denied");
    let granted = ["--op", "http-status", &url, "--allow-bytes", "13"];
    reject(run(&wider, &granted, b""), "short input");
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn http_operations_select_status_or_body_without_following_redirects() {
    for (op, method, program, reply, expected) in [
        (
            "http-status",
            "HEAD",
            STATUS,
            "404 Not Found",
            "{\"status_code\":\"404\"}\n",
        ),
        (
            "http-get",
            "GET",
            PAIR,
            "200 OK",
            "{\"value\":42}\n{\"value\":-7}\n",
        ),
        ("http-get", "GET", PAIR, "302 Found", ""),
    ] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/sample", server.local_addr().unwrap());
        let handler = std::thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            conn.set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            let mut lines = BufReader::new(&conn).lines();
            assert_eq!(
                lines.next().unwrap().unwrap(),
                format!("{method} /sample HTTP/1.1")
            );
            while !lines.next().unwrap().unwrap().is_empty() {}
            let mut response = format!(
                "HTTP/1.1 {reply}\r\nLocation: /elsewhere\r\nContent-Length: 8\r\nConnection: close\r\n\r\n"
            ).into_bytes();
            if method == "GET" {
                response.extend_from_slice(&[42, 0, 0, 0, 249, 255, 255, 255]);
            }
            conn.write_all(&response).unwrap();
        });
        let result = run(program, &["--op", op, &url, "--allow-bytes", "12"], b"");
        if expected.is_empty() {
            reject(result, "http-get: 302");
        } else {
            assert!(result.status.success(), "{result:?}");
            assert_eq!(result.stdout, expected.as_bytes());
        }
        handler.join().unwrap();
    }
}

#[test]
fn substrait_stdin_matches_source_and_rejects_retired_formats() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let invoke = |bytes: &[u8]| {
        let mut child = loom()
            .args([
                "run",
                "--ir",
                "-",
                "--op",
                "text",
                "HTTP/1.1 403",
                "--allow-bytes",
                "12",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    };
    let program = ron::from_str(STATUS).unwrap();
    let bytes = loom_ir_core::substrait::encode_l2core_program(&program);
    let result = invoke(&bytes);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"{\"status_code\":\"403\"}\n");
    assert_eq!(result.stdout, invoke(STATUS.as_bytes()).stdout);
    for retired in [b"L2IR\x01\x00", b"LIX1{}"] {
        reject(invoke(retired), "Substrait Kernel decode error");
    }

    fs::write(path.join("renamed.substrait"), STATUS).unwrap();
    reject(
        loom()
            .current_dir(path)
            .args(["verify-l2core", "renamed.substrait"])
            .output()
            .unwrap(),
        "Substrait Kernel decode error",
    );
    for filename in ["old.l2ir", "old.loomsidecar"] {
        reject(
            loom()
                .current_dir(path)
                .args(["gen-ir", filename])
                .output()
                .unwrap(),
            "expected .substrait",
        );
        assert!(!path.join(filename).exists());
    }
}

#[test]
fn external_parquet_plan_binds_the_program_and_keeps_the_source_intact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let original = include_bytes!("../../../assets/data.parquet");
    fs::write(root.join("input.parquet"), original).unwrap();
    let result = loom()
        .current_dir(root)
        .args(["sidecar", "embed-external", "input.parquet"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        fs::read(root.join("input.parquet")).unwrap(),
        original.as_slice()
    );
    let bytes = fs::read(root.join("input.parquet.substrait")).unwrap();
    assert_eq!(
        bytes,
        include_bytes!("../../../assets/data.parquet.substrait").as_slice()
    );
    let plan = loom_ir_core::sidecar::SidecarOverlay::decode(&bytes).unwrap();
    let program = loom_ir_core::substrait::decode_l2core_program(&plan.ir_bytes).unwrap();
    let hash = program.content_hash();
    assert!(!plan.bindings.is_empty());
    assert!(plan.bindings.iter().all(|b| b.ir_identity == hash));
}

#[test]
fn inline_parquet_embed_warns_about_rewriting_data_pages() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.parquet");
    fs::write(&input, include_bytes!("../../../assets/data.parquet")).unwrap();
    let result = loom()
        .args(["sidecar", "embed"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stderr).contains("WARNING: embed rewrites data pages"));
    let plan = loom_parquet_ingress::extract_sidecar_bytes_from_parquet_path(&input)
        .unwrap()
        .expect("embedded plan");
    loom_ir_core::sidecar::SidecarOverlay::decode(&plan).unwrap();
}

#[test]
fn sensor_task_requires_a_substrait_program_before_accessing_data() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let task = include_str!("../../../assets/sensor-report/task.json");
    let source = include_str!("../../../assets/sensor-report/detect.ron");
    fs::write(
        root.join("policy.json"),
        include_str!("../../../assets/sensor-report/policy.json"),
    )
    .unwrap();
    for (name, expected) in [
        ("detect.ron", "program_path"),
        ("detect.substrait", "invalid_ir"),
    ] {
        fs::write(root.join(name), source).unwrap();
        fs::write(
            root.join("task.json"),
            task.replace("detect.substrait", name),
        )
        .unwrap();
        let result = loom()
            .current_dir(root)
            .args(["execute", "--plan", "task.json", "--policy", "policy.json"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        let audit: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(audit["violations"], serde_json::json!([expected]));
        assert_eq!(audit["file_bytes_read"], 0);
        assert_eq!(audit["network_requests"], 0);
    }
}
