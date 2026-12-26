//! API key management handlers for the admin API.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::cast_sign_loss)]

use crate::admin::{
    audit,
    types::{
        ApiKeyCreatedResponse, ApiKeyResponse, ApiKeyUsageResponse, CreateApiKeyRequest,
        DailyUsage, MethodUsage, UpdateApiKeyRequest,
    },
    AdminState,
};
use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use prism_core::auth::{
    api_key::{ApiKey, MethodPermission},
    repository::ApiKeyRepository,
    ApiKeyScope, AuthError,
};
use std::{collections::HashMap, net::SocketAddr};

/// Maximum length for API key names.
const MAX_API_KEY_NAME_LENGTH: usize = 128;
/// Minimum length for API key names.
const MIN_API_KEY_NAME_LENGTH: usize = 1;
/// Requests that can be made at once with a key, unless the request sets another limit.
const DEFAULT_RATE_LIMIT_MAX_TOKENS: u32 = 100;
/// Requests per second for a key, unless the request sets another limit.
const DEFAULT_RATE_LIMIT_REFILL_RATE: u32 = 10;

/// Error type for API key handler operations.
#[derive(Debug)]
pub enum ApiKeyError {
    AuthDisabled,
    NotFound,
    NameTaken(String),
    DatabaseError(String),
    KeyGenerationError(String),
    ValidationError(String),
}

impl IntoResponse for ApiKeyError {
    fn into_response(self) -> Response {
        match self {
            ApiKeyError::AuthDisabled => {
                (StatusCode::NOT_FOUND, "API key management is not available (auth disabled)")
                    .into_response()
            }
            ApiKeyError::NotFound => (StatusCode::NOT_FOUND, "API key not found").into_response(),
            ApiKeyError::NameTaken(name) => (
                StatusCode::CONFLICT,
                format!("An API key named '{name}' already exists. Revoked keys keep their name"),
            )
                .into_response(),
            ApiKeyError::DatabaseError(msg) | ApiKeyError::KeyGenerationError(msg) => {
                (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response()
            }
            ApiKeyError::ValidationError(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
        }
    }
}

impl From<AuthError> for ApiKeyError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::KeyNotFound(_) => Self::NotFound,
            AuthError::KeyNameTaken(name) => Self::NameTaken(name),
            AuthError::UnsupportedMethod(_) => Self::ValidationError(error.to_string()),
            _ => Self::DatabaseError(error.to_string()),
        }
    }
}

/// Makes RPC requests use the changed key immediately instead of the one they remember.
fn forget_key(state: &AdminState, id: i64) {
    if let Some(auth) = &state.api_key_auth {
        auth.forget(id);
    }
}

/// Writes the usage counted in memory to the database, so that responses include it.
async fn save_usage(state: &AdminState) {
    if let Some(auth) = &state.api_key_auth {
        auth.flush_usage().await;
    }
}

/// Returns the limits for a new key: burst size, requests per second and requests per day.
fn requested_limits(request: &CreateApiKeyRequest) -> Result<(u32, u32, Option<i64>), String> {
    let max_tokens = request.rate_limit_max_tokens.unwrap_or(DEFAULT_RATE_LIMIT_MAX_TOKENS);
    let refill_rate = request.rate_limit_refill_rate.unwrap_or(DEFAULT_RATE_LIMIT_REFILL_RATE);
    if max_tokens == 0 || refill_rate == 0 || request.daily_request_limit.is_some_and(|l| l < 1) {
        return Err("Limits must be at least 1".to_string());
    }
    Ok((max_tokens, refill_rate, request.daily_request_limit))
}

/// Validates an API key name.
///
/// # Errors
///
/// Returns an error if:
/// - The name is empty
/// - The name exceeds the maximum length
/// - The name contains invalid characters
fn validate_api_key_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("API key name cannot be empty".to_string());
    }
    if name.len() < MIN_API_KEY_NAME_LENGTH {
        return Err(format!(
            "API key name too short. Minimum length is {MIN_API_KEY_NAME_LENGTH} character(s)."
        ));
    }
    if name.len() > MAX_API_KEY_NAME_LENGTH {
        return Err(format!(
            "API key name too long. Maximum length is {MAX_API_KEY_NAME_LENGTH} characters."
        ));
    }
    // Allow alphanumeric, spaces, dashes, underscores
    if !name.chars().all(|c| c.is_alphanumeric() || c == ' ' || c == '-' || c == '_') {
        return Err(
            "API key name contains invalid characters. Only alphanumeric, spaces, dashes, and underscores are allowed."
                .to_string(),
        );
    }
    Ok(())
}

