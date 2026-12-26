use chrono::{Duration, Utc};
use clap::Subcommand;
use prettytable::{row, Table};
use prism_core::auth::{
    api_key::ApiKey,
    repository::{ApiKeyRepository, SqliteRepository, UsageStats},
    ApiKeyScope, AuthError,
};
use std::collections::BTreeMap;

/// Reads the `--scope` argument.
fn parse_scope(value: &str) -> Result<ApiKeyScope, String> {
    value.parse().map_err(|()| "use rpc, admin or full".to_string())
}

/// New daily limit of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DailyLimit {
    Unlimited,
    Requests(i64),
}

/// Reads the `--daily-limit` argument of `update-limits`.
fn parse_daily_limit(value: &str) -> Result<DailyLimit, String> {
    if value == "unlimited" {
        return Ok(DailyLimit::Unlimited);
    }
    match value.parse() {
        Ok(requests) if requests >= 1 => Ok(DailyLimit::Requests(requests)),
        _ => Err("use a number of at least 1, or unlimited".to_string()),
    }
}

/// Reads the `--methods` argument. An empty list means that the key may use all methods.
fn parse_methods(value: Option<&str>) -> Result<Vec<String>, AuthError> {
    match value.map(str::trim) {
        None | Some("") => Ok(Vec::new()),
        Some(list) => ApiKey::normalize_methods(list.trim_end_matches(',').split(',')),
    }
}

#[derive(Subcommand)]
pub enum AuthCommands {
    /// Create a new API key
    Create {
        #[arg(short, long)]
        name: String,

        #[arg(short, long)]
        description: Option<String>,

        /// Requests that can be made at once
        #[arg(long, default_value = "100", value_parser = clap::value_parser!(u32).range(1..))]
        rate_limit: u32,

        /// Requests per second that can be made permanently
        #[arg(long, default_value = "10", value_parser = clap::value_parser!(u32).range(1..))]
        refill_rate: u32,

        /// Requests per day (default: unlimited)
        #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
        daily_limit: Option<i64>,

        #[arg(long, value_parser = clap::value_parser!(i64).range(1..=36500))]
        expires_in_days: Option<i64>,

        /// What the key gives access to: rpc, admin (admin API) or full (both)
        #[arg(long, default_value = "rpc", value_parser = parse_scope)]
        scope: ApiKeyScope,

        /// Comma-separated list of allowed methods (default: all)
        #[arg(short, long)]
        methods: Option<String>,
    },

    /// List all API keys
    List {
        #[arg(long)]
        show_expired: bool,
    },

    /// Revoke an API key
    Revoke {
        #[arg(short, long)]
        name: String,
    },

    /// Update limits of a key. Limits that are not given stay as they are
    #[command(group = clap::ArgGroup::new("limits").required(true).multiple(true))]
    UpdateLimits {
        #[arg(short, long)]
        name: String,

        /// Requests that can be made at once
        #[arg(long, group = "limits", value_parser = clap::value_parser!(u32).range(1..))]
        rate_limit: Option<u32>,

        /// Requests per second that can be made permanently
        #[arg(long, group = "limits", value_parser = clap::value_parser!(u32).range(1..))]
        refill_rate: Option<u32>,

        /// Requests per day, or "unlimited"
        #[arg(long, group = "limits", value_parser = parse_daily_limit)]
        daily_limit: Option<DailyLimit>,
    },

    /// Show usage statistics
    Stats {
        /// Only show this key
        #[arg(short, long)]
        name: Option<String>,

        /// Number of days to include, counting today
        #[arg(long, default_value = "7", value_parser = clap::value_parser!(i64).range(1..=36500))]
        days: i64,
    },
}

