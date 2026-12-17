//! The deployment binary has just one operation.
use loom_sql::distribution::{run_cli, USAGE};

fn main() {
    let mut args = std::env::args().skip(1);
    let result = match args.next().as_deref() {
        Some("run") => run_cli(args),
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(anyhow::anyhow!(USAGE)),
    };
    if let Err(err) = result {
        eprintln!("loom: {err:#}");
        std::process::exit(1);
    }
}
