//! Config export handler.

#![allow(clippy::missing_errors_doc)]

use axum::{
    extract::{rejection::JsonRejection, ConnectInfo, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use utoipa::ToSchema;

use crate::admin::{audit, AdminState};
use prism_core::{
    auth::AuthenticatedKey,
    config::{
        escape_variables, AdminConfig, AppConfig, AuthConfig, CacheConfig, HealthCheckConfig,
        LoggingConfig, MetricsConfig, ServerConfig, UpstreamProvider, UpstreamsConfig,
    },
    light_client::LightClientConfig,
    upstream::{ConsensusConfig, DynamicUpstreamConfig, HedgeConfig, ScoringConfig},
    utils::{mask_url, mask_variables, MASKED},
    verification::VerificationConfig,
};

/// Query parameters for config export.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConfigExportQuery {
    /// Export format: "toml" or "json". Defaults to "toml".
    #[serde(default = "default_format")]
    pub format: String,

    /// Include unmasked secrets (credentials in URLs and the admin token). Defaults to false.
    /// The admin token stays masked if the request uses an API key.
    #[serde(default, alias = "include_secrets")]
    pub include_secrets: bool,

    /// Export only dynamic/runtime upstreams. Defaults to false.
    #[serde(default, alias = "dynamic_only")]
    pub dynamic_only: bool,
}

fn default_format() -> String {
    "toml".to_string()
}

/// Full configuration export including static config and dynamic upstreams.
///
/// This structure mirrors `AppConfig` but is designed for serialization
/// and can merge dynamically-added upstreams with static config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigExport {
    /// Deployment environment.
    pub environment: String,

    /// HTTP server configuration.
    pub server: ServerConfig,

    /// Upstream RPC provider configuration (merged static + runtime).
    pub upstreams: UpstreamsConfig,

    /// Cache system configuration.
    pub cache: CacheConfig,

    /// Health check configuration.
    pub health_check: HealthCheckConfig,

    /// API key authentication configuration.
    pub auth: AuthConfig,

    /// Prometheus metrics configuration.
    pub metrics: MetricsConfig,

    /// Logging configuration.
    pub logging: LoggingConfig,

    /// Admin API configuration.
    pub admin: AdminConfig,

    /// Request hedging configuration.
    pub hedging: HedgeConfig,

    /// Multi-factor scoring configuration.
    pub scoring: ScoringConfig,

    /// Consensus and data validation configuration.
    pub consensus: ConsensusConfig,

    /// Whether answers are checked against their hashes.
    pub verification: VerificationConfig,

    /// Whether the blocks of Ethereum mainnet are proven.
    pub light_client: LightClientConfig,
}

impl ConfigExport {
    /// Creates a config export from the application config and dynamic upstreams.
    ///
    /// # Arguments
    ///
    /// * `app_config` - Reference to the application configuration
    /// * `dynamic_upstreams` - List of dynamically-added upstreams
    /// * `include_secrets` - Whether to include credentials in URLs and the admin token
    /// * `dynamic_only` - Whether to export only dynamic upstreams
    fn from_app_config(
        app_config: &AppConfig,
        dynamic_upstreams: Vec<DynamicUpstreamConfig>,
        include_secrets: bool,
        dynamic_only: bool,
    ) -> Self {
        // Build upstream providers list
        let mut providers = if dynamic_only {
            // Only include dynamic upstreams
            Vec::new()
        } else {
            // Start with config-based upstreams
            app_config.upstreams.providers.clone()
        };

        // Add dynamic upstreams, converting from DynamicUpstreamConfig to UpstreamProvider
        for dynamic_upstream in dynamic_upstreams {
            if !dynamic_upstream.enabled {
                continue; // Skip disabled dynamic upstreams
            }

            providers.push(UpstreamProvider {
                name: dynamic_upstream.name,
                chain_id: dynamic_upstream.chain_id,
                https_url: dynamic_upstream.url,
                wss_url: dynamic_upstream.ws_url,
                weight: dynamic_upstream.weight,
                timeout_seconds: dynamic_upstream.timeout_seconds,
                circuit_breaker_threshold: DynamicUpstreamConfig::CIRCUIT_BREAKER_THRESHOLD,
                circuit_breaker_timeout_seconds:
                    DynamicUpstreamConfig::CIRCUIT_BREAKER_TIMEOUT_SECONDS,
            });
        }

        let mut admin = app_config.admin.clone();
        let mut auth = app_config.auth.clone();
        let mut light_client = app_config.light_client.clone();
        if !include_secrets {
            auth.database_url = mask_variables(&auth.database_url);
            admin.prometheus_url = admin.prometheus_url.as_deref().map(mask_url);
            for url in light_client.beacon_urls.iter_mut().chain(&mut light_client.checkpoint_urls)
            {
                *url = mask_url(url);
            }
            for provider in &mut providers {
                provider.https_url = mask_url(&provider.https_url);
                if let Some(ref ws_url) = provider.wss_url {
                    provider.wss_url = Some(mask_url(ws_url));
                }
            }
        }

        let mut export = Self {
            environment: app_config.environment.clone(),
            server: app_config.server.clone(),
            upstreams: UpstreamsConfig { providers, ..app_config.upstreams.clone() },
            cache: app_config.cache.clone(),
            health_check: app_config.health_check.clone(),
            auth,
            metrics: app_config.metrics.clone(),
            logging: app_config.logging.clone(),
            admin,
            hedging: app_config.hedging.clone(),
            scoring: app_config.scoring.clone(),
            consensus: app_config.consensus.clone(),
            verification: app_config.verification.clone(),
            light_client,
        };
        if !include_secrets {
            export.hide_admin_token();
        }
        export
    }

