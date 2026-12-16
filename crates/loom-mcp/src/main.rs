#[cfg(feature = "duckdb")]
mod duckdb;
mod gateway;
mod http;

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
    /// Read the status of one host-granted order from a local HTTP service.
    Http(http::Config),
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Http(config)) => gateway::serve(config.connect()?).await,
        #[cfg(feature = "duckdb")]
        None => {
            let host = cli.duckdb.ok_or("missing DuckDB settings")?;
            host.check_paths()?;
            gateway::serve(host).await
        }
        #[cfg(not(feature = "duckdb"))]
        None => Err("select the http backend".into()),
    }
}
