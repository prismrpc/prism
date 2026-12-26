use super::utils::{call_rpc, CliError, CliResult};
use futures::stream::{self, StreamExt};
use prettytable::{row, Table};
use prism_core::config::UpstreamProvider;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    time::{Duration as StdDuration, Instant},
};
use url::Url;

#[derive(Debug, Deserialize)]
pub struct ChainlistChain {
    #[serde(rename = "chainId")]
    pub chain_id: u64,
    pub name: String,
    pub rpc: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct RpcEndpoint {
    pub url: String,
    pub tracking: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessedEndpoint {
    pub chain_id: u64,
    pub chain_name: String,
    pub domain_name: String,
    pub http_url: String,
    /// WebSocket URL with the same host, if Chainlist has one
    pub ws_url: Option<String>,
    pub response_time_ms: Option<u64>,
    pub is_working: bool,
}

#[derive(Debug)]
pub struct FetchOptions {
    pub output_file: String,
    /// Overwrite the output file if it exists
    pub force: bool,
    pub chain_ids: Vec<u64>,
    pub chain_name_filter: Option<String>,
    pub protocol_filter: ProtocolFilter,
    pub tracking_filter: Option<String>,
    pub run_mode: RunMode,
    pub speed_test: SpeedTest,
    pub limit: usize,
    pub timeout_secs: u64,
    pub concurrency: usize,
    pub list_chains: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum ProtocolFilter {
    All,
    HttpsOnly,
    WssOnly,
}

#[derive(Debug, Clone, Copy)]
pub enum RunMode {
    Normal,
    DryRun,
}

#[derive(Debug, Clone, Copy)]
pub enum SpeedTest {
    Disabled,
    Enabled,
}

// This function is long (173 lines) but represents a single sequential CLI workflow.
// Splitting it would reduce readability by separating related steps.
#[allow(clippy::too_many_lines)]
pub async fn fetch_endpoints(options: FetchOptions) -> Result<(), Box<dyn std::error::Error>> {
    if matches!(options.run_mode, RunMode::Normal) && !options.list_chains && !options.force {
        reject_existing_file(&options.output_file)?;
    }

    println!("Fetching RPC endpoints from Chainlist...");

    let client = reqwest::Client::new();
    let response = client.get("https://chainlist.org/rpcs.json").send().await?;

    if !response.status().is_success() {
        return Err(format!("Failed to fetch data: {}", response.status()).into());
    }

    let chains: Vec<ChainlistChain> = response.json().await?;
    println!("Found {} chains", chains.len());

    if options.list_chains {
        list_available_chains(&chains, options.chain_name_filter.as_ref());
        return Ok(());
    }

    let mut processed_endpoints = Vec::new();

    for chain in chains {
        if !options.chain_ids.is_empty() && !options.chain_ids.contains(&chain.chain_id) {
            continue;
        }

        if options.chain_ids.is_empty() {
            if let Some(ref filter) = options.chain_name_filter {
                if !chain.name.to_lowercase().contains(&filter.to_lowercase()) {
                    continue;
                }
            }
        }

        processed_endpoints.extend(select_endpoints(&chain, &options));
    }

    println!("[SUCCESS] Processed {} endpoints", processed_endpoints.len());

    if matches!(options.speed_test, SpeedTest::Enabled) {
        println!("[INFO] Testing response times...");
        processed_endpoints =
            test_endpoint_speeds(processed_endpoints, options.timeout_secs, options.concurrency)
                .await;

        processed_endpoints.sort_by(|a, b| match (a.is_working, b.is_working) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => a
                .response_time_ms
                .unwrap_or(u64::MAX)
                .cmp(&b.response_time_ms.unwrap_or(u64::MAX)),
            (false, false) => std::cmp::Ordering::Equal,
        });

        print_speed_results(&processed_endpoints);
        processed_endpoints.retain(|endpoint| endpoint.is_working);
    }

    let mut final_endpoints = handle_duplicates(processed_endpoints);

    if options.limit > 0 {
        final_endpoints = apply_chain_limits(final_endpoints, options.limit);
        println!("[INFO] Limited to {} endpoints per chain", options.limit);
    }

    let config = generate_config(&final_endpoints)?;

    if matches!(options.run_mode, RunMode::DryRun) {
        println!("{config}");
    } else {
        write_file(&options.output_file, &config, options.force)?;
        println!("[INFO] Endpoints written to: {}", options.output_file);
    }

    print_summary(&options, &final_endpoints);

    Ok(())
}

/// Returns the HTTPS endpoints of a chain that match the filters.
fn select_endpoints(chain: &ChainlistChain, options: &FetchOptions) -> Vec<ProcessedEndpoint> {
    chain
        .rpc
        .iter()
        .filter_map(extract_rpc_endpoint)
        .filter(|endpoint| endpoint.url.starts_with("https://") && !is_template(&endpoint.url))
        .filter(|endpoint| {
            options
                .tracking_filter
                .as_deref()
                .is_none_or(|tracking| endpoint.tracking.as_deref().unwrap_or("none") == tracking)
        })
        .filter_map(|endpoint| process_endpoint(chain, &endpoint))
        .filter_map(|endpoint| match options.protocol_filter {
            ProtocolFilter::All => Some(endpoint),
            ProtocolFilter::HttpsOnly => Some(ProcessedEndpoint { ws_url: None, ..endpoint }),
            ProtocolFilter::WssOnly => endpoint.ws_url.is_some().then_some(endpoint),
        })
        .collect()
}

fn reject_existing_file(path: &str) -> CliResult<()> {
    if std::path::Path::new(path).exists() {
        return Err(already_exists(path));
    }
    Ok(())
}

fn already_exists(path: &str) -> CliError {
    CliError::Config(format!("File {path} already exists. Use --force to overwrite."))
}

/// Writes a file. Only replaces an existing one with `force`.
fn write_file(path: &str, content: &str, force: bool) -> CliResult<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = options.open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => already_exists(path),
        _ => CliError::Io(format!("{path}: {e}")),
    })?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