/// Converts an `ApiKey` and its methods into an `ApiKeyResponse`.
fn to_api_key_response(key: &ApiKey, methods: &[MethodPermission]) -> ApiKeyResponse {
    // Use the blind index for the prefix since we don't have the plaintext key
    // Check bounds before slicing to prevent panics
    let key_prefix = if key.blind_index.len() >= 8 {
        format!("rpc_{}...", &key.blind_index[..8])
    } else {
        format!("rpc_{}...", key.blind_index)
    };

    ApiKeyResponse {
        id: key.id,
        name: key.name.clone(),
        key_prefix,
        created_at: key.created_at.to_rfc3339(),
        last_used_at: key.last_used_at.map(|dt| dt.to_rfc3339()),
        revoked: !key.is_active,
        allowed_methods: methods.iter().map(|m| m.method_name.clone()).collect(),
        scope: key.scope.to_string(),
        rate_limit_max_tokens: key.rate_limit_max_tokens,
        rate_limit_refill_rate: key.rate_limit_refill_rate,
        daily_request_limit: key.daily_request_limit,
    }
}

/// GET /admin/apikeys - List all API keys.
#[utoipa::path(
    get,
    path = "/admin/apikeys",
    tag = "API Keys",
    responses(
        (status = 200, description = "List of API keys", body = Vec<ApiKeyResponse>),
        (status = 404, description = "API key management not available (auth disabled)"),
        (status = 500, description = "Database error")
    )
)]
pub async fn list_api_keys(
    State(state): State<AdminState>,
) -> Result<Json<Vec<ApiKeyResponse>>, ApiKeyError> {
    let repo = state.api_key_repo.as_ref().ok_or(ApiKeyError::AuthDisabled)?;
    save_usage(&state).await;

    let keys = repo.list_all().await?;

    let mut responses = Vec::new();
    for key in &keys {
        let methods = repo.get_methods(key.id).await?;
        responses.push(to_api_key_response(key, &methods));
    }

    Ok(Json(responses))
}

/// GET /admin/apikeys/:id - Get API key details by ID.
#[utoipa::path(
    get,
    path = "/admin/apikeys/{id}",
    tag = "API Keys",
    params(
        ("id" = i64, Path, description = "API key ID")
    ),
    responses(
        (status = 200, description = "API key details", body = ApiKeyResponse),
        (status = 404, description = "API key not found or auth disabled"),
        (status = 500, description = "Database error")
    )
)]
pub async fn get_api_key(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
) -> Result<Json<ApiKeyResponse>, ApiKeyError> {
    let repo = state.api_key_repo.as_ref().ok_or(ApiKeyError::AuthDisabled)?;
    save_usage(&state).await;

    // Find the key by ID
    let keys = repo.list_all().await?;

    let key = keys.iter().find(|k| k.id == id).ok_or(ApiKeyError::NotFound)?;

    let methods = repo.get_methods(key.id).await?;

    Ok(Json(to_api_key_response(key, &methods)))
}

/// POST /admin/apikeys - Create a new API key.
#[utoipa::path(
    post,
    path = "/admin/apikeys",
    tag = "API Keys",
    request_body = CreateApiKeyRequest,
    responses(
        (status = 200, description = "API key created (includes plaintext key - save it!)", body = ApiKeyCreatedResponse),
        (status = 400, description = "Invalid name, limit or method"),
        (status = 404, description = "API key management not available (auth disabled)"),
        (status = 409, description = "Another API key has this name"),
        (status = 500, description = "Database error or key generation failed")
    )
)]
pub async fn create_api_key(
    State(state): State<AdminState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(request): Json<CreateApiKeyRequest>,
) -> Result<Json<ApiKeyCreatedResponse>, ApiKeyError> {
    let repo = state.api_key_repo.as_ref().ok_or(ApiKeyError::AuthDisabled)?;

    // Validate API key name
    validate_api_key_name(&request.name).map_err(ApiKeyError::ValidationError)?;
    let (rate_limit_max_tokens, rate_limit_refill_rate, daily_request_limit) =
        requested_limits(&request).map_err(ApiKeyError::ValidationError)?;
    let methods = ApiKey::normalize_methods(request.allowed_methods.unwrap_or_default())?;

    // Generate a new API key
    let plaintext_key =
        ApiKey::generate().map_err(|e| ApiKeyError::KeyGenerationError(e.to_string()))?;

    // Hash the key for storage
    let key_hash = ApiKey::hash_key(&plaintext_key)
        .map_err(|e| ApiKeyError::KeyGenerationError(e.to_string()))?;

    // Compute the blind index
    let blind_index = ApiKey::compute_blind_index(&plaintext_key);

    let now = Utc::now();

    // Create the API key struct
    let api_key = ApiKey {
        id: 0, // Will be assigned by database
        key_hash,
        blind_index,
        name: request.name.clone(),
        description: None,
        rate_limit_max_tokens,
        rate_limit_refill_rate,
        daily_request_limit,
        daily_requests_used: 0,
        quota_reset_at: now + chrono::Duration::days(1),
        created_at: now,
        updated_at: now,
        last_used_at: None,
        is_active: true,
        expires_at: None,
        scope: ApiKeyScope::default(),
    };

    // Store in database
    repo.create(api_key, methods).await?;

    // Fetch the created key to get its assigned ID
    let created_key = repo
        .find_and_verify_key(&plaintext_key)
        .await?
        .ok_or_else(|| ApiKeyError::DatabaseError("Failed to retrieve created key".to_string()))?;

    // Audit log the API key creation (don't log the actual key)
    audit::log_create("api_key", created_key.id.to_string(), Some(addr));

    Ok(Json(ApiKeyCreatedResponse {
        id: created_key.id,
        name: created_key.name,
        key: plaintext_key,
        created_at: created_key.created_at.to_rfc3339(),
    }))
}

