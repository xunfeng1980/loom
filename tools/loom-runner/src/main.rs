use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let result = match args.next().as_deref() {
        Some("verify") => loom_runner::verify(args.collect()),
        Some("read") => loom_runner::read(args.collect()),
        Some("pack") => loom_runner::pack(args.collect()),
        Some("export") => loom_runner::export(args.collect()),
        Some("run") => loom_runner::run(args.collect()),
        Some("transition") => loom_runner::transition(args.collect()),
        Some("inspect") => loom_runner::inspect(args.collect()),
        Some("--help" | "-h") => {
            println!(
                "{}\n{}\n{}\n{}\n{}\n{}\n{}",
                loom_runner::USAGE,
                loom_runner::READ_USAGE,
                loom_runner::PACK_USAGE,
                loom_runner::EXPORT_USAGE,
                loom_runner::INSPECT_USAGE,
                loom_runner::VERIFY_USAGE,
                loom_runner::TRANSITION_USAGE
            );
            Ok(())
        }
        _ => Err("expected run, read, pack, export, verify, inspect or transition".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("loom-runtime: {error}");
            ExitCode::FAILURE
        }
    }
}