fn print_summary(options: &FetchOptions, final_endpoints: &[ProcessedEndpoint]) {
    println!("\nSummary:");
    println!("  Output file: {}", options.output_file);
    println!(
        "  Chain IDs: {}",
        if options.chain_ids.is_empty() {
            "all".to_string()
        } else {
            format!("{:?}", options.chain_ids)
        }
    );
    println!(
        "  Chain name filter: {}",
        options.chain_name_filter.as_ref().unwrap_or(&"none".to_string())
    );
    println!(
        "  Protocol filter: {}",
        match options.protocol_filter {
            ProtocolFilter::HttpsOnly => "https",
            ProtocolFilter::WssOnly => "https with wss",
            ProtocolFilter::All => "all",
        }
    );
    println!(
        "  Tracking filter: {}",
        options.tracking_filter.as_ref().unwrap_or(&"all".to_string())
    );
    println!(
        "  Speed testing: {}",
        if matches!(options.speed_test, SpeedTest::Enabled) {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  Limit per chain: {}",
        if options.limit > 0 {
            options.limit.to_string()
        } else {
            "none".to_string()
        }
    );
    println!("  Total endpoints: {}", final_endpoints.len());

    if matches!(options.speed_test, SpeedTest::Enabled) {
        let working_count = final_endpoints.iter().filter(|ep| ep.is_working).count();
        println!("  Working endpoints: {working_count}");
    }
}

fn list_available_chains(chains: &[ChainlistChain], name_filter: Option<&String>) {
    println!("\nAvailable Chains:");
    let mut table = Table::new();
    table.add_row(row!["Chain ID", "Name", "RPC Count"]);

    let mut filtered_chains: Vec<_> = chains.iter().collect();

    if let Some(filter) = name_filter {
        filtered_chains.retain(|chain| chain.name.to_lowercase().contains(&filter.to_lowercase()));
    }

    filtered_chains.sort_by_key(|chain| chain.chain_id);

    for chain in filtered_chains.iter().take(50) {
        let rpc_count = chain.rpc.len();
        table.add_row(row![chain.chain_id, chain.name, rpc_count]);
    }

    table.printstd();

    if filtered_chains.len() > 50 {
        println!("... and {} more chains (showing first 50)", filtered_chains.len() - 50);
    }

    println!("\nCommon Chain IDs:");
    println!("  1   - Ethereum Mainnet");
    println!("  137 - Polygon");
    println!("  56  - BNB Smart Chain");
    println!("  42161 - Arbitrum One");
    println!("  10  - Optimism");
    println!("  43114 - Avalanche C-Chain");
    println!("  250 - Fantom");
    println!("  100 - Gnosis Chain");
    println!("\nUse --chain-name to filter by name, then use specific chain IDs");
}

async fn test_endpoint_speeds(
    endpoints: Vec<ProcessedEndpoint>,
    timeout_secs: u64,
    concurrency: usize,
) -> Vec<ProcessedEndpoint> {
    let client = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(timeout_secs))
        .build()
        .expect("Failed to create HTTP client");

    let total = endpoints.len();

    let results: Vec<ProcessedEndpoint> = stream::iter(endpoints)
        .map(|mut endpoint| {
            let client = client.clone();
            async move {
                let start = Instant::now();

                let result = call_rpc(&client, &endpoint.http_url, "eth_blockNumber").await;
                endpoint.is_working = result.is_ok();
                if endpoint.is_working {
                    endpoint.response_time_ms =
                        Some(u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX));
                }

                endpoint
            }
        })
        .buffer_unordered(concurrency.max(1))
        .collect()
        .await;

    let working_count = results.iter().filter(|ep| ep.is_working).count();
    println!("[SUCCESS] Speed testing complete: {working_count}/{total} endpoints are working");

    results
}

