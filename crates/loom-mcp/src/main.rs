#[cfg(feature = "duckdb")]
mod duckdb;
mod gateway;
mod http;
#[cfg(unix)]
mod l2s1;
mod registry;

use clap::Parser;

#[derive(Parser)]
#[command(
    version,
    about,
    args_conflicts_with_subcommands = true,
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    // Retain the original flags for existing clients.
    #[cfg(feature = "duckdb")]
    #[command(flatten)]
    duckdb: Option<duckdb::Host>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Execute pinned L2S1 plans under one host-selected dataset scope.
    #[cfg(unix)]
    L2s1(l2s1::Host),
    /// Read the status of one host-granted order from a local HTTP service.
    Http(http::Config),
    /// Accept live read-only operation registrations on a separate loopback port.
    Registry(registry::Config),
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        return loom_compute_node::worker::launch(&std::env::args().skip(2).collect::<Vec<_>>());
    }
    let cli = Cli::parse();
    match cli.command {
        #[cfg(unix)]
        Some(Command::L2s1(host)) => gateway::serve(host.connect()?).await,
        Some(Command::Http(config)) => gateway::serve(config.connect()?).await,
        Some(Command::Registry(config)) => registry::serve(config).await,
        #[cfg(feature = "duckdb")]
        None => {
            let host = cli.duckdb.ok_or("missing DuckDB settings")?;
            host.check_paths()?;
            gateway::serve(host).await
        }
        #[cfg(not(feature = "duckdb"))]
        None => Err("select a backend".into()),
    }
}
