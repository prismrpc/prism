use clap::Subcommand;
use prism_core::{
    config::AppConfig,
    utils::{mask_url, mask_variables},
};
use std::path::Path;

use super::utils::{call_rpc, print_error, print_info, print_success, CliResult};

/// The file that `config generate` writes. The Dockerfile has to copy it for the build.
const EXAMPLE_CONFIG: &str = include_str!("../../../../config/example.toml");

#[derive(Subcommand)]
pub enum ConfigCommands {
    /// Validate the current configuration
    Validate {
        /// Path to config file (defaults to config/config.toml)
        #[arg(short, long, default_value = "config/config.toml")]
        file: String,

        /// Fail if the file has settings that Prism does not know, instead of only warning
        #[arg(long)]
        strict: bool,
    },

    /// Show current configuration
    Show {
        /// Path to config file (defaults to config/config.toml)
        #[arg(short, long, default_value = "config/config.toml")]
        file: String,

        /// Show sensitive values (API keys in provider URLs and the database URL)
        #[arg(long)]
        show_sensitive: bool,
    },

    /// Write an example configuration file, which works with public Ethereum providers
    Generate {
        /// Output path for the config file
        #[arg(short, long, default_value = "config/config.toml")]
        output: String,

        /// Overwrite existing file
        #[arg(long)]
        force: bool,
    },

    /// Test connection to configured upstreams
    TestUpstreams {
        /// Path to config file (defaults to config/config.toml)
        #[arg(short, long, default_value = "config/config.toml")]
        file: String,

        /// Timeout in seconds for each test
        #[arg(short, long, default_value = "10")]
        timeout: u64,
    },
}

pub async fn handle_config_command(command: ConfigCommands) -> CliResult<()> {
    match command {
        ConfigCommands::Validate { file, strict } => validate_config(&file, strict),
        ConfigCommands::Show { file, show_sensitive } => show_config(&file, show_sensitive),
        ConfigCommands::Generate { output, force } => generate_config(&output, force),
        ConfigCommands::TestUpstreams { file, timeout } => test_upstreams(&file, timeout).await,
    }
}

fn validate_config(file: &str, strict: bool) -> CliResult<()> {
    if !Path::new(file).exists() {
        print_error(&format!("Configuration file not found: {file}"));
        return Err(super::utils::CliError::Config(format!("File not found: {file}")));
    }

    print_info(&format!("Loading configuration from {file}..."));

    let config =
        AppConfig::from_file(file).map_err(|e| super::utils::CliError::Config(e.to_string()))?;

    print_info("Validating configuration...");
    // Problems that do not keep Prism from starting are only logged
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .without_time()
        .with_target(false)
        .finish();
    let _ = tracing_subscriber::util::SubscriberInitExt::try_init(subscriber);
    config.validate().map_err(super::utils::CliError::Config)?;
    if strict && !config.unknown_settings.is_empty() {
        return Err(super::utils::CliError::Config(format!(
            "{file} has settings without effect: {}",
            config.unknown_settings.join(", ")
        )));
    }

    print_success("Configuration is valid!");

    // Show basic stats
    println!("Configuration Summary:");
    println!("  Server: {}:{}", config.server.bind_address, config.server.bind_port);
    println!("  Upstreams: {} providers", config.upstreams.providers.len());
    println!(
        "  Cache: {}",
        if config.cache.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  Auth: {}",
        if config.auth.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  Metrics: {}",
        if config.metrics.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );

    Ok(())
}

fn show_config(file: &str, show_sensitive: bool) -> CliResult<()> {
    let config = AppConfig::from_existing_file(file)
        .map_err(|e| super::utils::CliError::Config(e.to_string()))?;

    println!("Configuration from {file}:");
    println!("{}", render_config(&config, show_sensitive));

    Ok(())
}

fn render_config(config: &AppConfig, show_sensitive: bool) -> String {
    let url = |url: &str| {
        if show_sensitive {
            url.to_string()
        } else {
            mask_url(url)
        }
    };
    let mut lines = Vec::new();

    // Server config
    lines.push("\n[Server]".to_string());
    lines.push(format!("  Bind Address: {}", config.server.bind_address));
    lines.push(format!("  Bind Port: {}", config.server.bind_port));
    lines.push(format!("  Max Concurrent Requests: {}", config.server.max_concurrent_requests));
    lines.push(format!("  Request Timeout: {}s", config.server.request_timeout_seconds));

    // Upstreams
    lines.push(format!("\n[Upstreams] ({} providers)", config.upstreams.providers.len()));
    lines.push(format!("  Max Response Size: {} MB", config.upstreams.max_response_size_mb));
    for provider in &config.upstreams.providers {
        lines.push(format!(
            "  {}: {} (chain {})",
            provider.name,
            url(&provider.https_url),
            provider.chain_id
        ));
        if let Some(ws_url) = &provider.wss_url {
            lines.push(format!("    WebSocket: {}", url(ws_url)));
        }
    }

    // Cache
    lines.push("\n[Cache]".to_string());
    lines.push(format!("  Enabled: {}", config.cache.enabled));
    lines.push(format!("  Retain Blocks: {}", config.cache.manager_config.retain_blocks));

    // Auth
    lines.push("\n[Authentication]".to_string());
    lines.push(format!("  Enabled: {}", config.auth.enabled));
    if show_sensitive {
        lines.push(format!("  Database URL: {}", config.auth.database_url));
    } else if !config.auth.enabled {
        lines.push(format!("  Database URL: {}", mask_variables(&config.auth.database_url)));
    } else {
        lines.push("  Database URL: [hidden - use --show-sensitive to reveal]".to_string());
    }

    // Metrics
    lines.push("\n[Metrics]".to_string());
    lines.push(format!("  Enabled: {}", config.metrics.enabled));

    // Logging
    lines.push("\n[Logging]".to_string());
    lines.push(format!("  Level: {}", config.logging.level));
    lines.push(format!("  Format: {}", config.logging.format));

    lines.join("\n")
}

