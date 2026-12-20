use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let result = match args.next().as_deref() {
        Some("verify") => loom_runtime::verify(args.collect()),
        Some("run") => loom_runtime::run(args.collect()),
        Some("inspect") => loom_runtime::inspect(args.collect()),
        Some("--help" | "-h") => {
            println!(
                "{}\n{}\n{}",
                loom_runtime::USAGE,
                loom_runtime::INSPECT_USAGE,
                loom_runtime::VERIFY_USAGE
            );
            Ok(())
        }
        _ => Err("expected run, verify or inspect".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("loom-runtime: {error}");
            ExitCode::FAILURE
        }
    }
}