    fn hide_admin_token(&mut self) {
        if let Some(token) = &mut self.admin.admin_token {
            *token = MASKED.to_string();
        }
    }

    /// Writes the export as `json` or `toml`.
    ///
    /// With secrets, a `${` in a value is escaped, so that the export can be loaded as it is.
    /// Without them, `${NAME}` stays, because it is the name of a variable.
    fn render(&self, format: &str, include_secrets: bool) -> Result<String, String> {
        let text = if format == "json" {
            serde_json::to_string_pretty(self).map_err(|e| e.to_string())?
        } else {
            toml::to_string_pretty(self).map_err(|e| e.to_string())?
        };
        Ok(if include_secrets {
            escape_variables(&text)
        } else {
            text
        })
    }
}

/// GET /admin/config/export
///
/// Exports the full configuration including both static config and dynamic upstreams.
/// Supports TOML and JSON formats with optional secret masking.
#[utoipa::path(
    get,
    path = "/admin/config/export",
    tag = "Config",
    params(
        ("format" = Option<String>, Query, description = "Export format: 'toml' or 'json' (default: toml)"),
        ("includeSecrets" = Option<bool>, Query, description = "Include unmasked secrets, except for the admin token if the request uses an API key (default: false)"),
        ("dynamicOnly" = Option<bool>, Query, description = "Export only dynamic/runtime upstreams (default: false)")
    ),
    responses(
        (status = 200, description = "Configuration exported successfully"),
        (status = 400, description = "Invalid export format"),
        (status = 500, description = "Configuration serialization failed")
    )
)]
pub async fn export_config(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    api_key: Option<Extension<AuthenticatedKey>>,
    Query(query): Query<ConfigExportQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);

    // Validate format
    if query.format != "toml" && query.format != "json" {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Invalid format '{}'. Supported formats: 'toml', 'json'", query.format),
        ));
    }

    let key_name = api_key.as_ref().map(|Extension(key)| key.name.as_str());
    if query.include_secrets {
        audit::log_export("config", "secrets", Some(addr), key_name);
    }
    tracing::info!(
        correlation_id = ?correlation_id,
        format = %query.format,
        include_secrets = query.include_secrets,
        dynamic_only = query.dynamic_only,
        "config export requested"
    );

    // Get dynamic upstreams from the registry
    let dynamic_registry = state.proxy_engine.get_upstream_manager().get_dynamic_registry();
    let dynamic_upstreams = dynamic_registry.list_all();

    // Weights can be changed without a restart
    let mut config = AppConfig::clone(&state.config);
    for upstream in state.proxy_engine.get_upstream_manager().get_all_upstreams().iter() {
        let mut providers = config.upstreams.providers.iter_mut();
        if let Some(provider) = providers.find(|provider| *provider.name == *upstream.config().name)
        {
            provider.weight = upstream.weight();
        }
    }

    // Build the merged config
    let mut config_export = ConfigExport::from_app_config(
        &config,
        dynamic_upstreams,
        query.include_secrets,
        query.dynamic_only,
    );
    if api_key.is_some() {
        // The token has no expiry and cannot be revoked, unlike the key
        config_export.hide_admin_token();
    }

    let content_type = if query.format == "json" {
        "application/json"
    } else {
        "application/toml"
    };
    let text = config_export.render(&query.format, query.include_secrets).map_err(|e| {
        tracing::error!(
            correlation_id = ?correlation_id,
            format = %query.format,
            error = %e,
            "failed to serialize config"
        );
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize config to {}: {e}", query.format.to_uppercase()),
        )
    })?;

    Ok((StatusCode::OK, [("Content-Type", content_type)], text))
}