/// PUT /admin/apikeys/:id - Update an API key.
#[utoipa::path(
    put,
    path = "/admin/apikeys/{id}",
    tag = "API Keys",
    params(
        ("id" = i64, Path, description = "API key ID")
    ),
    request_body = UpdateApiKeyRequest,
    responses(
        (status = 200, description = "API key updated", body = ApiKeyResponse),
        (status = 400, description = "Invalid name or method"),
        (status = 404, description = "API key not found or auth disabled"),
        (status = 409, description = "Another API key has this name"),
        (status = 500, description = "Database error")
    )
)]
pub async fn update_api_key(
    State(state): State<AdminState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
    Json(request): Json<UpdateApiKeyRequest>,
) -> Result<Json<ApiKeyResponse>, ApiKeyError> {
    let repo = state.api_key_repo.as_ref().ok_or(ApiKeyError::AuthDisabled)?;

    // Validate API key name if provided
    if let Some(ref name) = request.name {
        validate_api_key_name(name).map_err(ApiKeyError::ValidationError)?;
    }
    let new_methods = request.allowed_methods.map(ApiKey::normalize_methods).transpose()?;

    // Find the key by ID
    let keys = repo.list_all().await?;

    let _key = keys.iter().find(|k| k.id == id).ok_or(ApiKeyError::NotFound)?;

    // Update name if provided
    if let Some(name) = &request.name {
        repo.update_name(id, name).await?;
    }

    // Update allowed methods if provided
    if let Some(methods) = &new_methods {
        repo.update_allowed_methods(id, Some(methods.clone())).await?;
    }

    forget_key(&state, id);

    // Audit log the update
    let mut changes = serde_json::Map::new();
    if let Some(name) = &request.name {
        changes.insert("name".to_string(), serde_json::json!(name));
    }
    if let Some(methods) = &new_methods {
        changes.insert("allowed_methods".to_string(), serde_json::json!(methods));
    }
    if !changes.is_empty() {
        audit::log_update(
            "api_key",
            id.to_string(),
            Some(addr),
            Some(serde_json::Value::Object(changes)),
        );
    }

    // Fetch the updated key
    let keys = repo.list_all().await?;
    let updated_key = keys.iter().find(|k| k.id == id).ok_or(ApiKeyError::NotFound)?;

    let methods = repo.get_methods(updated_key.id).await?;

    Ok(Json(to_api_key_response(updated_key, &methods)))
}