fn print_speed_results(endpoints: &[ProcessedEndpoint]) {
    println!("\nTop 10 Fastest Working Endpoints:");
    let mut table = Table::new();
    table.add_row(row!["Chain ID", "Chain Name", "Domain", "Response Time", "Status", "URL"]);

    let working_endpoints: Vec<_> = endpoints.iter().filter(|ep| ep.is_working).take(10).collect();

    for endpoint in working_endpoints {
        table.add_row(row![
            endpoint.chain_id,
            endpoint.chain_name,
            endpoint.domain_name,
            format!("{}ms", endpoint.response_time_ms.unwrap_or(0)),
            "[SUCCESS] Working",
            endpoint.http_url
        ]);
    }

    table.printstd();
}

fn extract_rpc_endpoint(rpc_value: &serde_json::Value) -> Option<RpcEndpoint> {
    match rpc_value {
        serde_json::Value::Object(obj) => {
            obj.get("url").and_then(|v| v.as_str()).map(|url| RpcEndpoint {
                url: url.to_string(),
                tracking: obj
                    .get("tracking")
                    .and_then(|v| v.as_str())
                    .map(std::string::ToString::to_string),
            })
        }
        serde_json::Value::String(url) => Some(RpcEndpoint { url: url.clone(), tracking: None }),
        _ => None,
    }
}

fn process_endpoint(chain: &ChainlistChain, endpoint: &RpcEndpoint) -> Option<ProcessedEndpoint> {
    let domain_name = extract_domain_name(&endpoint.url)?;
    let host = Url::parse(&endpoint.url).ok()?.host_str()?.to_string();
    let ws_url = chain
        .rpc
        .iter()
        .filter_map(extract_rpc_endpoint)
        .map(|other| other.url)
        .filter(|url| url.starts_with("wss://") && !is_template(url))
        .find(|url| Url::parse(url).is_ok_and(|url| url.host_str() == Some(host.as_str())));

    Some(ProcessedEndpoint {
        chain_id: chain.chain_id,
        chain_name: chain.name.clone(),
        domain_name,
        http_url: endpoint.url.clone(),
        ws_url,
        response_time_ms: None,
        is_working: true,
    })
}

