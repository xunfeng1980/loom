use std::fs;
use std::io::Write;
use std::process::{Command, Output, Stdio};

const STATUS: &str = include_str!("../../../assets/http-status.ron");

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
        .args(["convert", "status.ron", "status.l2ir"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let execute = |grant: &str| {
        loom()
            .current_dir(path)
            .args([
                "run",
                "status.l2ir",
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
