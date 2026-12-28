use super::{
    api_key::{ApiKey, MethodPermission},
    AuthError,
};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{sqlite::SqliteConnectOptions, Pool, Row, Sqlite, SqlitePool};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};
use tokio::sync::Semaphore;

/// Tables and indexes of the API key database.
const SCHEMA: &str = include_str!("../../../../db/init.sql");

/// Usage statistics for a specific date and method.
#[derive(Debug, Clone)]
pub struct UsageStats {
    pub date: String,
    pub method_name: String,
    pub request_count: i64,
    pub total_latency_ms: i64,
    pub error_count: i64,
}

/// Usage of an API key that is not stored yet.
#[derive(Debug, Clone, Default)]
pub struct UsageUpdate {
    /// Set when a new daily quota window started. The stored counters restart from zero.
    pub new_window_end: Option<DateTime<Utc>>,
    /// Usage by method name.
    pub methods: HashMap<String, MethodUsage>,
}

impl UsageUpdate {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.new_window_end.is_none() && self.methods.is_empty()
    }
}

/// Usage of one method, see [`UsageUpdate`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MethodUsage {
    /// Requests that count towards the current daily quota.
    pub quota_requests: i64,
    /// Finished requests.
    pub finished_requests: i64,
    /// Finished requests that failed.
    pub errors: i64,
    /// Total duration of the finished requests.
    pub latency_ms: i64,
}

/// Repository trait for API key database operations.
///
/// Provides an abstraction layer enabling testability (mock implementations)
/// and backend flexibility (current: `SQLite`; planned: `PostgreSQL`).
#[async_trait]
pub trait ApiKeyRepository: Send + Sync {
    /// Finds and verifies an active API key by the plaintext key using blind index lookup.
    ///
    /// # Security: Timing-Attack Resistant
    ///
    /// Uses two-phase lookup: SHA-256 blind index for O(1) database lookup,
    /// then Argon2id verification. Ensures authentication time doesn't reveal
    /// whether keys exist or their database position.
    async fn find_and_verify_key(&self, plaintext_key: &str) -> Result<Option<ApiKey>, AuthError>;

    /// Finds an active API key by its blind index.
    ///
    /// The blind index is a SHA-256 hash of the plaintext key, allowing O(1)
    /// database lookups without timing attacks. Caller must verify with Argon2id.
    async fn find_by_blind_index(&self, blind_index: &str) -> Result<Option<ApiKey>, AuthError>;

    /// Finds an active API key by its hash (deprecated for Argon2id).
    ///
    /// Not useful with Argon2id since each hash has a unique salt.
    /// Use `find_and_verify_key` instead.
    async fn find_by_hash(&self, key_hash: &str) -> Result<Option<ApiKey>, AuthError>;

    async fn get_methods(&self, api_key_id: i64) -> Result<Vec<MethodPermission>, AuthError>;

    /// Adds the usage counted since the last call to the stored counters and statistics.
    async fn record_usage(&self, api_key_id: i64, usage: &UsageUpdate) -> Result<(), AuthError>;

    /// Stores a new key. An empty `methods` list allows all methods.
    ///
    /// # Errors
    /// Returns [`AuthError::KeyNameTaken`] if another key has the same name. If that key is
    /// revoked, it is renamed instead.
    async fn create(&self, key: ApiKey, methods: Vec<String>) -> Result<String, AuthError>;

    async fn list_all(&self) -> Result<Vec<ApiKey>, AuthError>;

    /// # Errors
    /// Returns [`AuthError::KeyNotFound`] if there is no key with this name.
    async fn revoke(&self, name: &str) -> Result<(), AuthError>;

    /// # Errors
    /// Returns [`AuthError::KeyNotFound`] if there is no key with this name.
    async fn update_rate_limits(
        &self,
        name: &str,
        max_tokens: u32,
        refill_rate: u32,
    ) -> Result<(), AuthError>;

    /// Changes the requests per day, `None` means unlimited.
    ///
    /// # Errors
    /// Returns [`AuthError::KeyNotFound`] if there is no key with this name.
    async fn update_daily_limit(&self, name: &str, limit: Option<i64>) -> Result<(), AuthError>;

    async fn get_usage_stats(
        &self,
        api_key_id: i64,
        days: i64,
    ) -> Result<Vec<UsageStats>, AuthError>;

    async fn update_name(&self, id: i64, name: &str) -> Result<(), AuthError>;

    async fn update_allowed_methods(
        &self,
        id: i64,
        methods: Option<Vec<String>>,
    ) -> Result<(), AuthError>;
}

pub struct SqliteRepository {
    pool: Pool<Sqlite>,
    /// Limits how many keys are verified at the same time
    verifications: Arc<Semaphore>,
}

/// How many keys are verified at the same time. Each one needs 64 MB of memory for a moment, and
/// several threads.
const MAX_VERIFICATIONS: usize = 4;

impl SqliteRepository {
    /// Opens the API key database. Creates the file and its tables if they do not exist yet.
    ///
    /// # Errors
    /// Returns `AuthError::DatabaseError` if the database cannot be opened or created, or if it
    /// has tables from an old schema that this version cannot use.
    pub async fn new(database_url: &str) -> Result<Self, AuthError> {
        let options = Self::options(database_url)?.create_if_missing(true);
        if let Some(dir) = options.get_filename().parent().filter(|d| *d != Path::new("")) {
            std::fs::create_dir_all(dir).map_err(|e| {
                AuthError::DatabaseError(format!("cannot create directory {}: {e}", dir.display()))
            })?;
        }

        let pool = SqlitePool::connect_with(options).await?;
        Self::ensure_schema(&pool).await?;

        Ok(Self { pool, verifications: Arc::new(Semaphore::new(MAX_VERIFICATIONS)) })
    }

    /// Returns the absolute path of the database file.
    ///
    /// # Errors
    /// Returns `AuthError::DatabaseError` if this is not the URL of an `SQLite` database.
    pub fn file_of(database_url: &str) -> Result<PathBuf, AuthError> {
        let options = Self::options(database_url)?;
        std::path::absolute(options.get_filename())
            .map_err(|e| AuthError::DatabaseError(format!("invalid path in the database URL: {e}")))
    }