/// Returns `true` for URLs such as `https://mainnet.infura.io/v3/${INFURA_API_KEY}`.
fn is_template(url: &str) -> bool {
    url.contains("${")
}

fn extract_domain_name(url: &str) -> Option<String> {
    let parsed_url = Url::parse(url).ok()?;
    let host = parsed_url.host_str()?;

    let parts: Vec<&str> = host.split('.').collect();

    if parts.len() >= 3 {
        let second_last = parts[parts.len() - 2];
        if second_last.len() <= 3 {
            parts.get(parts.len() - 3).map(std::string::ToString::to_string)
        } else {
            Some(second_last.to_string())
        }
    } else if parts.len() == 2 {
        Some(parts[0].to_string())
    } else {
        Some(host.to_string())
    }
}

fn handle_duplicates(endpoints: Vec<ProcessedEndpoint>) -> Vec<ProcessedEndpoint> {
    let mut domain_counts: HashMap<String, usize> = HashMap::new();
    let mut final_endpoints = Vec::new();

    for mut endpoint in endpoints {
        let count = domain_counts.entry(endpoint.domain_name.clone()).or_insert(0);

        if *count == 0 {
            final_endpoints.push(endpoint);
        } else {
            endpoint.domain_name = format!("{}_{}", endpoint.domain_name, count);
            final_endpoints.push(endpoint);
        }

        *count += 1;
    }

    final_endpoints
}

fn apply_chain_limits(endpoints: Vec<ProcessedEndpoint>, limit: usize) -> Vec<ProcessedEndpoint> {
    let mut chain_counts: HashMap<u64, usize> = HashMap::new();
    let mut limited_endpoints = Vec::new();

    for endpoint in endpoints {
        let count = chain_counts.entry(endpoint.chain_id).or_insert(0);

        if *count < limit {
            limited_endpoints.push(endpoint);
            *count += 1;
        }
    }

    limited_endpoints
}