/// DELETE /admin/apikeys/:id - Revoke an API key.
#[utoipa::path(
    delete,
    path = "/admin/apikeys/{id}",
    tag = "API Keys",
    params(
        ("id" = i64, Path, description = "API key ID")
    ),
    responses(
        (status = 204, description = "API key revoked"),
        (status = 404, description = "API key not found or auth disabled"),
        (status = 500, description = "Database error")
    )
)]
pub async fn delete_api_key(
    State(state): State<AdminState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiKeyError> {
    let repo = state.api_key_repo.as_ref().ok_or(ApiKeyError::AuthDisabled)?;

    // Find the key by ID to get its name
    let keys = repo.list_all().await?;

    let key = keys.iter().find(|k| k.id == id).ok_or(ApiKeyError::NotFound)?;

    // Revoke the key by name
    repo.revoke(&key.name).await?;

    forget_key(&state, id);

    // Audit log the API key deletion
    audit::log_delete("api_key", id.to_string(), Some(addr));

    Ok(StatusCode::NO_CONTENT)
}

/// POST /admin/apikeys/:id/revoke - Alternative endpoint to revoke an API key.
#[utoipa::path(
    post,
    path = "/admin/apikeys/{id}/revoke",
    tag = "API Keys",
    params(
        ("id" = i64, Path, description = "API key ID")
    ),
    responses(
        (status = 200, description = "API key revoked"),
        (status = 404, description = "API key not found or auth disabled"),
        (status = 500, description = "Database error")
    )
)]
pub async fn revoke_api_key(
    State(state): State<AdminState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiKeyError> {
    let repo = state.api_key_repo.as_ref().ok_or(ApiKeyError::AuthDisabled)?;

    // Find the key by ID to get its name
    let keys = repo.list_all().await?;

    let key = keys.iter().find(|k| k.id == id).ok_or(ApiKeyError::NotFound)?;

    // Revoke the key by name
    repo.revoke(&key.name).await?;

    forget_key(&state, id);

    // Audit log the API key revocation
    audit::log_update(
        "api_key",
        id.to_string(),
        Some(addr),
        Some(serde_json::json!({"revoked": true})),
    );

    Ok(StatusCode::OK)
}

/// Query parameters for the usage of an API key.
#[derive(Debug, serde::Deserialize)]
pub struct UsageQuery {
    #[serde(rename = "timeRange")]
    pub time_range: Option<String>,
}

/// GET /admin/apikeys/:id/usage - Get usage statistics for an API key.
#[utoipa::path(
    get,
    path = "/admin/apikeys/{id}/usage",
    tag = "API Keys",
    params(
        ("id" = i64, Path, description = "API key ID"),
        ("timeRange" = Option<String>, Query, description = "Time range: 24h, 7d, 30d, 90d (default: 7d)")
    ),
    responses(
        (status = 200, description = "API key usage statistics", body = ApiKeyUsageResponse),
        (status = 404, description = "API key not found or auth disabled"),
        (status = 500, description = "Database error")
    )
)]
pub async fn get_api_key_usage(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<ApiKeyUsageResponse>, ApiKeyError> {
    let repo = state.api_key_repo.as_ref().ok_or(ApiKeyError::AuthDisabled)?;
    save_usage(&state).await;

    // Find the key by ID to ensure it exists
    let keys = repo.list_all().await?;

    let key = keys.iter().find(|k| k.id == id).ok_or(ApiKeyError::NotFound)?;

    // Parse time range (default to 7 days)
    let days = match query.time_range.as_deref() {
        Some("24h") => 1,
        Some("30d") => 30,
        Some("90d") => 90,
        _ => 7, // default (covers "7d" and unknown values)
    };

    // Get usage stats from the database
    let usage_stats = repo.get_usage_stats(key.id, days).await?;

    // Calculate total requests across all time in the usage stats
    let total_requests: u64 = usage_stats.iter().map(|stat| stat.request_count as u64).sum();

    // Get current day's requests from the ApiKey struct
    let requests_today = key.requests_in_window() as u64;

    // Build usage by method
    let mut method_totals: HashMap<String, u64> = HashMap::new();
    for stat in &usage_stats {
        *method_totals.entry(stat.method_name.clone()).or_insert(0) += stat.request_count as u64;
    }

    let total_for_percentage = if total_requests > 0 {
        total_requests
    } else {
        1
    };
    let mut usage_by_method: Vec<MethodUsage> = method_totals
        .into_iter()
        .map(|(method, count)| {
            #[allow(clippy::cast_precision_loss)]
            let percentage = (count as f64 / total_for_percentage as f64) * 100.0;
            MethodUsage { method, count, percentage }
        })
        .collect();
    usage_by_method.sort_by_key(|entry| std::cmp::Reverse(entry.count));

    // Build daily usage aggregates
    let mut daily_totals: HashMap<String, u64> = HashMap::new();
    for stat in &usage_stats {
        *daily_totals.entry(stat.date.clone()).or_insert(0) += stat.request_count as u64;
    }

    let mut daily_usage: Vec<DailyUsage> = daily_totals
        .into_iter()
        .map(|(date, requests)| DailyUsage { date, requests })
        .collect();
    daily_usage.sort_by(|a, b| b.date.cmp(&a.date));

    Ok(Json(ApiKeyUsageResponse {
        key_id: key.id,
        total_requests,
        requests_today,
        last_used: key.last_used_at.map(|dt| dt.to_rfc3339()),
        usage_by_method,
        daily_usage,
    }))
}