    fn options(database_url: &str) -> Result<SqliteConnectOptions, AuthError> {
        // sqlx takes every unknown URL for a file name, which would be created below
        if database_url.contains("://") && !database_url.starts_with("sqlite://") {
            return Err(AuthError::DatabaseError(
                "the database URL must start with sqlite://".to_string(),
            ));
        }

        Ok(SqliteConnectOptions::from_str(database_url)?)
    }

    /// Creates the tables in a new database and rejects databases with an outdated schema.
    async fn ensure_schema(pool: &Pool<Sqlite>) -> Result<(), AuthError> {
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('api_keys')")
                .fetch_all(pool)
                .await?;

        if columns.is_empty() {
            let mut tx = pool.begin().await?;
            sqlx::raw_sql(SCHEMA).execute(&mut *tx).await?;
            tx.commit().await?;
            tracing::info!(
                "API key database created, add a key with `prism-cli auth create --name <name>`"
            );
            return Ok(());
        }

        for required in ["blind_index", "scope"] {
            if !columns.iter().any(|c| c == required) {
                return Err(AuthError::DatabaseError(format!(
                    "table api_keys has no column '{required}'. The database was made with an old \
                     schema that never accepted API keys. Move the file away and start again to \
                     create a new one"
                )));
            }
        }

        let version: i64 = sqlx::query_scalar("PRAGMA user_version").fetch_one(pool).await?;
        if version < 1 {
            // Older versions stored this limit for every method without showing or enforcing it
            let mut tx = pool.begin().await?;
            sqlx::raw_sql(
                "UPDATE api_key_methods SET max_requests_per_day = NULL
                 WHERE max_requests_per_day = 1000;
                 PRAGMA user_version = 1;",
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }

        Ok(())
    }

    /// Renames a revoked key with this name, so that another key can have it.
    ///
    /// Revoked keys stay in the database for their usage statistics, and names are unique.
    async fn free_name_of_revoked_key(
        connection: &mut sqlx::SqliteConnection,
        name: &str,
        new_owner: Option<i64>,
    ) -> Result<(), AuthError> {
        sqlx::query(
            r"
            UPDATE api_keys
            SET name = name || ' (revoked #' || id || ')', updated_at = CURRENT_TIMESTAMP
            WHERE name = ? AND is_active = 0 AND id IS NOT ?
            ",
        )
        .bind(name)
        .bind(new_owner)
        .execute(connection)
        .await
        .map_err(|e| Self::name_taken_or(e, name))?;
        Ok(())
    }

    /// Names the key in the error if the database rejected it because of a duplicate name.
    fn name_taken_or(error: sqlx::Error, name: &str) -> AuthError {
        match error.as_database_error() {
            Some(e) if e.is_unique_violation() && e.message().contains("api_keys.name") => {
                AuthError::KeyNameTaken(name.to_string())
            }
            _ => error.into(),
        }
    }

    /// Extracts a non-nullable field from a database row.
    /// Returns `DatabaseError` if field is NULL or cannot be decoded.
    fn get_required<'r, T>(row: &'r sqlx::sqlite::SqliteRow, column: &str) -> Result<T, AuthError>
    where
        T: sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
    {
        row.try_get::<T, _>(column)
            .map_err(|e| AuthError::DatabaseError(format!("column '{column}': {e}")))
    }

    /// Extracts and converts i64 to u32, returning error on overflow or negative values.
    fn get_u32(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<u32, AuthError> {
        let value: i64 = Self::get_required(row, column)?;
        u32::try_from(value).map_err(|e| {
            AuthError::DatabaseError(format!(
                "column '{column}' value {value} out of u32 range: {e}"
            ))
        })
    }

    /// Converts a database row to an `ApiKey` struct.
    fn row_to_api_key(row: &sqlx::sqlite::SqliteRow) -> Result<ApiKey, AuthError> {
        Ok(ApiKey {
            id: Self::get_required(row, "id")?,
            key_hash: Self::get_required(row, "key_hash")?,
            blind_index: Self::get_required(row, "blind_index")?,
            name: Self::get_required(row, "name")?,
            description: row.get::<Option<String>, _>("description"),
            rate_limit_max_tokens: Self::get_u32(row, "rate_limit_max_tokens")?,
            rate_limit_refill_rate: Self::get_u32(row, "rate_limit_refill_rate")?,
            daily_request_limit: row.get::<Option<i64>, _>("daily_request_limit"),
            daily_requests_used: Self::get_required(row, "daily_requests_used")?,
            quota_reset_at: DateTime::from_naive_utc_and_offset(
                Self::get_required(row, "quota_reset_at")?,
                Utc,
            ),
            created_at: DateTime::from_naive_utc_and_offset(
                Self::get_required(row, "created_at")?,
                Utc,
            ),
            updated_at: DateTime::from_naive_utc_and_offset(
                Self::get_required(row, "updated_at")?,
                Utc,
            ),
            last_used_at: row
                .get::<Option<NaiveDateTime>, _>("last_used_at")
                .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
            is_active: Self::get_required(row, "is_active")?,
            expires_at: row
                .get::<Option<NaiveDateTime>, _>("expires_at")
                .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
            scope: row
                .get::<Option<String>, _>("scope")
                .and_then(|s| s.parse().ok())
                .unwrap_or_default(),
        })
    }
}

#[async_trait]
impl ApiKeyRepository for SqliteRepository {
    async fn find_and_verify_key(&self, plaintext_key: &str) -> Result<Option<ApiKey>, AuthError> {
        if !ApiKey::is_valid_format(plaintext_key) {
            return Ok(None);
        }

        let blind_index = ApiKey::compute_blind_index(plaintext_key);

        let api_key = self.find_by_blind_index(&blind_index).await?;

        match api_key {
            Some(key) => {
                // Argon2 is slow on purpose, so keep it off the threads that serve requests
                let (plaintext_key, hash) = (plaintext_key.to_string(), key.key_hash.clone());
                // Never closed, so this cannot fail
                let permit = Arc::clone(&self.verifications).acquire_owned().await;
                let verified = tokio::task::spawn_blocking(move || {
                    // Kept until the end, also if the client does not wait for the answer
                    let _permit = permit;
                    ApiKey::verify_key(&plaintext_key, &hash)
                })
                .await
                .map_err(|e| AuthError::DatabaseError(format!("key verification failed: {e}")))?;

                if verified {
                    Ok(Some(key))
                } else {
                    // Blind index matched but Argon2 verification failed
                    // This could happen if there's a hash collision (astronomically unlikely)
                    // or if the blind_index was computed from a different key (data corruption)
                    tracing::warn!("blind index matched but Argon2 verification failed");
                    Ok(None)
                }
            }
            None => Ok(None),
        }
    }