pub async fn handle_auth_command(
    command: AuthCommands,
    repo: SqliteRepository,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        AuthCommands::Create {
            name,
            description,
            rate_limit,
            refill_rate,
            daily_limit,
            expires_in_days,
            scope,
            methods,
        } => {
            let params = CreateKeyParams {
                name,
                description,
                rate_limit,
                refill_rate,
                daily_limit,
                expires_in_days,
                scope,
                methods,
            };
            handle_create_key(repo, params).await?;
        }

        AuthCommands::List { show_expired } => {
            handle_list_keys(repo, show_expired).await?;
        }

        AuthCommands::Revoke { name } => {
            repo.revoke(&name).await?;
            println!("[SUCCESS] API Key '{name}' has been revoked");
        }

        AuthCommands::UpdateLimits { name, rate_limit, refill_rate, daily_limit } => {
            handle_update_limits(repo, &name, rate_limit, refill_rate, daily_limit).await?;
        }

        AuthCommands::Stats { name, days } => {
            handle_stats(repo, name, days).await?;
        }
    }

    Ok(())
}

struct CreateKeyParams {
    name: String,
    description: Option<String>,
    rate_limit: u32,
    refill_rate: u32,
    daily_limit: Option<i64>,
    expires_in_days: Option<i64>,
    scope: ApiKeyScope,
    methods: Option<String>,
}

async fn handle_create_key(
    repo: SqliteRepository,
    params: CreateKeyParams,
) -> Result<(), Box<dyn std::error::Error>> {
    let allowed_methods = parse_methods(params.methods.as_deref())?;
    let raw_key = ApiKey::generate().unwrap_or_else(|e| {
        eprintln!("Failed to generate API key: {e}");
        std::process::exit(1);
    });
    let key_hash = ApiKey::hash_key(&raw_key).unwrap_or_else(|e| {
        eprintln!("Failed to hash API key: {e}");
        std::process::exit(1);
    });

    let expires_at = params.expires_in_days.map(|days| Utc::now() + Duration::days(days));

    // Compute blind index for timing-attack resistant lookups
    let blind_index = ApiKey::compute_blind_index(&raw_key);

    let api_key = ApiKey {
        id: 0,
        key_hash,
        blind_index,
        name: params.name.clone(),
        description: params.description,
        rate_limit_max_tokens: params.rate_limit,
        rate_limit_refill_rate: params.refill_rate,
        daily_request_limit: params.daily_limit,
        daily_requests_used: 0,
        quota_reset_at: Utc::now() + Duration::days(1),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        last_used_at: None,
        is_active: true,
        expires_at,
        scope: params.scope,
    };

    repo.create(api_key, allowed_methods).await?;

    println!("[SUCCESS] API Key created successfully!");
    println!("Name: {}", params.name);
    println!("Key: {raw_key}");
    println!("[WARNING] Save this key securely - it cannot be retrieved later!");

    Ok(())
}

async fn handle_update_limits(
    repo: SqliteRepository,
    name: &str,
    rate_limit: Option<u32>,
    refill_rate: Option<u32>,
    daily_limit: Option<DailyLimit>,
) -> Result<(), Box<dyn std::error::Error>> {
    let key = repo
        .list_all()
        .await?
        .into_iter()
        .find(|key| key.name == name)
        .ok_or_else(|| AuthError::KeyNotFound(name.to_string()))?;

    let rate_limit = rate_limit.unwrap_or(key.rate_limit_max_tokens);
    let refill_rate = refill_rate.unwrap_or(key.rate_limit_refill_rate);
    let daily_limit = match daily_limit {
        None => key.daily_request_limit,
        Some(DailyLimit::Unlimited) => None,
        Some(DailyLimit::Requests(requests)) => Some(requests),
    };

    repo.update_rate_limits(name, rate_limit, refill_rate).await?;
    repo.update_daily_limit(name, daily_limit).await?;

    println!("[SUCCESS] Limits updated for key '{name}'");
    println!(
        "New limits: {rate_limit} tokens, {refill_rate} tokens/s, {} requests per day",
        daily_limit.map_or("unlimited".to_string(), |limit| limit.to_string())
    );

    Ok(())
}