fn generate_config(output: &str, force: bool) -> CliResult<()> {
    if Path::new(output).exists() && !force {
        return Err(super::utils::CliError::Config(format!(
            "File {output} already exists. Use --force to overwrite."
        )));
    }

    if let Some(directory) = Path::new(output).parent() {
        std::fs::create_dir_all(directory).map_err(super::utils::CliError::from)?;
    }
    std::fs::write(output, EXAMPLE_CONFIG).map_err(super::utils::CliError::from)?;

    print_success(&format!("Example configuration written to {output}"));
    print_info("It works as it is, with public Ethereum providers. Remember to:");
    print_info("  1. Replace them with your own providers");
    print_info(&format!("  2. Check your changes with: prism-cli config validate --file {output}"));

    Ok(())
}

async fn test_upstreams(file: &str, timeout: u64) -> CliResult<()> {
    let config = AppConfig::from_existing_file(file)
        .map_err(|e| super::utils::CliError::Config(e.to_string()))?;

    print_info(&format!("Testing {} upstream providers...", config.upstreams.providers.len()));

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout))
        .build()
        .map_err(super::utils::CliError::from)?;

    let mut successful = 0;
    let mut failed = 0;

    for provider in &config.upstreams.providers {
        print!("Testing {}: ", provider.name);

        let start = std::time::Instant::now();
        match test_upstream(&client, &provider.https_url, provider.chain_id).await {
            Ok(()) => {
                println!("[OK] ({:.0}ms)", start.elapsed().as_millis());
                successful += 1;
            }
            Err(e) => {
                println!("[ERROR] {e}");
                failed += 1;
            }
        }
    }

    println!("\nTest Results:");
    println!("  [SUCCESS] Successful: {successful}");
    println!("  [ERROR] Failed: {failed}");

    if failed > 0 {
        print_info("Check your API keys and network connectivity");
        return Err(super::utils::CliError::Network(format!(
            "{failed} upstream providers are not responding correctly"
        )));
    }
    print_success("All upstream providers are working correctly!");

    Ok(())
}