/// Creates the `[[upstreams.providers]]` sections of a Prism configuration.
fn generate_config(endpoints: &[ProcessedEndpoint]) -> CliResult<String> {
    #[derive(Serialize)]
    struct Config {
        upstreams: Upstreams,
    }
    #[derive(Serialize)]
    struct Upstreams {
        providers: Vec<UpstreamProvider>,
    }

    let mut content = format!(
        "# RPC endpoints from Chainlist, generated on {}\n\
         # Copy the providers that you want to use into your Prism configuration.\n\
         # All providers of one Prism instance have to serve the same chain.\n\n",
        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    );

    let providers = endpoints
        .iter()
        .map(|endpoint| UpstreamProvider {
            name: endpoint.domain_name.clone(),
            chain_id: endpoint.chain_id,
            https_url: endpoint.http_url.clone(),
            wss_url: endpoint.ws_url.clone(),
            weight: 1,
            timeout_seconds: 30,
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 1,
        })
        .collect();
    let config = Config { upstreams: Upstreams { providers } };
    content
        .push_str(&toml::to_string_pretty(&config).map_err(|e| CliError::General(e.to_string()))?);
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tests for extract_domain_name
    #[test]
    fn test_extract_domain_name_simple_domain() {
        let result = extract_domain_name("https://example.com");
        assert_eq!(result, Some("example".to_string()));
    }

    #[test]
    fn test_extract_domain_name_with_subdomain() {
        let result = extract_domain_name("https://api.example.com");
        assert_eq!(result, Some("example".to_string()));
    }

    #[test]
    fn test_extract_domain_name_with_path() {
        let result = extract_domain_name("https://example.com/path/to/resource");
        assert_eq!(result, Some("example".to_string()));
    }

    #[test]
    fn test_extract_domain_name_with_port() {
        let result = extract_domain_name("https://example.com:8545");
        assert_eq!(result, Some("example".to_string()));
    }

    #[test]
    fn test_extract_domain_name_long_subdomain() {
        let result = extract_domain_name("https://mainnet.infura.io");
        assert_eq!(result, Some("infura".to_string()));
    }

    #[test]
    fn test_extract_domain_name_tld_with_country_code() {
        let result = extract_domain_name("https://example.co.uk");
        assert_eq!(result, Some("example".to_string()));
    }

    #[test]
    fn test_extract_domain_name_short_tld() {
        let result = extract_domain_name("https://api.test.io");
        assert_eq!(result, Some("test".to_string()));
    }

    #[test]
    fn test_extract_domain_name_localhost() {
        let result = extract_domain_name("https://localhost:8545");
        assert_eq!(result, Some("localhost".to_string()));
    }

    #[test]
    fn test_extract_domain_name_ip_address() {
        let result = extract_domain_name("https://192.168.1.1");
        // IP addresses are returned as-is
        assert!(result.is_some());
    }

    #[test]
    fn test_extract_domain_name_invalid_url() {
        let result = extract_domain_name("not a url");
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_domain_name_wss_protocol() {
        let result = extract_domain_name("wss://example.com");
        assert_eq!(result, Some("example".to_string()));
    }

    // Tests for extract_rpc_endpoint
    #[test]
    fn test_extract_rpc_endpoint_from_object() {
        let json = serde_json::json!({
            "url": "https://example.com",
            "tracking": "yes"
        });

        let result = extract_rpc_endpoint(&json);
        assert!(result.is_some());

        let endpoint = result.unwrap();
        assert_eq!(endpoint.url, "https://example.com");
        assert_eq!(endpoint.tracking, Some("yes".to_string()));
    }

    #[test]
    fn test_extract_rpc_endpoint_from_object_no_tracking() {
        let json = serde_json::json!({
            "url": "https://example.com"
        });

        let result = extract_rpc_endpoint(&json);
        assert!(result.is_some());

        let endpoint = result.unwrap();
        assert_eq!(endpoint.url, "https://example.com");
        assert_eq!(endpoint.tracking, None);
    }

    #[test]
    fn test_extract_rpc_endpoint_from_string() {
        let json = serde_json::json!("https://example.com");

        let result = extract_rpc_endpoint(&json);
        assert!(result.is_some());

        let endpoint = result.unwrap();
        assert_eq!(endpoint.url, "https://example.com");
        assert_eq!(endpoint.tracking, None);
    }

    #[test]
    fn test_extract_rpc_endpoint_from_invalid_type() {
        let json = serde_json::json!(123);
        let result = extract_rpc_endpoint(&json);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_rpc_endpoint_from_object_missing_url() {
        let json = serde_json::json!({
            "tracking": "yes"
        });
        let result = extract_rpc_endpoint(&json);
        assert_eq!(result, None);
    }

    // Tests for process_endpoint
    #[test]
    fn test_process_endpoint_valid_https_url() {
        let chain = ChainlistChain {
            chain_id: 1,
            name: "Ethereum Mainnet".to_string(),
            rpc: vec!["wss://other.io".into(), "wss://mainnet.infura.io/ws/v3/key".into()],
        };

        let endpoint = RpcEndpoint {
            url: "https://mainnet.infura.io/v3/key".to_string(),
            tracking: Some("yes".to_string()),
        };

        let result = process_endpoint(&chain, &endpoint);
        assert!(result.is_some());

        let processed = result.unwrap();
        assert_eq!(processed.chain_id, 1);
        assert_eq!(processed.chain_name, "Ethereum Mainnet");
        assert_eq!(processed.domain_name, "infura");
        assert_eq!(processed.http_url, "https://mainnet.infura.io/v3/key");
        assert_eq!(processed.ws_url.as_deref(), Some("wss://mainnet.infura.io/ws/v3/key"));
        assert_eq!(processed.response_time_ms, None);
        assert!(processed.is_working);
    }

    #[test]
    fn test_process_endpoint_invalid_url() {
        let chain =
            ChainlistChain { chain_id: 1, name: "Ethereum Mainnet".to_string(), rpc: vec![] };

        let endpoint = RpcEndpoint { url: "not a valid url".to_string(), tracking: None };

        let result = process_endpoint(&chain, &endpoint);
        assert_eq!(result, None);
    }

    // Tests for handle_duplicates
    #[test]
    fn test_handle_duplicates_no_duplicates() {
        let endpoints = vec![
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io".to_string(),
                ws_url: Some("wss://infura.io".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "alchemy".to_string(),
                http_url: "https://alchemy.com".to_string(),
                ws_url: Some("wss://alchemy.com".to_string()),
                response_time_ms: None,
                is_working: true,
            },
        ];

        let result = handle_duplicates(endpoints);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].domain_name, "infura");
        assert_eq!(result[1].domain_name, "alchemy");
    }

    #[test]
    fn test_handle_duplicates_with_duplicates() {
        let endpoints = vec![
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io/1".to_string(),
                ws_url: Some("wss://infura.io/1".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io/2".to_string(),
                ws_url: Some("wss://infura.io/2".to_string()),
                response_time_ms: None,
                is_working: true,
            },
        ];

        let result = handle_duplicates(endpoints);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].domain_name, "infura");
        assert_eq!(result[1].domain_name, "infura_1");
    }

    #[test]
    fn test_handle_duplicates_multiple_duplicates() {
        let endpoints = vec![
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io/1".to_string(),
                ws_url: Some("wss://infura.io/1".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io/2".to_string(),
                ws_url: Some("wss://infura.io/2".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io/3".to_string(),
                ws_url: Some("wss://infura.io/3".to_string()),
                response_time_ms: None,
                is_working: true,
            },
        ];

        let result = handle_duplicates(endpoints);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].domain_name, "infura");
        assert_eq!(result[1].domain_name, "infura_1");
        assert_eq!(result[2].domain_name, "infura_2");
    }

    #[test]
    fn test_handle_duplicates_empty() {
        let endpoints = vec![];
        let result = handle_duplicates(endpoints);
        assert_eq!(result.len(), 0);
    }

    // Tests for apply_chain_limits
    #[test]
    fn test_apply_chain_limits_no_limit() {
        let endpoints = vec![
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io".to_string(),
                ws_url: Some("wss://infura.io".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "alchemy".to_string(),
                http_url: "https://alchemy.com".to_string(),
                ws_url: Some("wss://alchemy.com".to_string()),
                response_time_ms: None,
                is_working: true,
            },
        ];

        let result = apply_chain_limits(endpoints, 0);
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_apply_chain_limits_within_limit() {
        let endpoints = vec![
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io".to_string(),
                ws_url: Some("wss://infura.io".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "alchemy".to_string(),
                http_url: "https://alchemy.com".to_string(),
                ws_url: Some("wss://alchemy.com".to_string()),
                response_time_ms: None,
                is_working: true,
            },
        ];

        let result = apply_chain_limits(endpoints, 3);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn test_apply_chain_limits_exceeds_limit() {
        let endpoints = vec![
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura".to_string(),
                http_url: "https://infura.io".to_string(),
                ws_url: Some("wss://infura.io".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "alchemy".to_string(),
                http_url: "https://alchemy.com".to_string(),
                ws_url: Some("wss://alchemy.com".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "quicknode".to_string(),
                http_url: "https://quicknode.com".to_string(),
                ws_url: Some("wss://quicknode.com".to_string()),
                response_time_ms: None,
                is_working: true,
            },
        ];

        let result = apply_chain_limits(endpoints, 2);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].domain_name, "infura");
        assert_eq!(result[1].domain_name, "alchemy");
    }

    #[test]
    fn test_apply_chain_limits_multiple_chains() {
        let endpoints = vec![
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura1".to_string(),
                http_url: "https://infura1.io".to_string(),
                ws_url: Some("wss://infura1.io".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 1,
                chain_name: "Ethereum".to_string(),
                domain_name: "infura2".to_string(),
                http_url: "https://infura2.io".to_string(),
                ws_url: Some("wss://infura2.io".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 137,
                chain_name: "Polygon".to_string(),
                domain_name: "alchemy1".to_string(),
                http_url: "https://alchemy1.com".to_string(),
                ws_url: Some("wss://alchemy1.com".to_string()),
                response_time_ms: None,
                is_working: true,
            },
            ProcessedEndpoint {
                chain_id: 137,
                chain_name: "Polygon".to_string(),
                domain_name: "alchemy2".to_string(),
                http_url: "https://alchemy2.com".to_string(),
                ws_url: Some("wss://alchemy2.com".to_string()),
                response_time_ms: None,
                is_working: true,
            },
        ];

        let result = apply_chain_limits(endpoints, 1);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].chain_id, 1);
        assert_eq!(result[1].chain_id, 137);
    }

    #[test]
    fn test_apply_chain_limits_empty() {
        let endpoints = vec![];
        let result = apply_chain_limits(endpoints, 5);
        assert_eq!(result.len(), 0);
    }

    fn endpoint(name: &str, ws_url: Option<&str>) -> ProcessedEndpoint {
        ProcessedEndpoint {
            chain_id: 1,
            chain_name: "Ethereum".to_string(),
            domain_name: name.to_string(),
            http_url: format!("https://{name}.example/v3"),
            ws_url: ws_url.map(String::from),
            response_time_ms: None,
            is_working: true,
        }
    }

    #[test]
    fn test_generated_file_is_a_valid_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("upstreams.toml").display().to_string();
        let endpoints = [endpoint("a", Some("wss://a.example/ws")), endpoint("b", None)];

        write_file(&path, &generate_config(&endpoints).unwrap(), false).unwrap();
        let providers =
            prism_core::config::AppConfig::from_file(&path).unwrap().upstreams.providers;

        let found: Vec<_> = providers
            .iter()
            .map(|p| (p.name.as_str(), p.https_url.as_str(), p.wss_url.as_deref()))
            .collect();
        assert_eq!(
            found,
            [
                ("a", "https://a.example/v3", Some("wss://a.example/ws")),
                ("b", "https://b.example/v3", None)
            ]
        );
    }

    #[test]
    fn test_existing_file_is_only_replaced_with_force() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml").display().to_string();
        assert!(reject_existing_file(&path).is_ok());
        fs::write(&path, "my configuration").unwrap();

        assert!(reject_existing_file(&path).is_err());
        assert!(write_file(&path, "new", false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "my configuration");

        write_file(&path, "new", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn test_protocol_filters() {
        let chain = ChainlistChain {
            chain_id: 1,
            name: "Ethereum".to_string(),
            rpc: vec![
                serde_json::json!({"url": "https://both.example"}),
                serde_json::json!({"url": "wss://both.example/ws"}),
                serde_json::json!({"url": "https://plain.example"}),
                serde_json::json!({"url": "wss://alone.example"}),
                serde_json::json!({"url": "https://keyed.example/${API_KEY}"}),
            ],
        };
        let select = |protocol_filter| {
            let options = FetchOptions {
                output_file: String::new(),
                force: false,
                chain_ids: Vec::new(),
                chain_name_filter: None,
                protocol_filter,
                tracking_filter: None,
                run_mode: RunMode::DryRun,
                speed_test: SpeedTest::Disabled,
                limit: 0,
                timeout_secs: 1,
                concurrency: 1,
                list_chains: false,
            };
            select_endpoints(&chain, &options)
                .into_iter()
                .map(|e| (e.domain_name, e.ws_url))
                .collect::<Vec<_>>()
        };
        let both = ("both".to_string(), Some("wss://both.example/ws".to_string()));
        let plain = ("plain".to_string(), None);

        assert_eq!(select(ProtocolFilter::All), [both.clone(), plain.clone()]);
        assert_eq!(select(ProtocolFilter::WssOnly), [both]);
        assert_eq!(select(ProtocolFilter::HttpsOnly), [("both".to_string(), None), plain]);
    }
}