async fn handle_list_keys(
    repo: SqliteRepository,
    show_expired: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let keys = repo.list_all().await?;

    let mut table = Table::new();
    table.add_row(row![
        "Name",
        "Active",
        "Scope",
        "Methods",
        "Rate Limit",
        "Daily Limit",
        "Used Today",
        "Expires",
        "Last Used"
    ]);

    for key in keys {
        if !show_expired && key.is_expired() {
            continue;
        }

        let methods = repo.get_methods(key.id).await?;
        table.add_row(row![
            key.name,
            if key.is_active {
                "[SUCCESS]"
            } else {
                "[ERROR]"
            },
            key.scope,
            if methods.is_empty() {
                "all".to_string()
            } else {
                methods.iter().map(|m| m.method_name.as_str()).collect::<Vec<_>>().join("\n")
            },
            format!("{}/{}/s", key.rate_limit_max_tokens, key.rate_limit_refill_rate),
            key.daily_request_limit.map_or("∞".to_string(), |l| l.to_string()),
            key.requests_in_window(),
            key.expires_at.map_or("Never".to_string(), |e| e.format("%Y-%m-%d").to_string()),
            key.last_used_at
                .map_or("Never".to_string(), |l| l.format("%Y-%m-%d %H:%M").to_string()),
        ]);
    }

    table.printstd();

    Ok(())
}

/// Usage of one method, summed over several days.
#[derive(Default, Debug, PartialEq, Eq)]
struct MethodTotal {
    requests: i64,
    errors: i64,
    latency_ms: i64,
}

fn sum_by_method(stats: &[UsageStats]) -> BTreeMap<&str, MethodTotal> {
    let mut totals: BTreeMap<&str, MethodTotal> = BTreeMap::new();
    for day in stats {
        let total = totals.entry(&day.method_name).or_default();
        total.requests += day.request_count;
        total.errors += day.error_count;
        total.latency_ms += day.total_latency_ms;
    }
    totals
}