/// Checks that a provider answers and serves the configured chain.
async fn test_upstream(client: &reqwest::Client, url: &str, chain_id: u64) -> Result<(), String> {
    call_rpc(client, url, "eth_blockNumber").await?;
    let served = call_rpc(client, url, "eth_chainId").await?;
    if served != chain_id {
        return Err(format!("serves chain {served} instead of {chain_id}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unknown_settings_are_only_an_error_with_strict() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml").display().to_string();
        let provider =
            "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\nhttps_url = \"https://a.io\"\n";

        std::fs::write(&path, provider).unwrap();
        assert!(validate_config(&path, true).is_ok());

        std::fs::write(&path, format!("{provider}wieght = 2\n[consensu]\nenabled = true")).unwrap();
        assert!(validate_config(&path, false).is_ok());
        let error = validate_config(&path, true).unwrap_err().to_string();
        assert!(error.contains("consensu, upstreams.providers[0].wieght"), "{error}");
    }

    #[test]
    fn test_show_config_prints_api_keys_only_on_request() {
        let mut config = AppConfig::default();
        config.upstreams.providers[0].https_url = "https://a.io/v3/provider-key-123456789".into();
        config.upstreams.providers[0].wss_url = Some("wss://a.io/ws/ws-key-123456789".into());

        for key in ["provider-key-123456789", "ws-key-123456789"] {
            assert!(!render_config(&config, false).contains(key));
            assert!(render_config(&config, true).contains(key));
        }
    }

    #[test]
    fn test_show_config_prints_names_of_variables() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        // Cargo sets this variable. Its value does not look like a key
        std::fs::write(
            &path,
            "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\n\
             https_url = \"https://a.io/v2/${CARGO_PKG_NAME}\"\n\
             [auth]\ndatabase_url = \"sqlite://db/${CARGO_PKG_NAME}.db\"\n",
        )
        .unwrap();
        let config = AppConfig::from_existing_file(&path).unwrap();

        let names = ["https://a.io/v2/${CARGO_PKG_NAME}", "sqlite://db/${CARGO_PKG_NAME}.db"];
        for name in names {
            let value = name.replace("${CARGO_PKG_NAME}", env!("CARGO_PKG_NAME"));
            let (masked, sensitive) = (render_config(&config, false), render_config(&config, true));
            assert!(masked.contains(name) && !masked.contains(&value), "{masked}");
            assert!(sensitive.contains(&value), "{sensitive}");
        }
    }

    /// Answers every request with this HTTP response, and `eth_chainId` with chain 1.
    async fn start_provider(status: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"}") {
                    if stream.read_buf(&mut request).await.unwrap_or(0) == 0 {
                        break;
                    }
                }
                let asks_for_chain = String::from_utf8_lossy(&request).contains("eth_chainId");
                let body = if asks_for_chain {
                    r#"{"result": "0x1"}"#
                } else {
                    body
                };
                let answer = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        url
    }

    #[tokio::test]
    async fn test_upstreams_fails_if_a_provider_does_not_work() {
        let block = r#"{"jsonrpc": "2.0", "id": 1, "result": "0x10"}"#;
        let invalid_key = r#"{"error": {"code": -32000, "message": "invalid key"}}"#;
        let too_large = format!(r#"{{"result": "0x10", "x": "{}"}}"#, "x".repeat(2 * 1024 * 1024));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml").display().to_string();

        for (status, body, chain_id, works) in [
            ("200 OK", block, 1, true),
            ("200 OK", block, 137, false),
            ("200 OK", invalid_key, 1, false),
            ("200 OK", "<html></html>", 1, false),
            ("200 OK", too_large.leak(), 1, false),
            ("500 Internal Server Error", "", 1, false),
        ] {
            let url = start_provider(status, body).await;
            let mut config = AppConfig::default();
            config.upstreams.providers.truncate(1);
            config.upstreams.providers[0].https_url = url;
            config.upstreams.providers[0].chain_id = chain_id;
            std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();

            let result = test_upstreams(&path, 5).await;
            let body = &body[..body.len().min(100)];
            assert_eq!(result.is_ok(), works, "{status} {body} on chain {chain_id}: {result:?}");
        }
    }

    #[test]
    fn test_generated_config_works_without_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new/config.toml").display().to_string();
        generate_config(&path, false).unwrap();

        let config = AppConfig::from_existing_file(&path).unwrap();
        assert_eq!(config.unknown_settings, [""; 0]);
        assert_eq!(config.validate(), Ok(()));
        assert!(!config.upstreams.providers.is_empty());
        for provider in &config.upstreams.providers {
            assert!(!provider.https_url.contains("YOUR_"), "{}", provider.name);
        }
    }

    #[test]
    fn test_generate_config_overwrites_a_file_only_with_force() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml").display().to_string();
        std::fs::write(&path, "mine").unwrap();

        assert!(generate_config(&path, false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");

        generate_config(&path, true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), EXAMPLE_CONFIG);
    }

    #[test]
    fn test_docker_build_has_the_example_config() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dockerfile = std::fs::read_to_string(root.join("Dockerfile")).unwrap();
        let copy = dockerfile.find("COPY config/example.toml ./config/example.toml");
        assert!(copy.is_some() && copy < dockerfile.find("cargo build --release"));

        let ignored = std::fs::read_to_string(root.join(".dockerignore")).unwrap();
        assert!(!ignored.lines().any(|line| line.starts_with("config/example")));
    }

    #[test]
    fn test_config_commands_enum_variants() {
        // Test that we can construct all config command variants
        let validate = ConfigCommands::Validate { file: "config.toml".to_string(), strict: false };
        match validate {
            ConfigCommands::Validate { file, strict } => {
                assert_eq!(file, "config.toml");
                assert!(!strict);
            }
            _ => panic!("Wrong variant"),
        }

        let show = ConfigCommands::Show { file: "config.toml".to_string(), show_sensitive: false };
        match show {
            ConfigCommands::Show { file, show_sensitive } => {
                assert_eq!(file, "config.toml");
                assert!(!show_sensitive);
            }
            _ => panic!("Wrong variant"),
        }

        let generate = ConfigCommands::Generate { output: "output.toml".to_string(), force: false };
        match generate {
            ConfigCommands::Generate { output, force } => {
                assert_eq!(output, "output.toml");
                assert!(!force);
            }
            _ => panic!("Wrong variant"),
        }

        let test_upstreams =
            ConfigCommands::TestUpstreams { file: "config.toml".to_string(), timeout: 10 };
        match test_upstreams {
            ConfigCommands::TestUpstreams { file, timeout } => {
                assert_eq!(file, "config.toml");
                assert_eq!(timeout, 10);
            }
            _ => panic!("Wrong variant"),
        }
    }
}
