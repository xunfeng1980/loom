//! Standalone sensor policy example. This application owns all file and HTTP grants.
mod report;

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let result = match args.next().as_deref() {
        Some(action @ ("verify" | "execute")) => report::run(action, args),
        Some("-h" | "--help") => {
            println!("{}", report::USAGE);
            Ok(())
        }
        _ => Err(report::USAGE.to_owned()),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("loom-sensor: {message}");
            std::process::ExitCode::FAILURE
        }
    }
}