    async fn find_by_blind_index(&self, blind_index: &str) -> Result<Option<ApiKey>, AuthError> {
        let result = sqlx::query(
            r"
            SELECT id, key_hash, blind_index, name, description,
                   rate_limit_max_tokens, rate_limit_refill_rate,
                   daily_request_limit, daily_requests_used,
                   quota_reset_at, created_at, updated_at,
                   last_used_at, is_active, expires_at, scope
            FROM api_keys
            WHERE blind_index = ? AND is_active = 1
            ",
        )
        .bind(blind_index)
        .fetch_optional(&self.pool)
        .await?;

        result.map(|row| Self::row_to_api_key(&row)).transpose()
    }

    async fn find_by_hash(&self, key_hash: &str) -> Result<Option<ApiKey>, AuthError> {
        let result = sqlx::query(
            r"
            SELECT id, key_hash, blind_index, name, description,
                   rate_limit_max_tokens, rate_limit_refill_rate,
                   daily_request_limit, daily_requests_used,
                   quota_reset_at, created_at, updated_at,
                   last_used_at, is_active, expires_at, scope
            FROM api_keys
            WHERE key_hash = ? AND is_active = 1
            ",
        )
        .bind(key_hash)
        .fetch_optional(&self.pool)
        .await?;

        result.map(|row| Self::row_to_api_key(&row)).transpose()
    }

    async fn get_methods(&self, api_key_id: i64) -> Result<Vec<MethodPermission>, AuthError> {
        let rows = sqlx::query(
            r"
            SELECT id, api_key_id, method_name,
                   max_requests_per_day, requests_today
            FROM api_key_methods
            WHERE api_key_id = ?
            ",
        )
        .bind(api_key_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                Ok(MethodPermission {
                    id: Self::get_required(&row, "id")?,
                    api_key_id: Self::get_required(&row, "api_key_id")?,
                    method_name: Self::get_required(&row, "method_name")?,
                    max_requests_per_day: row.get::<Option<i64>, _>("max_requests_per_day"),
                    requests_today: Self::get_required(&row, "requests_today")?,
                })
            })
            .collect()
    }

    async fn record_usage(&self, api_key_id: i64, usage: &UsageUpdate) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;

        if let Some(window_end) = usage.new_window_end {
            sqlx::query(
                "UPDATE api_keys SET daily_requests_used = 0, quota_reset_at = ? WHERE id = ?",
            )
            .bind(window_end.naive_utc())
            .bind(api_key_id)
            .execute(&mut *tx)
            .await?;

            sqlx::query("UPDATE api_key_methods SET requests_today = 0 WHERE api_key_id = ?")
                .bind(api_key_id)
                .execute(&mut *tx)
                .await?;
        }

        let requests: i64 = usage.methods.values().map(|m| m.quota_requests).sum();
        if requests > 0 {
            sqlx::query(
                r"
                UPDATE api_keys
                SET daily_requests_used = daily_requests_used + ?,
                    last_used_at = CURRENT_TIMESTAMP
                WHERE id = ?
                ",
            )
            .bind(requests)
            .bind(api_key_id)
            .execute(&mut *tx)
            .await?;
        }

        for (method, usage) in &usage.methods {
            sqlx::query(
                r"
                UPDATE api_key_methods
                SET requests_today = requests_today + ?
                WHERE api_key_id = ? AND method_name = ?
                ",
            )
            .bind(usage.quota_requests)
            .bind(api_key_id)
            .bind(method)
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                r"
                INSERT INTO api_key_usage (api_key_id, date, method_name, request_count,
                                           total_latency_ms, error_count)
                VALUES (?, date('now'), ?, ?, ?, ?)
                ON CONFLICT (api_key_id, date, method_name) DO UPDATE SET
                    request_count = request_count + excluded.request_count,
                    total_latency_ms = total_latency_ms + excluded.total_latency_ms,
                    error_count = error_count + excluded.error_count
                ",
            )
            .bind(api_key_id)
            .bind(method)
            .bind(usage.finished_requests)
            .bind(usage.latency_ms)
            .bind(usage.errors)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn create(&self, key: ApiKey, methods: Vec<String>) -> Result<String, AuthError> {
        let mut tx = self.pool.begin().await?;
        Self::free_name_of_revoked_key(&mut tx, &key.name, None).await?;

        let key_id = sqlx::query(
            r"
            INSERT INTO api_keys (key_hash, blind_index, name, description, rate_limit_max_tokens,
                                rate_limit_refill_rate, daily_request_limit, daily_requests_used,
                                quota_reset_at, created_at, updated_at, is_active, expires_at, scope)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ",
        )
        .bind(&key.key_hash)
        .bind(&key.blind_index)
        .bind(&key.name)
        .bind(&key.description)
        .bind(i64::from(key.rate_limit_max_tokens))
        .bind(i64::from(key.rate_limit_refill_rate))
        .bind(key.daily_request_limit)
        .bind(key.daily_requests_used)
        .bind(key.quota_reset_at.naive_utc())
        .bind(key.created_at.naive_utc())
        .bind(key.updated_at.naive_utc())
        .bind(key.is_active)
        .bind(key.expires_at.map(|dt| dt.naive_utc()))
        .bind(key.scope.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| Self::name_taken_or(e, &key.name))?
        .last_insert_rowid();

        for method in methods {
            sqlx::query(
                r"
                INSERT INTO api_key_methods (api_key_id, method_name)
                VALUES (?, ?)
                ",
            )
            .bind(key_id)
            .bind(method)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(key.key_hash)
    }

    async fn list_all(&self) -> Result<Vec<ApiKey>, AuthError> {
        let rows = sqlx::query(
            r"
            SELECT id, key_hash, blind_index, name, description,
                   rate_limit_max_tokens, rate_limit_refill_rate,
                   daily_request_limit, daily_requests_used,
                   quota_reset_at, created_at, updated_at,
                   last_used_at, is_active, expires_at, scope
            FROM api_keys
            ORDER BY created_at DESC
            ",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(|row| Self::row_to_api_key(&row)).collect()
    }

    async fn revoke(&self, name: &str) -> Result<(), AuthError> {
        let result = sqlx::query(
            r"
            UPDATE api_keys
            SET is_active = 0
            WHERE name = ?
            ",
        )
        .bind(name)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AuthError::KeyNotFound(name.to_string()));
        }

        tracing::info!(
            key_name = name,
            "api key revoked - cache remains valid as it contains immutable blockchain data"
        );
        Ok(())
    }

