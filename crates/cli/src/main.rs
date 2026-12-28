// `assert!(list.is_empty())` reads better than the comparison with a typed empty array
#![cfg_attr(test, allow(clippy::assert_is_empty))]

use clap::{Parser, Subcommand};
use prism_core::{auth::repository::SqliteRepository, config::AppConfig};
use std::process::ExitCode;

mod commands;
use commands::{
    fetch_endpoints, handle_auth_command, handle_config_command, AuthCommands, ConfigCommands,
    FetchOptions, ProtocolFilter, RunMode, SpeedTest,
};

#[derive(Parser)]
#[command(name = "prism-cli", version)]
#[command(about = "Prism CLI - Comprehensive management tool for the Prism RPC Aggregator")]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// API key database, for example `sqlite:///opt/prism/db/auth.db` (default: `DATABASE_URL`,
    /// then `auth.database_url` of the configuration)
    #[arg(long)]
    database: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// API Key Management
    #[command(subcommand)]
    Auth(AuthCommands),

    /// Configuration Management
    #[command(subcommand)]
    Config(ConfigCommands),

    /// Fetch RPC endpoints from Chainlist
    FetchEndpoints {
        /// Output file path
        #[arg(short, long, default_value = "config/upstreams.toml")]
        output: String,

        /// Overwrite the output file if it exists
        #[arg(short, long)]
        force: bool,

        /// Filter by chain ID (can be specified multiple times)
        #[arg(short, long)]
        chain_id: Vec<u64>,

        /// Filter by chain name (case insensitive, less precise than chain-id)
        #[arg(long)]
        chain_name: Option<String>,

        /// Leave out WebSocket URLs
        #[arg(long)]
        https_only: bool,

        /// Only include endpoints that also have a WebSocket URL
        #[arg(long, conflicts_with = "https_only")]
        wss_only: bool,

        /// Filter by tracking level (none, limited, yes)
        #[arg(long)]
        tracking: Option<String>,

        /// Show output without writing to file
        #[arg(long)]
        dry_run: bool,

        /// Test response times, order by speed and leave out endpoints that do not work
        #[arg(long)]
        test_speed: bool,

        /// Limit number of endpoints per chain (0 = no limit)
        #[arg(short, long, default_value = "0")]
        limit: usize,

        /// Timeout for speed tests in seconds
        #[arg(long, default_value = "10")]
        timeout: u64,

        /// Number of concurrent speed tests
        #[arg(long, default_value = "50")]
        concurrency: usize,

        /// List available chains and their IDs
        #[arg(long)]
        list_chains: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[ERROR] {e}");
            ExitCode::FAILURE
        }
    }
}

/// Returns the database that a server with the same configuration uses.
fn configured_database() -> Result<String, String> {
    match AppConfig::load() {
        Ok(config) => Ok(config.auth.database_url),
        Err(e) => Err(format!(
            "The configuration, which names the API key database, cannot be loaded: {e}. \
             Use --database to choose the database"
        )),
    }
}

/// Opens the API key database and shows where it is. Only `auth create` creates a new one, because
/// for all other commands a missing file means that it is the wrong place.
async fn open_database(
    database_url: &str,
    command: &AuthCommands,
) -> Result<SqliteRepository, Box<dyn std::error::Error>> {
    let file = SqliteRepository::file_of(database_url)?;
    let is_new = !file.exists();
    let file = file.display();
    if is_new && !matches!(command, AuthCommands::Create { .. }) {
        return Err(format!(
            "There is no API key database at {file}. Run this command in the working directory of \
             the server, or use --database to choose the database"
        )
        .into());
    }

    let repo = SqliteRepository::new(database_url).await?;
    if is_new {
        eprintln!(
            "[WARNING] Created a new API key database: {file}. If the server already has one, it \
             does not see this key. Then use --database to choose the database of the server"
        );
    } else {
        eprintln!("[INFO] API key database: {file}");
    }
    Ok(repo)
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Auth(auth_command) => {
            let database_url = cli
                .database
                .or_else(|| std::env::var("DATABASE_URL").ok())
                .map_or_else(configured_database, Ok)?;
            let repo = open_database(&database_url, &auth_command).await?;
            handle_auth_command(auth_command, repo).await?;
        }

        Commands::Config(config_command) => {
            handle_config_command(config_command).await?;
        }

        Commands::FetchEndpoints {
            output,
            force,
            chain_id,
            chain_name,
            https_only,
            wss_only,
            tracking,
            dry_run,
            test_speed,
            limit,
            timeout,
            concurrency,
            list_chains,
        } => {
            let protocol_filter = if https_only {
                ProtocolFilter::HttpsOnly
            } else if wss_only {
                ProtocolFilter::WssOnly
            } else {
                ProtocolFilter::All
            };

            let run_mode = if dry_run {
                RunMode::DryRun
            } else {
                RunMode::Normal
            };
            let speed_test = if test_speed {
                SpeedTest::Enabled
            } else {
                SpeedTest::Disabled
            };

            let options = FetchOptions {
                output_file: output,
                force,
                chain_ids: chain_id,
                chain_name_filter: chain_name,
                protocol_filter,
                tracking_filter: tracking,
                run_mode,
                speed_test,
                limit,
                timeout_secs: timeout,
                concurrency,
                list_chains,
            };

            fetch_endpoints(options).await?;
        }
    }

    Ok(())
}
