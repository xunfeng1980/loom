//! Inspect and run portable programs without source-language frontends.
use loom_sql::distribution::{inspect_cli, run_cli, INSPECT_USAGE, USAGE};

fn main() {
    let mut args = std::env::args().skip(1);
    let result = match args.next().as_deref() {
        Some("run") => run_cli(args),
        Some("inspect") => inspect_cli(args),
        Some("--help" | "-h" | "help") => {
            println!("{INSPECT_USAGE}\n{USAGE}");
            Ok(())
        }
        _ => Err(anyhow::anyhow!("{INSPECT_USAGE}\n{USAGE}")),
    };
    if let Err(err) = result {
        eprintln!("loom: {err:#}");
        std::process::exit(1);
    }
}