async fn handle_stats(
    repo: SqliteRepository,
    name: Option<String>,
    days: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut keys = repo.list_all().await?;
    if let Some(name) = name {
        keys.retain(|key| key.name == name);
        if keys.is_empty() {
            return Err(AuthError::KeyNotFound(name).into());
        }
    }

    let mut table = Table::new();
    table.add_row(row!["Name", "Method", "Requests", "Errors", "Average Latency"]);

    let mut has_usage = false;
    for key in keys {
        // The repository counts the days before today
        let stats = repo.get_usage_stats(key.id, days - 1).await?;
        for (method, total) in sum_by_method(&stats) {
            has_usage = true;
            table.add_row(row![
                key.name,
                method,
                total.requests,
                total.errors,
                format!("{} ms", total.latency_ms / total.requests.max(1)),
            ]);
        }
    }

    println!("[INFO] Usage statistics for the last {days} days (UTC)");
    if has_usage {
        table.printstd();
    } else {
        println!("No requests");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auth_commands_enum_create_variant() {
        let cmd = AuthCommands::Create {
            name: "test-key".to_string(),
            description: Some("Test key".to_string()),
            rate_limit: 100,
            refill_rate: 10,
            daily_limit: Some(1000),
            expires_in_days: Some(30),
            scope: ApiKeyScope::Rpc,
            methods: Some("eth_blockNumber,eth_getLogs".to_string()),
        };

        match cmd {
            AuthCommands::Create {
                name,
                description,
                rate_limit,
                refill_rate,
                daily_limit,
                expires_in_days,
                scope,
                methods,
            } => {
                assert_eq!(scope, ApiKeyScope::Rpc);
                assert_eq!(name, "test-key");
                assert_eq!(description, Some("Test key".to_string()));
                assert_eq!(rate_limit, 100);
                assert_eq!(refill_rate, 10);
                assert_eq!(daily_limit, Some(1000));
                assert_eq!(expires_in_days, Some(30));
                assert_eq!(methods, Some("eth_blockNumber,eth_getLogs".to_string()));
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_auth_commands_enum_list_variant() {
        let cmd = AuthCommands::List { show_expired: true };

        match cmd {
            AuthCommands::List { show_expired } => {
                assert!(show_expired);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_auth_commands_enum_revoke_variant() {
        let cmd = AuthCommands::Revoke { name: "test-key".to_string() };

        match cmd {
            AuthCommands::Revoke { name } => {
                assert_eq!(name, "test-key");
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_auth_commands_enum_update_limits_variant() {
        let cmd = AuthCommands::UpdateLimits {
            name: "test-key".to_string(),
            rate_limit: Some(200),
            refill_rate: None,
            daily_limit: Some(DailyLimit::Unlimited),
        };

        match cmd {
            AuthCommands::UpdateLimits { name, rate_limit, refill_rate, daily_limit } => {
                assert_eq!(name, "test-key");
                assert_eq!(rate_limit, Some(200));
                assert_eq!(refill_rate, None);
                assert_eq!(daily_limit, Some(DailyLimit::Unlimited));
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_auth_commands_enum_stats_variant() {
        let cmd = AuthCommands::Stats { name: Some("test-key".to_string()), days: 14 };

        match cmd {
            AuthCommands::Stats { name, days } => {
                assert_eq!(name, Some("test-key".to_string()));
                assert_eq!(days, 14);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_auth_commands_create_with_minimal_fields() {
        let cmd = AuthCommands::Create {
            name: "minimal".to_string(),
            description: None,
            rate_limit: 100,
            refill_rate: 10,
            daily_limit: None,
            expires_in_days: None,
            scope: ApiKeyScope::default(),
            methods: None,
        };

        match cmd {
            AuthCommands::Create {
                name,
                description,
                daily_limit,
                expires_in_days,
                methods,
                ..
            } => {
                assert_eq!(name, "minimal");
                assert_eq!(description, None);
                assert_eq!(daily_limit, None);
                assert_eq!(expires_in_days, None);
                assert_eq!(methods, None);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_methods_default_to_all() {
        assert!(parse_methods(None).unwrap().is_empty());
        assert!(parse_methods(Some(" ")).unwrap().is_empty());
    }

    #[test]
    fn test_methods_are_trimmed_and_unique() {
        let methods = parse_methods(Some("eth_blockNumber , eth_getLogs,eth_blockNumber,"));
        assert_eq!(methods.unwrap(), ["eth_blockNumber", "eth_getLogs"]);
    }

    #[test]
    fn test_unknown_methods_are_rejected() {
        for list in ["eth_blocknumber", "eth_blockNumber,,eth_getLogs", ","] {
            assert!(
                matches!(parse_methods(Some(list)), Err(AuthError::UnsupportedMethod(_))),
                "{list:?} must not create a key"
            );
        }
    }

    #[test]
    fn test_daily_limit_argument() {
        assert_eq!(parse_daily_limit("unlimited"), Ok(DailyLimit::Unlimited));
        assert_eq!(parse_daily_limit("5"), Ok(DailyLimit::Requests(5)));
        for invalid in ["0", "-1", "many"] {
            assert!(parse_daily_limit(invalid).is_err());
        }
    }

    #[test]
    fn test_scope_argument() {
        assert_eq!(parse_scope("admin"), Ok(ApiKeyScope::Admin));
        assert!(parse_scope("root").is_err());
    }

    #[test]
    fn test_sum_by_method() {
        let day = |date: &str, method: &str, requests, errors| UsageStats {
            date: date.to_string(),
            method_name: method.to_string(),
            request_count: requests,
            total_latency_ms: requests * 5,
            error_count: errors,
        };
        let stats = [
            day("2025-01-02", "eth_call", 3, 1),
            day("2025-01-02", "eth_chainId", 2, 0),
            day("2025-01-01", "eth_call", 4, 1),
        ];

        let totals = sum_by_method(&stats);
        assert_eq!(totals["eth_call"], MethodTotal { requests: 7, errors: 2, latency_ms: 35 });
        assert_eq!(totals["eth_chainId"], MethodTotal { requests: 2, errors: 0, latency_ms: 10 });
    }
}