    async fn update_rate_limits(
        &self,
        name: &str,
        max_tokens: u32,
        refill_rate: u32,
    ) -> Result<(), AuthError> {
        let result = sqlx::query(
            r"
            UPDATE api_keys
            SET rate_limit_max_tokens = ?, rate_limit_refill_rate = ?
            WHERE name = ?
            ",
        )
        .bind(i64::from(max_tokens))
        .bind(i64::from(refill_rate))
        .bind(name)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AuthError::KeyNotFound(name.to_string()));
        }

        tracing::info!(
            key_name = name,
            max_tokens = max_tokens,
            refill_rate = refill_rate,
            "rate limits updated - cache remains valid as it contains immutable blockchain data"
        );
        Ok(())
    }

    async fn update_daily_limit(&self, name: &str, limit: Option<i64>) -> Result<(), AuthError> {
        let result = sqlx::query("UPDATE api_keys SET daily_request_limit = ? WHERE name = ?")
            .bind(limit)
            .bind(name)
            .execute(&self.pool)
            .await?;

        if result.rows_affected() == 0 {
            return Err(AuthError::KeyNotFound(name.to_string()));
        }

        tracing::info!(key_name = name, limit = ?limit, "daily limit updated");
        Ok(())
    }

    async fn get_usage_stats(
        &self,
        api_key_id: i64,
        days: i64,
    ) -> Result<Vec<UsageStats>, AuthError> {
        let rows = sqlx::query(
            r"
            SELECT date, method_name, request_count, total_latency_ms, error_count
            FROM api_key_usage
            WHERE api_key_id = ?
              AND date >= date('now', ? || ' days')
            ORDER BY date DESC, method_name
            ",
        )
        .bind(api_key_id)
        .bind(format!("-{days}"))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                Ok(UsageStats {
                    date: Self::get_required(&row, "date")?,
                    method_name: Self::get_required(&row, "method_name")?,
                    request_count: Self::get_required(&row, "request_count")?,
                    total_latency_ms: Self::get_required(&row, "total_latency_ms")?,
                    error_count: Self::get_required(&row, "error_count")?,
                })
            })
            .collect()
    }

    async fn update_name(&self, id: i64, name: &str) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;
        Self::free_name_of_revoked_key(&mut tx, name, Some(id)).await?;

        sqlx::query(
            r"
            UPDATE api_keys
            SET name = ?, updated_at = CURRENT_TIMESTAMP
            WHERE id = ?
            ",
        )
        .bind(name)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| Self::name_taken_or(e, name))?;
        tx.commit().await?;

        tracing::info!(key_id = id, new_name = name, "api key name updated");
        Ok(())
    }

    async fn update_allowed_methods(
        &self,
        id: i64,
        methods: Option<Vec<String>>,
    ) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;

        // Methods that stay allowed keep their daily limit
        let methods = methods.unwrap_or_default();
        let current: Vec<String> =
            sqlx::query_scalar("SELECT method_name FROM api_key_methods WHERE api_key_id = ?")
                .bind(id)
                .fetch_all(&mut *tx)
                .await?;
        for method in current.iter().filter(|method| !methods.contains(method)) {
            sqlx::query("DELETE FROM api_key_methods WHERE api_key_id = ? AND method_name = ?")
                .bind(id)
                .bind(method)
                .execute(&mut *tx)
                .await?;
        }
        for method in &methods {
            if !current.contains(method) {
                sqlx::query("INSERT INTO api_key_methods (api_key_id, method_name) VALUES (?, ?)")
                    .bind(id)
                    .bind(method)
                    .execute(&mut *tx)
                    .await?;
            }
        }

        // Update the updated_at timestamp
        sqlx::query(
            r"
            UPDATE api_keys
            SET updated_at = CURRENT_TIMESTAMP
            WHERE id = ?
            ",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        tracing::info!(key_id = id, "api key allowed methods updated");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::auth::ApiKeyScope;

    use super::*;
    use chrono::Duration;

    /// Creates an in-memory `SQLite` repository with the production schema.
    async fn create_test_repo() -> SqliteRepository {
        SqliteRepository::new(":memory:").await.expect("Should create repo")
    }

    /// Creates a test API key with all fields populated.
    fn create_test_api_key(name: &str) -> (ApiKey, String) {
        let plaintext_key = ApiKey::generate().expect("Should generate key");
        let key_hash = ApiKey::hash_key(&plaintext_key).expect("Should hash key");
        let blind_index = ApiKey::compute_blind_index(&plaintext_key);
        let now = Utc::now();

        let api_key = ApiKey {
            id: 0,
            key_hash,
            blind_index,
            name: name.to_string(),
            description: Some(format!("Test key {name}")),
            rate_limit_max_tokens: 100,
            rate_limit_refill_rate: 10,
            daily_request_limit: Some(1000),
            daily_requests_used: 0,
            quota_reset_at: now + Duration::days(1),
            created_at: now,
            updated_at: now,
            last_used_at: None,
            is_active: true,
            expires_at: None,
            scope: ApiKeyScope::default(),
        };

        (api_key, plaintext_key)
    }

    #[tokio::test]
    async fn test_repository_creation() {
        let repo_result = SqliteRepository::new(":memory:").await;
        assert!(repo_result.is_ok(), "Repository creation should succeed");
    }

    #[tokio::test]
    async fn test_repository_creation_invalid_url() {
        let result = SqliteRepository::new("invalid://not-a-valid-url").await;
        assert!(result.is_err(), "Invalid URL should fail");
    }

    #[tokio::test]
    async fn test_missing_database_is_created_and_kept() {
        let dir = tempfile::tempdir().expect("Should create directory");
        let url = format!("sqlite://{}/db/auth.db", dir.path().display());
        let (api_key, _plaintext) = create_test_api_key("kept");

        let repo = SqliteRepository::new(&url).await.expect("Should create database");
        repo.create(api_key, vec![]).await.expect("Should create key");
        repo.pool.close().await;

        let repo = SqliteRepository::new(&url).await.expect("Should open existing database");
        let keys = repo.list_all().await.expect("Should list keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].name, "kept");
    }

    #[tokio::test]
    async fn test_database_with_old_schema_is_rejected() {
        let dir = tempfile::tempdir().expect("Should create directory");
        let url = format!("sqlite://{}/auth.db", dir.path().display());
        let options = SqliteConnectOptions::from_str(&url).unwrap().create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::raw_sql("CREATE TABLE api_keys (id INTEGER PRIMARY KEY, key_hash TEXT, name TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let error = SqliteRepository::new(&url).await.err().expect("Should reject old schema");
        assert!(error.to_string().contains("blind_index"), "{error}");
    }

    #[tokio::test]
    async fn test_create_api_key() {
        let repo = create_test_repo().await;
        let (api_key, _plaintext) = create_test_api_key("test-key");
        let methods = vec!["eth_blockNumber".to_string(), "eth_getLogs".to_string()];

        let result = repo.create(api_key.clone(), methods).await;

        assert!(result.is_ok(), "Create should succeed");
        let returned_hash = result.unwrap();
        assert_eq!(returned_hash, api_key.key_hash, "Should return key hash");
    }

    #[tokio::test]
    async fn test_create_api_key_with_no_methods() {
        let repo = create_test_repo().await;
        let (api_key, _plaintext) = create_test_api_key("no-methods-key");
        let methods: Vec<String> = vec![];

        let result = repo.create(api_key, methods).await;
        assert!(result.is_ok(), "Create with no methods should succeed");
    }

    #[tokio::test]
    async fn test_update_daily_limit() {
        let repo = create_test_repo().await;
        let (key, _) = create_test_api_key("daily");
        repo.create(key, vec![]).await.expect("key can be stored");

        for limit in [Some(5), None] {
            repo.update_daily_limit("daily", limit).await.expect("key exists");
            assert_eq!(repo.list_all().await.expect("keys")[0].daily_request_limit, limit);
        }
        assert!(matches!(
            repo.update_daily_limit("other", None).await,
            Err(AuthError::KeyNotFound(_))
        ));
    }

    #[tokio::test]
    async fn test_create_api_key_duplicate_name_fails() {
        let repo = create_test_repo().await;
        let (api_key1, _plaintext1) = create_test_api_key("duplicate-name");
        let (api_key2, _plaintext2) = create_test_api_key("duplicate-name");

        let result1 = repo.create(api_key1, vec![]).await;
        assert!(result1.is_ok(), "First create should succeed");

        let result2 = repo.create(api_key2, vec![]).await;
        assert!(
            matches!(result2, Err(AuthError::KeyNameTaken(name)) if name == "duplicate-name"),
            "Duplicate name should fail"
        );
    }

    #[tokio::test]
    async fn test_name_of_a_revoked_key_can_be_used_again() {
        let repo = create_test_repo().await;
        // Hashing real keys is slow
        let (template, _) = create_test_api_key("template");
        let new_key = |name: &str, id: i64| ApiKey {
            name: name.to_string(),
            key_hash: format!("hash {id}"),
            blind_index: format!("index {id}"),
            ..template.clone()
        };
        for id in 1..=3 {
            repo.create(new_key("app", id), vec![]).await.expect("name is free");
            repo.revoke("app").await.expect("key exists");
        }
        let mut names: Vec<_> = repo
            .list_all()
            .await
            .expect("keys")
            .into_iter()
            .map(|key| (key.id, key.name))
            .collect();
        names.sort();
        let expected = [(1, "app (revoked #1)"), (2, "app (revoked #2)"), (3, "app")];
        assert_eq!(names, expected.map(|(id, name)| (id, name.to_string())));

        // Renaming a key to the name it already has changes nothing, also if it is revoked
        repo.update_name(3, "app").await.expect("own name");
        assert_eq!(
            repo.list_all().await.expect("keys").iter().filter(|k| k.name == "app").count(),
            1
        );

        repo.create(new_key("other", 4), vec![]).await.expect("name is free");
        repo.update_name(4, "app").await.expect("only a revoked key has the name");
        repo.create(new_key("other", 5), vec![]).await.expect("name is free");
        assert!(matches!(repo.update_name(5, "app").await, Err(AuthError::KeyNameTaken(_))));
        let keys = repo.list_all().await.expect("keys");
        let app = keys.iter().find(|key| key.name == "app").expect("renamed key");
        assert_eq!((app.id, app.is_active), (4, true));
        assert!(keys.iter().any(|key| key.id == 3 && key.name == "app (revoked #3)"));
    }

    #[tokio::test]
    async fn test_find_and_verify_key_success() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("verify-test");
        repo.create(api_key.clone(), vec!["eth_blockNumber".to_string()])
            .await
            .expect("Create should succeed");

        let result = repo.find_and_verify_key(&plaintext).await;

        assert!(result.is_ok(), "Find and verify should succeed");
        let found_key = result.unwrap();
        assert!(found_key.is_some(), "Should find the key");
        let key = found_key.unwrap();
        assert_eq!(key.name, "verify-test", "Should match key name");
        assert!(key.is_active, "Key should be active");
    }

    #[tokio::test]
    async fn test_find_and_verify_key_not_found() {
        let repo = create_test_repo().await;
        let (api_key, _plaintext) = create_test_api_key("exists-key");
        repo.create(api_key, vec![]).await.expect("Create should succeed");

        // Generate a different key that wasn't stored
        let other_key = ApiKey::generate().expect("Should generate key");
        let result = repo.find_and_verify_key(&other_key).await;

        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Should not find nonexistent key");
    }

    #[tokio::test]
    async fn test_find_and_verify_key_invalid_format() {
        let repo = create_test_repo().await;

        let result = repo.find_and_verify_key("invalid-key-format").await;
        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Invalid format should return None");

        let result = repo.find_and_verify_key("").await;
        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Empty key should return None");

        let result = repo.find_and_verify_key("rpc_short").await;
        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Too short key should return None");
    }

    #[tokio::test]
    async fn test_find_and_verify_key_inactive_key() {
        let repo = create_test_repo().await;
        let (mut api_key, plaintext) = create_test_api_key("inactive-test");
        api_key.is_active = false;
        repo.create(api_key, vec![]).await.expect("Create should succeed");

        let result = repo.find_and_verify_key(&plaintext).await;
        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Should not find inactive key");
    }

    #[tokio::test]
    async fn test_find_by_blind_index_success() {
        let repo = create_test_repo().await;
        let (api_key, _plaintext) = create_test_api_key("blind-index-test");
        let blind_index = api_key.blind_index.clone();
        repo.create(api_key.clone(), vec![]).await.expect("Create should succeed");

        let result = repo.find_by_blind_index(&blind_index).await;

        assert!(result.is_ok(), "Query should succeed");
        let found_key = result.unwrap();
        assert!(found_key.is_some(), "Should find key by blind index");
        assert_eq!(found_key.unwrap().name, "blind-index-test");
    }

    #[tokio::test]
    async fn test_find_by_blind_index_not_found() {
        let repo = create_test_repo().await;

        let result = repo.find_by_blind_index("nonexistent_blind_index").await;
        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Should not find nonexistent blind index");
    }

    #[tokio::test]
    async fn test_find_by_blind_index_inactive_excluded() {
        let repo = create_test_repo().await;
        let (mut api_key, _plaintext) = create_test_api_key("inactive-blind-test");
        let blind_index = api_key.blind_index.clone();
        api_key.is_active = false;
        repo.create(api_key, vec![]).await.expect("Create should succeed");

        let result = repo.find_by_blind_index(&blind_index).await;
        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Should not find inactive key");
    }

    #[tokio::test]
    async fn test_find_by_hash_success() {
        let repo = create_test_repo().await;
        let (api_key, _plaintext) = create_test_api_key("hash-test");
        let key_hash = api_key.key_hash.clone();
        repo.create(api_key, vec![]).await.expect("Create should succeed");

        let result = repo.find_by_hash(&key_hash).await;

        assert!(result.is_ok(), "Query should succeed");
        let found_key = result.unwrap();
        assert!(found_key.is_some(), "Should find key by hash");
        assert_eq!(found_key.unwrap().name, "hash-test");
    }

    #[tokio::test]
    async fn test_find_by_hash_not_found() {
        let repo = create_test_repo().await;

        let result = repo.find_by_hash("nonexistent_hash").await;
        assert!(result.is_ok(), "Query should succeed");
        assert!(result.unwrap().is_none(), "Should not find nonexistent hash");
    }

    #[tokio::test]
    async fn test_get_methods_returns_all_methods() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("methods-test");
        let methods =
            vec!["eth_blockNumber".to_string(), "eth_getLogs".to_string(), "eth_call".to_string()];
        repo.create(api_key, methods.clone()).await.expect("Create should succeed");

        // Get the key to get its ID
        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");

        let result = repo.get_methods(found_key.id).await;

        assert!(result.is_ok(), "Get methods should succeed");
        let method_perms = result.unwrap();
        assert_eq!(method_perms.len(), 3, "Should return 3 methods");

        let method_names: Vec<_> = method_perms.iter().map(|m| m.method_name.as_str()).collect();
        assert!(method_names.contains(&"eth_blockNumber"));
        assert!(method_names.contains(&"eth_getLogs"));
        assert!(method_names.contains(&"eth_call"));
    }

    #[tokio::test]
    async fn test_get_methods_empty_for_key_without_methods() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("no-methods-test");
        repo.create(api_key, vec![]).await.expect("Create should succeed");

        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");

        let result = repo.get_methods(found_key.id).await;

        assert!(result.is_ok(), "Get methods should succeed");
        assert!(result.unwrap().is_empty(), "Should return empty vec");
    }

    #[tokio::test]
    async fn test_get_methods_nonexistent_key() {
        let repo = create_test_repo().await;

        let result = repo.get_methods(99999).await;
        assert!(result.is_ok(), "Get methods should succeed");
        assert!(result.unwrap().is_empty(), "Should return empty for nonexistent key");
    }

    fn usage(method: &str, requests: i64, errors: i64) -> UsageUpdate {
        let usage = MethodUsage {
            quota_requests: requests,
            finished_requests: requests,
            errors,
            latency_ms: requests * 12,
        };
        UsageUpdate { new_window_end: None, methods: HashMap::from([(method.to_string(), usage)]) }
    }

    #[tokio::test]
    async fn test_record_usage() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("usage-key");
        repo.create(api_key, vec!["eth_getLogs".to_string()])
            .await
            .expect("Should create key");
        let id = repo.find_and_verify_key(&plaintext).await.unwrap().unwrap().id;

        repo.record_usage(id, &usage("eth_getLogs", 2, 1)).await.expect("Should record");
        repo.record_usage(id, &usage("eth_getLogs", 3, 0)).await.expect("Should record");

        let key = repo.find_and_verify_key(&plaintext).await.unwrap().unwrap();
        assert_eq!(key.daily_requests_used, 5);
        assert!(key.last_used_at.is_some());
        let methods = repo.get_methods(id).await.unwrap();
        assert_eq!(methods[0].requests_today, 5);
        assert_eq!(methods[0].max_requests_per_day, None, "there is no hidden limit");

        let stats = repo.get_usage_stats(id, 1).await.unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].method_name, "eth_getLogs");
        assert_eq!(
            (stats[0].request_count, stats[0].total_latency_ms, stats[0].error_count),
            (5, 60, 1)
        );
    }

    #[tokio::test]
    async fn test_record_usage_starts_new_window() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("window-key");
        repo.create(api_key, vec!["eth_getLogs".to_string()])
            .await
            .expect("Should create key");
        let id = repo.find_and_verify_key(&plaintext).await.unwrap().unwrap().id;
        repo.record_usage(id, &usage("eth_getLogs", 7, 0)).await.expect("Should record");

        let window_end = Utc::now() + Duration::hours(24);
        let update = UsageUpdate { new_window_end: Some(window_end), ..usage("eth_getLogs", 1, 0) };
        repo.record_usage(id, &update).await.expect("Should record");

        let key = repo.find_and_verify_key(&plaintext).await.unwrap().unwrap();
        assert_eq!(key.daily_requests_used, 1);
        assert_eq!(key.quota_reset_at, window_end);
        assert_eq!(repo.get_methods(id).await.unwrap()[0].requests_today, 1);
        assert_eq!(repo.get_usage_stats(id, 1).await.unwrap()[0].request_count, 8);
    }

    #[tokio::test]
    async fn test_hidden_method_limit_is_removed_once() {
        let dir = tempfile::tempdir().expect("Should create directory");
        let url = format!("sqlite://{}/auth.db", dir.path().display());
        let set_limit = "UPDATE api_key_methods SET max_requests_per_day = 1000";
        let (api_key, plaintext) = create_test_api_key("old-key");

        let repo = SqliteRepository::new(&url).await.expect("Should create database");
        repo.create(api_key, vec!["eth_getLogs".to_string()])
            .await
            .expect("Should create key");
        let id = repo.find_and_verify_key(&plaintext).await.unwrap().unwrap().id;
        for sql in [set_limit, "PRAGMA user_version = 0"] {
            sqlx::raw_sql(sql).execute(&repo.pool).await.unwrap();
        }
        repo.pool.close().await;

        let repo = SqliteRepository::new(&url).await.expect("Should open old database");
        assert_eq!(repo.get_methods(id).await.unwrap()[0].max_requests_per_day, None);

        // A limit that was set on purpose later stays
        sqlx::raw_sql(set_limit).execute(&repo.pool).await.unwrap();
        repo.pool.close().await;
        let repo = SqliteRepository::new(&url).await.expect("Should open database");
        assert_eq!(repo.get_methods(id).await.unwrap()[0].max_requests_per_day, Some(1000));
    }

    #[tokio::test]
    async fn test_list_all_returns_all_keys() {
        let repo = create_test_repo().await;

        let (key1, _) = create_test_api_key("list-test-1");
        let (key2, _) = create_test_api_key("list-test-2");
        let (key3, _) = create_test_api_key("list-test-3");

        repo.create(key1, vec![]).await.expect("Create should succeed");
        repo.create(key2, vec![]).await.expect("Create should succeed");
        repo.create(key3, vec![]).await.expect("Create should succeed");

        let result = repo.list_all().await;

        assert!(result.is_ok(), "List all should succeed");
        let all_keys = result.unwrap();
        assert_eq!(all_keys.len(), 3, "Should return 3 keys");

        let names: Vec<_> = all_keys.iter().map(|k| k.name.as_str()).collect();
        assert!(names.contains(&"list-test-1"));
        assert!(names.contains(&"list-test-2"));
        assert!(names.contains(&"list-test-3"));
    }

    #[tokio::test]
    async fn test_list_all_includes_inactive_keys() {
        let repo = create_test_repo().await;

        let (active_key, _) = create_test_api_key("active-key");
        let (mut inactive_key, _) = create_test_api_key("inactive-key");
        inactive_key.is_active = false;

        repo.create(active_key, vec![]).await.expect("Create should succeed");
        repo.create(inactive_key, vec![]).await.expect("Create should succeed");

        let keys = repo.list_all().await.expect("List all should succeed");

        assert_eq!(keys.len(), 2, "Should return both active and inactive keys");
    }

    #[tokio::test]
    async fn test_list_all_empty_database() {
        let repo = create_test_repo().await;

        let keys = repo.list_all().await.expect("List all should succeed");
        assert!(keys.is_empty(), "Empty database should return empty vec");
    }

    #[tokio::test]
    async fn test_list_all_ordered_by_creation_time_desc() {
        let repo = create_test_repo().await;

        let (first, _) = create_test_api_key("first-key");
        repo.create(first, vec![]).await.expect("Create should succeed");

        let (second, _) = create_test_api_key("second-key");
        repo.create(second, vec![]).await.expect("Create should succeed");

        let (third, _) = create_test_api_key("third-key");
        repo.create(third, vec![]).await.expect("Create should succeed");

        let all_keys = repo.list_all().await.expect("List all should succeed");

        assert_eq!(all_keys[0].name, "third-key", "Most recent key should be first");
        assert_eq!(all_keys[2].name, "first-key", "Oldest key should be last");
    }

    #[tokio::test]
    async fn test_revoke_key() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("revoke-test");
        repo.create(api_key, vec![]).await.expect("Create should succeed");

        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");
        assert!(found_key.is_active, "Key should be active initially");

        repo.revoke("revoke-test").await.expect("Revoke should succeed");

        let result = repo.find_and_verify_key(&plaintext).await.expect("Find should succeed");
        assert!(result.is_none(), "Revoked key should not be found");

        let all_keys = repo.list_all().await.expect("List all should succeed");
        let revoked = all_keys.iter().find(|k| k.name == "revoke-test").unwrap();
        assert!(!revoked.is_active, "Key should be marked inactive");
    }

    #[tokio::test]
    async fn test_revoke_nonexistent_key() {
        let repo = create_test_repo().await;

        let result = repo.revoke("nonexistent-key").await;
        assert!(matches!(result, Err(AuthError::KeyNotFound(name)) if name == "nonexistent-key"));
    }

    #[tokio::test]
    async fn test_update_rate_limits() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("rate-limit-test");
        repo.create(api_key, vec![]).await.expect("Create should succeed");

        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");
        assert_eq!(found_key.rate_limit_max_tokens, 100);
        assert_eq!(found_key.rate_limit_refill_rate, 10);

        repo.update_rate_limits("rate-limit-test", 500, 50)
            .await
            .expect("Update should succeed");

        let updated_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");
        assert_eq!(updated_key.rate_limit_max_tokens, 500);
        assert_eq!(updated_key.rate_limit_refill_rate, 50);
    }

    #[tokio::test]
    async fn test_update_rate_limits_nonexistent_key() {
        let repo = create_test_repo().await;

        let result = repo.update_rate_limits("nonexistent-key", 500, 50).await;
        assert!(matches!(result, Err(AuthError::KeyNotFound(name)) if name == "nonexistent-key"));
    }

    #[tokio::test]
    async fn test_concurrent_usage_increments() {
        let repo = std::sync::Arc::new(create_test_repo().await);
        let (api_key, plaintext) = create_test_api_key("concurrent-test");
        repo.create(api_key, vec!["eth_blockNumber".to_string()])
            .await
            .expect("Create should succeed");

        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");
        let key_id = found_key.id;

        let mut handles = vec![];
        for _ in 0..10 {
            let repo_clone = std::sync::Arc::clone(&repo);
            handles.push(tokio::spawn(async move {
                repo_clone.record_usage(key_id, &usage("eth_blockNumber", 1, 0)).await
            }));
        }

        for handle in handles {
            handle.await.expect("Task should complete").expect("Increment should succeed");
        }

        let final_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");
        assert_eq!(final_key.daily_requests_used, 10, "All increments should be counted");
    }

    #[tokio::test]
    async fn test_api_key_with_all_optional_fields_null() {
        let repo = create_test_repo().await;
        let plaintext = ApiKey::generate().expect("Should generate key");
        let key_hash = ApiKey::hash_key(&plaintext).expect("Should hash key");
        let blind_index = ApiKey::compute_blind_index(&plaintext);
        let now = Utc::now();

        let api_key = ApiKey {
            id: 0,
            key_hash,
            blind_index,
            name: "minimal-key".to_string(),
            description: None,
            rate_limit_max_tokens: 100,
            rate_limit_refill_rate: 10,
            daily_request_limit: None,
            daily_requests_used: 0,
            quota_reset_at: now + Duration::days(1),
            created_at: now,
            updated_at: now,
            last_used_at: None,
            is_active: true,
            expires_at: None,
            scope: ApiKeyScope::default(),
        };

        let result = repo.create(api_key, vec![]).await;
        assert!(result.is_ok(), "Create with null optional fields should succeed");

        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");
        assert!(found_key.description.is_none());
        assert!(found_key.daily_request_limit.is_none());
        assert!(found_key.expires_at.is_none());
    }

    #[tokio::test]
    async fn test_api_key_with_expiration() {
        let repo = create_test_repo().await;
        let plaintext = ApiKey::generate().expect("Should generate key");
        let key_hash = ApiKey::hash_key(&plaintext).expect("Should hash key");
        let blind_index = ApiKey::compute_blind_index(&plaintext);
        let now = Utc::now();

        let api_key = ApiKey {
            id: 0,
            key_hash,
            blind_index,
            name: "expiring-key".to_string(),
            description: Some("This key expires".to_string()),
            rate_limit_max_tokens: 100,
            rate_limit_refill_rate: 10,
            daily_request_limit: Some(5000),
            daily_requests_used: 0,
            quota_reset_at: now + Duration::days(1),
            created_at: now,
            updated_at: now,
            last_used_at: None,
            is_active: true,
            expires_at: Some(now + Duration::days(30)),
            scope: ApiKeyScope::default(),
        };

        repo.create(api_key, vec![]).await.expect("Create should succeed");

        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");

        assert!(found_key.expires_at.is_some());
        let expires = found_key.expires_at.unwrap();
        let diff = expires - now;
        assert!(diff.num_days() >= 29 && diff.num_days() <= 31);
    }

    #[tokio::test]
    async fn test_method_permission_max_requests_per_day() {
        let repo = create_test_repo().await;
        let (api_key, plaintext) = create_test_api_key("method-limit-test");
        repo.create(api_key, vec!["eth_blockNumber".to_string()])
            .await
            .expect("Create should succeed");

        let found_key = repo
            .find_and_verify_key(&plaintext)
            .await
            .expect("Find should succeed")
            .expect("Key should exist");

        let methods = repo.get_methods(found_key.id).await.expect("Get methods should succeed");
        let method = methods.iter().find(|m| m.method_name == "eth_blockNumber").unwrap();

        assert_eq!(method.max_requests_per_day, None);
    }

    #[tokio::test]
    async fn test_methods_that_stay_allowed_keep_their_limit() {
        let repo = create_test_repo().await;
        let (key, _) = create_test_api_key("k");
        repo.create(key, vec!["eth_getLogs".into(), "eth_getCode".into()])
            .await
            .unwrap();
        let id = repo.list_all().await.unwrap()[0].id;
        sqlx::query("UPDATE api_key_methods SET max_requests_per_day = 5")
            .execute(&repo.pool)
            .await
            .unwrap();

        let allowed = vec!["eth_getLogs".into(), "eth_chainId".into()];
        repo.update_allowed_methods(id, Some(allowed)).await.unwrap();

        let mut limits: Vec<_> = repo
            .get_methods(id)
            .await
            .unwrap()
            .into_iter()
            .map(|method| (method.method_name, method.max_requests_per_day))
            .collect();
        limits.sort();
        assert_eq!(limits, [("eth_chainId".into(), None), ("eth_getLogs".into(), Some(5))]);

        repo.update_allowed_methods(id, None).await.unwrap();
        assert!(repo.get_methods(id).await.unwrap().is_empty());
    }
}