/// Request body for config persist endpoint.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct PersistConfigRequest {
    /// No longer supported. The file is the setting `admin.dynamic_upstreams_file`.
    #[serde(default)]
    pub path: Option<String>,
}

/// Response for config persist operation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PersistConfigResponse {
    pub success: bool,
    pub upstreams_persisted: usize,
    pub path: String,
}

/// Rejects requests that want to choose the file. A body is not needed.
fn check_persist_request(
    body: Result<Json<Option<PersistConfigRequest>>, JsonRejection>,
) -> Result<(), String> {
    match body {
        Ok(Json(Some(PersistConfigRequest { path: Some(_) }))) => {
            Err("The path cannot be chosen. Use the setting admin.dynamic_upstreams_file"
                .to_string())
        }
        // Most clients do not set this content type if they send no body
        Ok(_) | Err(JsonRejection::MissingJsonContentType(_)) => Ok(()),
        Err(rejection) => Err(rejection.body_text()),
    }
}

/// POST /admin/config/persist
///
/// Stores the dynamic upstreams in the file from the setting `admin.dynamic_upstreams_file`. This
/// also happens after every change, so it is only needed if the file could not be written before.
#[utoipa::path(
    post,
    path = "/admin/config/persist",
    tag = "Config",
    request_body(content = Option<PersistConfigRequest>, description = "Not needed"),
    responses(
        (status = 200, description = "Dynamic upstreams persisted successfully", body = PersistConfigResponse),
        (status = 400, description = "The request contains a path, or no file is configured"),
        (status = 500, description = "Failed to persist configuration")
    )
)]
pub async fn persist_config(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    body: Result<Json<Option<PersistConfigRequest>>, JsonRejection>,
) -> Result<Json<PersistConfigResponse>, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);

    check_persist_request(body).map_err(|reason| (StatusCode::BAD_REQUEST, reason))?;

    let registry = state.proxy_engine.get_upstream_manager().get_dynamic_registry();
    let Some(path) = registry.storage_path().map(|path| path.display().to_string()) else {
        let reason = "The setting admin.dynamic_upstreams_file is empty";
        return Err((StatusCode::BAD_REQUEST, reason.to_string()));
    };
    registry.save_to_disk().map_err(|e| {
        tracing::error!(
            correlation_id = ?correlation_id,
            error = %e,
            path = %path,
            "failed to store dynamic upstreams"
        );
        (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to write '{path}': {e}"))
    })?;

    let upstreams_persisted = registry.list_all().len();
    audit::log_update("dynamic_upstreams_file", &path, Some(addr), None);
    tracing::info!(
        correlation_id = ?correlation_id,
        path = %path,
        upstreams_persisted,
        "dynamic upstreams persisted"
    );

    Ok(Json(PersistConfigResponse { success: true, upstreams_persisted, path }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        extract::{FromRequest, Request},
    };

    #[test]
    fn test_export_accepts_both_spellings_of_its_parameters() {
        for query in
            ["includeSecrets=true&dynamicOnly=true", "include_secrets=true&dynamic_only=true"]
        {
            let uri = format!("/admin/config/export?{query}").parse().expect("valid URI");
            let Query(query) = Query::<ConfigExportQuery>::try_from_uri(&uri).expect("valid query");
            assert!(query.include_secrets && query.dynamic_only);
        }
    }

    #[tokio::test]
    async fn test_persist_needs_no_body_and_rejects_a_path() {
        let check = |content_type: Option<&'static str>, body: &'static str| async move {
            let mut request = Request::builder().method("POST");
            if let Some(content_type) = content_type {
                request = request.header("Content-Type", content_type);
            }
            let request = request.body(Body::from(body)).expect("valid request");
            check_persist_request(Json::from_request(request, &()).await)
        };

        assert_eq!(check(None, "").await, Ok(()));
        assert_eq!(check(Some("application/x-www-form-urlencoded"), "").await, Ok(()));
        for body in ["null", "{}", r#"{"path": null}"#] {
            assert_eq!(check(Some("application/json"), body).await, Ok(()), "{body}");
        }
        for body in [r#"{"path": "config.toml"}"#, "no JSON"] {
            assert!(check(Some("application/json"), body).await.is_err(), "{body}");
        }
    }

    #[test]
    fn test_export_contains_the_check_of_answers() {
        let mut config = AppConfig::default();
        config.verification.strict = true;
        let export = ConfigExport::from_app_config(&config, Vec::new(), false, false);
        let export = toml::to_string_pretty(&export).expect("TOML");
        assert!(
            export
                .contains("[verification]\nenabled = true\nstrict = true\nstate_proofs = false\nreceipts = false\n"),
            "{export}"
        );
    }

    #[test]
    fn test_export_contains_secrets_only_on_request() {
        let mut config = AppConfig::default();
        config.upstreams.providers[0].https_url = "https://a.io/provider-key-123456789/".into();
        config.upstreams.providers[0].wss_url = Some("wss://ws-user-key@a.io/".into());
        config.admin.admin_token = Some("secret-admin-token".into());
        config.admin.prometheus_url = Some("http://me:prom-password@localhost:9090".into());
        config.light_client.beacon_urls = vec!["https://a.io/beacon-key-123456789012/".into()];
        let expected = [
            ("beacon_urls", "beacon-key-123456789012"),
            ("https_url", "provider-key-123456789"),
            ("wss_url", "ws-user-key"),
            ("admin_token", "secret-admin-token"),
            ("prometheus_url", "prom-password"),
        ];

        let export = |include_secrets| {
            let export = ConfigExport::from_app_config(&config, Vec::new(), include_secrets, false);
            [
                toml::to_string_pretty(&export).expect("TOML"),
                serde_json::to_string_pretty(&export).expect("JSON"),
            ]
        };
        assert!(export(false).iter().all(|text| text.contains("max_response_size_mb")));
        for (field, value) in expected {
            assert!(export(false).iter().all(|text| !text.contains(value)), "{field} is exported");
            assert!(export(true).iter().all(|text| text.contains(value)), "{field} is missing");
        }
    }

    #[test]
    fn test_export_does_not_contain_values_of_variables() {
        let directory = tempfile::tempdir().expect("directory");
        let load = |name: &str, content: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, content).expect("written file");
            AppConfig::from_existing_file(&path).expect("valid configuration")
        };
        // Cargo sets this variable. Its value does not look like a key
        let config = load(
            "config.toml",
            "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\n\
             https_url = \"https://a.io/v2/${CARGO_PKG_NAME}?a=$${b}\"\n\
             wss_url = \"wss://a.io/v2/${CARGO_PKG_NAME}\"\n\
             [auth]\ndatabase_url = \"sqlite://db/${CARGO_PKG_NAME}.db\"\n\
             [admin]\nadmin_token = \"token-${CARGO_PKG_NAME}\"\n\
             prometheus_url = \"http://me:${CARGO_PKG_NAME}@localhost:9090\"\n",
        );
        let value = env!("CARGO_PKG_NAME");
        assert_eq!(
            config.upstreams.providers[0].https_url,
            format!("https://a.io/v2/{value}?a=${{b}}")
        );

        for format in ["toml", "json"] {
            let export = |include_secrets| {
                ConfigExport::from_app_config(&config, Vec::new(), include_secrets, false)
                    .render(format, include_secrets)
                    .expect("export")
            };

            let masked = export(false);
            assert!(masked.contains("https://a.io/v2/${CARGO_PKG_NAME}"), "{masked}");
            assert!(masked.contains("sqlite://db/${CARGO_PKG_NAME}.db"), "{masked}");
            for secret in [
                format!("/v2/{value}"),
                format!("db/{value}"),
                format!("token-{value}"),
                format!("me:{value}"),
            ] {
                assert!(!masked.contains(&secret), "{masked}");
            }

            let loaded = load(&format!("export.{format}"), &export(true));
            assert_eq!(
                loaded.upstreams.providers[0].https_url,
                config.upstreams.providers[0].https_url
            );
            assert_eq!(loaded.admin.admin_token, config.admin.admin_token);
        }
    }
}
