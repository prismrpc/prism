use super::rate_limiting::TokenBucket;
use crate::{
    auth::{
        api_key::{ApiKey, MethodPermission},
        repository::{ApiKeyRepository, UsageUpdate},
        AuthError, AuthenticatedKey,
    },
    types::counted_method,
};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// How long a verified key is used without looking at the database again.
const KEY_CACHE_TTL: Duration = Duration::from_secs(60);

/// How often counted usage is written to the database.
const USAGE_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// Number of locks that keep requests with the same key from verifying it at the same time.
const VERIFY_LOCKS: usize = 64;

/// Checks API keys and enforces their limits.
///
/// Use one instance for the whole process, because rate limits and quotas are counted in memory.
pub struct ApiKeyAuth {
    repository: Arc<dyn ApiKeyRepository>,
    cache: DashMap<String, CachedAuth>,
    /// Number of keys that were changed or revoked
    changes: AtomicU64,
    usage: DashMap<i64, Arc<Mutex<KeyUsage>>>,
    verify_locks: Vec<tokio::sync::Mutex<()>>,
    lock_hasher: RandomState,
    flush_lock: tokio::sync::Mutex<()>,
}

struct CachedAuth {
    key: AuthenticatedKey,
    /// The hash that the key was verified with
    hash: String,
    expires_at: Option<DateTime<Utc>>,
    cached_at: Instant,
}

/// Rate limit and quota state of one key.
struct KeyUsage {
    bucket: TokenBucket,
    requests_today: i64,
    method_requests_today: HashMap<String, i64>,
    window_end: DateTime<Utc>,
    unsaved: UsageUpdate,
}

impl KeyUsage {
    fn load(key: &ApiKey, methods: &[MethodPermission]) -> Self {
        Self {
            bucket: TokenBucket::new(Instant::now(), key.rate_limit_max_tokens),
            requests_today: key.daily_requests_used,
            method_requests_today: methods
                .iter()
                .map(|m| (m.method_name.clone(), m.requests_today))
                .collect(),
            window_end: key.quota_reset_at,
            unsaved: UsageUpdate::default(),
        }
    }

    /// Counts one request, or returns why it is not allowed.
    fn take(&mut self, key: &AuthenticatedKey, method: &str) -> Result<(), AuthError> {
        let now = Utc::now();
        if now > self.window_end {
            self.window_end = now + chrono::Duration::days(1);
            self.requests_today = 0;
            self.method_requests_today.clear();
            self.unsaved.new_window_end = Some(self.window_end);
            for usage in self.unsaved.methods.values_mut() {
                usage.quota_requests = 0;
            }
        }

        let method_requests = self.method_requests_today.get(method).copied().unwrap_or(0);
        if key.daily_request_limit.is_some_and(|limit| self.requests_today >= limit) ||
            key.method_limits.get(method).is_some_and(|limit| method_requests >= *limit)
        {
            return Err(AuthError::QuotaExceeded);
        }

        if !self.bucket.try_take(
            Instant::now(),
            key.rate_limit_max_tokens,
            key.rate_limit_refill_rate,
        ) {
            return Err(AuthError::RateLimitExceeded);
        }

        self.requests_today += 1;
        *self.method_requests_today.entry(method.to_string()).or_default() += 1;
        self.unsaved.methods.entry(method.to_string()).or_default().quota_requests += 1;
        Ok(())
    }

    /// Puts usage back that could not be written to the database.
    fn restore(&mut self, failed: UsageUpdate) {
        // Usage from before a new window does not count towards the new quota
        let window_changed = self.unsaved.new_window_end.is_some();
        for (method, usage) in failed.methods {
            let unsaved = self.unsaved.methods.entry(method).or_default();
            if !window_changed {
                unsaved.quota_requests += usage.quota_requests;
            }
            unsaved.finished_requests += usage.finished_requests;
            unsaved.errors += usage.errors;
            unsaved.latency_ms += usage.latency_ms;
        }
        self.unsaved.new_window_end = self.unsaved.new_window_end.or(failed.new_window_end);
    }
}

impl ApiKeyAuth {
    pub fn new(repository: Arc<dyn ApiKeyRepository>) -> Self {
        Self {
            repository,
            cache: DashMap::new(),
            changes: AtomicU64::new(0),
            usage: DashMap::new(),
            verify_locks: (0..VERIFY_LOCKS).map(|_| tokio::sync::Mutex::new(())).collect(),
            lock_hasher: RandomState::new(),
            flush_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Checks that a key exists, is active and has not expired.
    ///
    /// Call [`authorize`](Self::authorize) for every RPC request made with the key.
    ///
    /// # Errors
    /// Returns `AuthError` if the API key is invalid or database lookup fails
    pub async fn authenticate(&self, api_key: &str) -> Result<AuthenticatedKey, AuthError> {
        if let Some(key) = self.cached(api_key) {
            return Ok(key);
        }

        // Verifying a key is expensive, so requests with the same key wait for the first one
        #[allow(clippy::cast_possible_truncation)]
        let lock = self.lock_hasher.hash_one(api_key) as usize % VERIFY_LOCKS;
        let _guard = self.verify_locks[lock].lock().await;
        if let Some(key) = self.cached(api_key) {
            return Ok(key);
        }

        let changes = self.changes.load(Ordering::Acquire);
        let api_key_record = match self.find_verified_key(api_key).await? {
            Some(known) => known,
            None => self
                .repository
                .find_and_verify_key(api_key)
                .await?
                .ok_or(AuthError::InvalidApiKey)?,
        };

        if !api_key_record.is_active {
            return Err(AuthError::InactiveApiKey);
        }

        if api_key_record.is_expired() {
            return Err(AuthError::ExpiredApiKey);
        }

        let methods = self.repository.get_methods(api_key_record.id).await?;

        // Counters in memory are newer than the ones in the database, so keep existing ones
        self.usage
            .entry(api_key_record.id)
            .or_insert_with(|| Arc::new(Mutex::new(KeyUsage::load(&api_key_record, &methods))));

        let authenticated = AuthenticatedKey {
            id: api_key_record.id,
            name: api_key_record.name,
            rate_limit_max_tokens: api_key_record.rate_limit_max_tokens,
            rate_limit_refill_rate: api_key_record.rate_limit_refill_rate,
            daily_request_limit: api_key_record.daily_request_limit,
            allowed_methods: methods.iter().map(|m| m.method_name.clone()).collect(),
            method_limits: methods
                .iter()
                .filter_map(|m| m.max_requests_per_day.map(|limit| (m.method_name.clone(), limit)))
                .collect(),
            scope: api_key_record.scope,
        };

        self.cache.insert(
            api_key.to_string(),
            CachedAuth {
                key: authenticated.clone(),
                hash: api_key_record.key_hash,
                expires_at: api_key_record.expires_at,
                cached_at: Instant::now(),
            },
        );
        // A key can be changed or revoked while it is verified
        if self.changes.load(Ordering::Acquire) != changes {
            self.cache.remove(api_key);
        }

        Ok(authenticated)
    }

    fn cached(&self, api_key: &str) -> Option<AuthenticatedKey> {
        self.cache
            .get(api_key)
            .filter(|cached| cached.cached_at.elapsed() < KEY_CACHE_TTL)
            .filter(|cached| cached.expires_at.is_none_or(|expires_at| Utc::now() <= expires_at))
            .map(|cached| cached.key.clone())
    }

    /// Reads a key from the database that was verified before. Verifying it again would take a lot
    /// of time and memory, and is not needed as long as its hash is still the same.
    async fn find_verified_key(&self, api_key: &str) -> Result<Option<ApiKey>, AuthError> {
        let Some(hash) = self.cache.get(api_key).map(|cached| cached.hash.clone()) else {
            return Ok(None);
        };
        let blind_index = ApiKey::compute_blind_index(api_key);
        let found = self.repository.find_by_blind_index(&blind_index).await?;
        Ok(found.filter(|key| key.key_hash == hash))
    }

    /// Makes the next request with this key read it from the database again. Call it after changing
    /// or revoking a key.
    pub fn forget(&self, key_id: i64) {
        self.changes.fetch_add(1, Ordering::AcqRel);
        self.cache.retain(|_, cached| cached.key.id != key_id);
    }

    /// Checks that the key may call the method now, and counts the request.
    ///
    /// # Errors
    /// Returns [`AuthError::MethodNotAllowed`], [`AuthError::RateLimitExceeded`] or
    /// [`AuthError::QuotaExceeded`]. Rejected requests do not count.
    pub fn authorize(&self, key: &AuthenticatedKey, method: &str) -> Result<(), AuthError> {
        if !key.allows_method(method) {
            return Err(AuthError::MethodNotAllowed(method.to_string()));
        }

        let usage = self.usage.get(&key.id).map(|usage| Arc::clone(&usage));
        usage.map_or(Err(AuthError::InvalidApiKey), |usage| {
            usage.lock().take(key, counted_method(method))
        })
    }

    /// Adds a finished request to the usage statistics of the key.
    pub fn record(&self, key: &AuthenticatedKey, method: &str, latency: Duration, success: bool) {
        let Some(usage) = self.usage.get(&key.id).map(|usage| Arc::clone(&usage)) else {
            return;
        };

        let mut usage = usage.lock();
        let method = usage.unsaved.methods.entry(counted_method(method).to_string()).or_default();
        method.finished_requests += 1;
        method.errors += i64::from(!success);
        method.latency_ms += i64::try_from(latency.as_millis()).unwrap_or(i64::MAX);
    }

    /// Writes the usage counted since the last call to the database.
    pub async fn flush_usage(&self) {
        // One at a time, so that updates reach the database in the order they were counted
        let _guard = self.flush_lock.lock().await;

        let keys: Vec<_> = self
            .usage
            .iter()
            .map(|entry| (*entry.key(), Arc::clone(entry.value())))
            .collect();

        for (key_id, usage) in keys {
            let unsaved = std::mem::take(&mut usage.lock().unsaved);
            if unsaved.is_empty() {
                continue;
            }

            if let Err(e) = self.repository.record_usage(key_id, &unsaved).await {
                tracing::error!(key_id, error = %e, "cannot save API key usage, will retry");
                usage.lock().restore(unsaved);
            }
        }
    }

    /// Writes usage to the database every few seconds until the task is aborted. Call
    /// [`flush_usage`](Self::flush_usage) at shutdown to save the rest.
    #[must_use]
    pub fn start_usage_flush(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(USAGE_FLUSH_INTERVAL).await;
                self.flush_usage().await;
            }
        })
    }
}

/// An authenticated API key together with the service that enforces its limits.
#[derive(Clone)]
pub struct KeySession {
    auth: Arc<ApiKeyAuth>,
    key: Arc<AuthenticatedKey>,
}

impl KeySession {
    #[must_use]
    pub fn new(auth: Arc<ApiKeyAuth>, key: AuthenticatedKey) -> Self {
        Self { auth, key: Arc::new(key) }
    }

    #[must_use]
    pub fn key(&self) -> &AuthenticatedKey {
        &self.key
    }

    /// See [`ApiKeyAuth::authorize`].
    ///
    /// # Errors
    /// Returns an error if the key may not call the method now.
    pub fn authorize(&self, method: &str) -> Result<(), AuthError> {
        self.auth.authorize(&self.key, method)
    }

    /// See [`ApiKeyAuth::record`].
    pub fn record(&self, method: &str, latency: Duration, success: bool) {
        self.auth.record(&self.key, method, latency, success);
    }
}

#[cfg(test)]
#[allow(clippy::doc_markdown)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::{Duration as ChronoDuration, Utc};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    struct MockRepository {
        keys: Mutex<Vec<ApiKey>>,
        methods: Mutex<std::collections::HashMap<i64, Vec<MethodPermission>>>,
        find_calls: AtomicUsize,
        recorded: Mutex<Vec<UsageUpdate>>,
        delay_ms: Option<u64>,
        force_error: Mutex<Option<AuthError>>,
    }

    impl MockRepository {
        fn new() -> Self {
            Self {
                keys: Mutex::new(Vec::new()),
                methods: Mutex::new(std::collections::HashMap::new()),
                find_calls: AtomicUsize::new(0),
                recorded: Mutex::new(Vec::new()),
                delay_ms: None,
                force_error: Mutex::new(None),
            }
        }

        fn with_delay(mut self, ms: u64) -> Self {
            self.delay_ms = Some(ms);
            self
        }

        async fn add_key(&self, key: ApiKey) {
            self.keys.lock().await.push(key);
        }

        async fn add_methods(&self, key_id: i64, methods: Vec<MethodPermission>) {
            self.methods.lock().await.insert(key_id, methods);
        }

        async fn set_force_error(&self, error: AuthError) {
            *self.force_error.lock().await = Some(error);
        }

        fn get_find_calls(&self) -> usize {
            self.find_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ApiKeyRepository for MockRepository {
        async fn find_and_verify_key(
            &self,
            plaintext_key: &str,
        ) -> Result<Option<ApiKey>, AuthError> {
            self.find_calls.fetch_add(1, Ordering::SeqCst);

            if let Some(err) = self.force_error.lock().await.take() {
                return Err(err);
            }

            if let Some(delay) = self.delay_ms {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }

            let keys = self.keys.lock().await;
            Ok(keys.iter().find(|k| plaintext_key.contains(&k.name)).cloned())
        }

        async fn find_by_blind_index(
            &self,
            blind_index: &str,
        ) -> Result<Option<ApiKey>, AuthError> {
            Ok(self
                .keys
                .lock()
                .await
                .iter()
                .find(|key| key.blind_index == blind_index)
                .cloned())
        }

        async fn find_by_hash(&self, _key_hash: &str) -> Result<Option<ApiKey>, AuthError> {
            Ok(None)
        }

        async fn get_methods(&self, api_key_id: i64) -> Result<Vec<MethodPermission>, AuthError> {
            let methods = self.methods.lock().await;
            Ok(methods.get(&api_key_id).cloned().unwrap_or_default())
        }

        async fn record_usage(
            &self,
            _api_key_id: i64,
            usage: &UsageUpdate,
        ) -> Result<(), AuthError> {
            if let Some(err) = self.force_error.lock().await.take() {
                return Err(err);
            }
            self.recorded.lock().await.push(usage.clone());
            Ok(())
        }

        async fn create(&self, _key: ApiKey, _methods: Vec<String>) -> Result<String, AuthError> {
            Ok("mock_hash".to_string())
        }

        async fn list_all(&self) -> Result<Vec<ApiKey>, AuthError> {
            Ok(self.keys.lock().await.clone())
        }

        async fn revoke(&self, _name: &str) -> Result<(), AuthError> {
            Ok(())
        }

        async fn update_rate_limits(
            &self,
            _name: &str,
            _max_tokens: u32,
            _refill_rate: u32,
        ) -> Result<(), AuthError> {
            Ok(())
        }

        async fn get_usage_stats(
            &self,
            _api_key_id: i64,
            _days: i64,
        ) -> Result<Vec<crate::auth::repository::UsageStats>, AuthError> {
            Ok(Vec::new())
        }

        async fn update_daily_limit(
            &self,
            _name: &str,
            _limit: Option<i64>,
        ) -> Result<(), AuthError> {
            Ok(())
        }

        async fn update_name(&self, _id: i64, _name: &str) -> Result<(), AuthError> {
            Ok(())
        }

        async fn update_allowed_methods(
            &self,
            _id: i64,
            _methods: Option<Vec<String>>,
        ) -> Result<(), AuthError> {
            Ok(())
        }
    }

    fn create_test_api_key(id: i64, name: &str) -> ApiKey {
        ApiKey {
            id,
            key_hash: "mock_hash".to_string(),
            blind_index: "mock_index".to_string(),
            name: name.to_string(),
            description: None,
            rate_limit_max_tokens: 100,
            rate_limit_refill_rate: 10,
            daily_request_limit: Some(1000),
            daily_requests_used: 0,
            quota_reset_at: Utc::now() + ChronoDuration::hours(24),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            last_used_at: None,
            is_active: true,
            expires_at: None,
            scope: crate::auth::ApiKeyScope::Rpc,
        }
    }

    fn create_test_methods(key_id: i64) -> Vec<MethodPermission> {
        vec![
            MethodPermission {
                id: 1,
                api_key_id: key_id,
                method_name: "eth_blockNumber".to_string(),
                max_requests_per_day: None,
                requests_today: 0,
            },
            MethodPermission {
                id: 2,
                api_key_id: key_id,
                method_name: "eth_getLogs".to_string(),
                max_requests_per_day: Some(100),
                requests_today: 0,
            },
        ]
    }

    #[tokio::test]
    async fn test_authenticate_success() {
        let repo = Arc::new(MockRepository::new());
        let key = create_test_api_key(1, "test_key");
        repo.add_key(key).await;
        repo.add_methods(1, create_test_methods(1)).await;

        let auth = ApiKeyAuth::new(repo);
        let result = auth.authenticate("rpc_test_key_12345").await;

        assert!(result.is_ok(), "Authentication should succeed");
        let authenticated = result.unwrap();
        assert_eq!(authenticated.id, 1);
        assert_eq!(authenticated.name, "test_key");
        assert_eq!(authenticated.allowed_methods.len(), 2);
    }

    #[tokio::test]
    async fn test_a_known_key_is_not_verified_again() {
        const KEY: &str = "rpc_test_key_12345";
        let repo = Arc::new(MockRepository::new());
        let mut key = create_test_api_key(1, "test_key");
        key.blind_index = ApiKey::compute_blind_index(KEY);
        repo.add_key(key).await;
        let auth = ApiKeyAuth::new(repo.clone());
        let authenticate_later = || {
            for mut cached in auth.cache.iter_mut() {
                cached.cached_at = Instant::now().checked_sub(KEY_CACHE_TTL).unwrap();
            }
            auth.authenticate(KEY)
        };
        for _ in 0..3 {
            assert!(authenticate_later().await.is_ok());
        }
        assert_eq!(repo.find_calls.load(Ordering::SeqCst), 1);

        // But changes are still noticed
        repo.keys.lock().await[0].is_active = false;
        assert!(matches!(authenticate_later().await, Err(AuthError::InactiveApiKey)));
        repo.keys.lock().await[0].is_active = true;
        repo.keys.lock().await[0].key_hash = "other".to_string();
        assert!(authenticate_later().await.is_ok());
        assert_eq!(repo.find_calls.load(Ordering::SeqCst), 2);
        repo.keys.lock().await.clear();
        assert!(matches!(authenticate_later().await, Err(AuthError::InvalidApiKey)));
    }

    #[tokio::test]
    async fn test_a_key_does_not_work_after_its_expiry_date() {
        let repo = Arc::new(MockRepository::new());
        let mut key = create_test_api_key(1, "test_key");
        key.expires_at = Some(Utc::now() + ChronoDuration::milliseconds(200));
        repo.add_key(key).await;
        let auth = ApiKeyAuth::new(repo);
        assert!(auth.authenticate("rpc_test_key_12345").await.is_ok());
        tokio::time::sleep(Duration::from_millis(250)).await;
        let result = auth.authenticate("rpc_test_key_12345").await;
        assert!(matches!(result, Err(AuthError::ExpiredApiKey)));
    }

    #[tokio::test]
    async fn test_authenticate_invalid_key() {
        let repo = Arc::new(MockRepository::new());

        let auth = ApiKeyAuth::new(repo);
        let result = auth.authenticate("rpc_invalid_key_12345").await;

        assert!(result.is_err());
        match result.unwrap_err() {
            AuthError::InvalidApiKey => {}
            err => panic!("Expected InvalidApiKey error, got: {err:?}"),
        }
    }

    #[tokio::test]
    async fn test_authenticate_inactive_key() {
        let repo = Arc::new(MockRepository::new());
        let mut key = create_test_api_key(1, "inactive_key");
        key.is_active = false;
        repo.add_key(key).await;

        let auth = ApiKeyAuth::new(repo);
        let result = auth.authenticate("rpc_inactive_key_12345").await;

        assert!(result.is_err());
        match result.unwrap_err() {
            AuthError::InactiveApiKey => {}
            err => panic!("Expected InactiveApiKey error, got: {err:?}"),
        }
    }

    #[tokio::test]
    async fn test_authenticate_expired_key() {
        let repo = Arc::new(MockRepository::new());
        let mut key = create_test_api_key(1, "expired_key");
        key.expires_at = Some(Utc::now() - ChronoDuration::hours(1));
        repo.add_key(key).await;

        let auth = ApiKeyAuth::new(repo);
        let result = auth.authenticate("rpc_expired_key_12345").await;

        assert!(result.is_err());
        match result.unwrap_err() {
            AuthError::ExpiredApiKey => {}
            err => panic!("Expected ExpiredApiKey error, got: {err:?}"),
        }
    }

    async fn authenticated(
        repo: &Arc<MockRepository>,
        change: impl FnOnce(&mut ApiKey),
        methods: Vec<MethodPermission>,
    ) -> (ApiKeyAuth, AuthenticatedKey) {
        let mut key = create_test_api_key(1, "test_key");
        change(&mut key);
        repo.add_key(key).await;
        repo.add_methods(1, methods).await;

        let auth = ApiKeyAuth::new(repo.clone() as Arc<dyn ApiKeyRepository>);
        let key = auth.authenticate("rpc_test_key_12345").await.expect("key is valid");
        (auth, key)
    }

    #[tokio::test]
    async fn test_only_allowed_methods() {
        let repo = Arc::new(MockRepository::new());
        let (auth, key) = authenticated(&repo, |_| {}, create_test_methods(1)).await;

        assert!(auth.authorize(&key, "eth_getLogs").is_ok());
        assert!(matches!(
            auth.authorize(&key, "eth_chainId"),
            Err(AuthError::MethodNotAllowed(method)) if method == "eth_chainId"
        ));
    }

    #[tokio::test]
    async fn test_key_without_methods_allows_all() {
        let repo = Arc::new(MockRepository::new());
        let (auth, key) = authenticated(&repo, |_| {}, vec![]).await;

        assert!(auth.authorize(&key, "eth_chainId").is_ok());
    }

    #[tokio::test]
    async fn test_rate_limit_of_the_key() {
        let repo = Arc::new(MockRepository::new());
        let limits = |key: &mut ApiKey| {
            key.rate_limit_max_tokens = 2;
            key.rate_limit_refill_rate = 0;
            key.daily_request_limit = Some(3);
        };
        let (auth, key) = authenticated(&repo, limits, vec![]).await;

        assert!(auth.authorize(&key, "eth_chainId").is_ok());
        assert!(auth.authorize(&key, "eth_blockNumber").is_ok());
        for _ in 0..2 {
            // Rejected requests do not use up the quota, which would be reported instead
            assert!(matches!(
                auth.authorize(&key, "eth_chainId"),
                Err(AuthError::RateLimitExceeded)
            ));
        }
    }

    #[tokio::test]
    async fn test_daily_quota_includes_stored_usage() {
        let repo = Arc::new(MockRepository::new());
        let limits = |key: &mut ApiKey| {
            key.daily_request_limit = Some(100);
            key.daily_requests_used = 99;
        };
        let (auth, key) = authenticated(&repo, limits, vec![]).await;

        assert!(auth.authorize(&key, "eth_chainId").is_ok());
        assert!(matches!(auth.authorize(&key, "eth_chainId"), Err(AuthError::QuotaExceeded)));

        // The database still has the old number, reading the key again must not bring it back
        auth.forget(key.id);
        let key = auth.authenticate("rpc_test_key_12345").await.expect("key is valid");
        assert_eq!(repo.get_find_calls(), 2);
        assert!(matches!(auth.authorize(&key, "eth_chainId"), Err(AuthError::QuotaExceeded)));
    }

    #[tokio::test]
    async fn test_daily_quota_of_a_method() {
        let repo = Arc::new(MockRepository::new());
        let mut methods = create_test_methods(1);
        methods[1].requests_today = 99;
        let (auth, key) = authenticated(&repo, |_| {}, methods).await;

        assert!(auth.authorize(&key, "eth_getLogs").is_ok());
        assert!(matches!(auth.authorize(&key, "eth_getLogs"), Err(AuthError::QuotaExceeded)));
        assert!(auth.authorize(&key, "eth_blockNumber").is_ok());
    }

    #[tokio::test]
    async fn test_no_daily_limit() {
        let repo = Arc::new(MockRepository::new());
        let limits = |key: &mut ApiKey| {
            key.daily_request_limit = None;
            key.daily_requests_used = 1_000_000;
        };
        let (auth, key) = authenticated(&repo, limits, vec![]).await;

        assert!(auth.authorize(&key, "eth_chainId").is_ok());
    }

    #[tokio::test]
    async fn test_exhausted_quota_restarts_after_a_day() {
        let repo = Arc::new(MockRepository::new());
        let limits = |key: &mut ApiKey| {
            key.daily_request_limit = Some(1);
            key.daily_requests_used = 1;
            key.quota_reset_at = Utc::now() - ChronoDuration::hours(1);
        };
        let (auth, key) = authenticated(&repo, limits, vec![]).await;

        assert!(auth.authorize(&key, "eth_chainId").is_ok());
        assert!(matches!(auth.authorize(&key, "eth_chainId"), Err(AuthError::QuotaExceeded)));

        auth.flush_usage().await;
        let recorded = repo.recorded.lock().await;
        let window_end = recorded[0].new_window_end.expect("a new window started");
        assert!(window_end > Utc::now() + ChronoDuration::hours(23));
        assert_eq!(recorded[0].methods["eth_chainId"].quota_requests, 1);
    }

    #[tokio::test]
    async fn test_usage_is_saved_once() {
        let repo = Arc::new(MockRepository::new());
        let (auth, key) = authenticated(&repo, |_| {}, vec![]).await;

        // Clients choose the method name, so unsupported ones share one entry
        for method in ["eth_chainId", "eth_chainId", "made_up", "also_made_up"] {
            auth.authorize(&key, method).expect("within limits");
            auth.record(&key, method, Duration::from_millis(5), method == "eth_chainId");
        }
        auth.flush_usage().await;
        auth.flush_usage().await;

        let recorded = repo.recorded.lock().await;
        assert_eq!(recorded.len(), 1, "nothing new to save the second time");
        assert_eq!(recorded[0].methods.len(), 2);
        let usage = recorded[0].methods["eth_chainId"];
        assert_eq!((usage.quota_requests, usage.finished_requests), (2, 2));
        assert_eq!((usage.errors, usage.latency_ms), (0, 10));
        assert_eq!(recorded[0].methods["unsupported"].errors, 2);
    }

    #[tokio::test]
    async fn test_unsaved_usage_is_kept() {
        let repo = Arc::new(MockRepository::new());
        let (auth, key) = authenticated(&repo, |_| {}, vec![]).await;

        auth.authorize(&key, "eth_chainId").expect("within limits");
        repo.set_force_error(AuthError::DatabaseError("locked".to_string())).await;
        auth.flush_usage().await;
        assert!(repo.recorded.lock().await.is_empty());

        auth.authorize(&key, "eth_chainId").expect("within limits");
        auth.flush_usage().await;
        assert_eq!(repo.recorded.lock().await[0].methods["eth_chainId"].quota_requests, 2);
    }

    #[tokio::test]
    async fn test_cache_hit_avoids_repository() {
        let repo = Arc::new(MockRepository::new());
        let key = create_test_api_key(1, "cached_key");
        repo.add_key(key).await;
        repo.add_methods(1, create_test_methods(1)).await;

        let auth = ApiKeyAuth::new(repo.clone() as Arc<dyn ApiKeyRepository>);

        let _result1 = auth.authenticate("rpc_cached_key_12345").await;
        assert_eq!(repo.get_find_calls(), 1, "First call should hit repository");

        let _result2 = auth.authenticate("rpc_cached_key_12345").await;
        assert_eq!(repo.get_find_calls(), 1, "Second call should use cache, not repository");
    }

    #[tokio::test]
    async fn test_cache_independent_keys() {
        let repo = Arc::new(MockRepository::new());
        let key1 = create_test_api_key(1, "key_one");
        let key2 = create_test_api_key(2, "key_two");
        repo.add_key(key1).await;
        repo.add_key(key2).await;
        repo.add_methods(1, create_test_methods(1)).await;
        repo.add_methods(2, create_test_methods(2)).await;

        let auth = ApiKeyAuth::new(repo.clone() as Arc<dyn ApiKeyRepository>);

        let result1 = auth.authenticate("rpc_key_one_12345").await;
        assert!(result1.is_ok());
        assert_eq!(repo.get_find_calls(), 1);

        let result2 = auth.authenticate("rpc_key_two_12345").await;
        assert!(result2.is_ok());
        assert_eq!(repo.get_find_calls(), 2, "Second key should hit repository");

        let _result3 = auth.authenticate("rpc_key_one_12345").await;
        assert_eq!(repo.get_find_calls(), 2, "First key should still be cached");
    }

    #[tokio::test]
    async fn test_method_permissions_loaded() {
        let repo = Arc::new(MockRepository::new());
        let key = create_test_api_key(1, "methods_key");
        repo.add_key(key).await;

        let methods = vec![
            MethodPermission {
                id: 1,
                api_key_id: 1,
                method_name: "eth_blockNumber".to_string(),
                max_requests_per_day: None,
                requests_today: 0,
            },
            MethodPermission {
                id: 2,
                api_key_id: 1,
                method_name: "eth_getLogs".to_string(),
                max_requests_per_day: Some(500),
                requests_today: 0,
            },
            MethodPermission {
                id: 3,
                api_key_id: 1,
                method_name: "eth_getBlockByNumber".to_string(),
                max_requests_per_day: Some(1000),
                requests_today: 0,
            },
        ];
        repo.add_methods(1, methods).await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_methods_key_12345").await;

        assert!(result.is_ok());
        let authenticated = result.unwrap();

        // Check allowed methods
        assert_eq!(authenticated.allowed_methods.len(), 3);
        assert!(authenticated.allowed_methods.iter().any(|i: &String| i == "eth_blockNumber"));
        assert!(authenticated.allowed_methods.iter().any(|i: &String| i == "eth_getLogs"));
        assert!(authenticated
            .allowed_methods
            .iter()
            .any(|i: &String| i == "eth_getBlockByNumber"));

        assert_eq!(authenticated.method_limits.len(), 2);
        assert_eq!(authenticated.method_limits.get("eth_getLogs"), Some(&500));
        assert_eq!(authenticated.method_limits.get("eth_getBlockByNumber"), Some(&1000));
        assert_eq!(authenticated.method_limits.get("eth_blockNumber"), None);
    }

    #[tokio::test]
    async fn test_authentication_no_methods() {
        let repo = Arc::new(MockRepository::new());
        let key = create_test_api_key(1, "no_methods_key");
        repo.add_key(key).await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_no_methods_key_12345").await;

        assert!(result.is_ok());
        let authenticated = result.unwrap();
        assert!(authenticated.allowed_methods.is_empty());
        assert!(authenticated.method_limits.is_empty());
    }

    #[tokio::test]
    async fn test_database_error_propagation() {
        let repo = Arc::new(MockRepository::new());
        repo.set_force_error(AuthError::DatabaseError("Connection failed".to_string()))
            .await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_any_key_12345").await;

        assert!(result.is_err());
        match result.unwrap_err() {
            AuthError::DatabaseError(msg) => {
                assert!(msg.contains("Connection failed"));
            }
            err => panic!("Expected DatabaseError, got: {err:?}"),
        }
    }

    #[tokio::test]
    async fn test_rate_limit_config() {
        let repo = Arc::new(MockRepository::new());
        let mut key = create_test_api_key(1, "rate_key");
        key.rate_limit_max_tokens = 500;
        key.rate_limit_refill_rate = 50;
        repo.add_key(key).await;
        repo.add_methods(1, create_test_methods(1)).await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_rate_key_12345").await;

        assert!(result.is_ok());
        let authenticated = result.unwrap();
        assert_eq!(authenticated.rate_limit_max_tokens, 500);
        assert_eq!(authenticated.rate_limit_refill_rate, 50);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_same_key() {
        let repo = Arc::new(MockRepository::new().with_delay(20));
        let key = create_test_api_key(1, "concurrent_key");
        repo.add_key(key).await;
        repo.add_methods(1, create_test_methods(1)).await;

        let auth = Arc::new(ApiKeyAuth::new(repo.clone() as Arc<dyn ApiKeyRepository>));

        let mut handles = Vec::new();
        for _ in 0..10 {
            let auth_clone = Arc::clone(&auth);
            handles.push(tokio::spawn(async move {
                auth_clone.authenticate("rpc_concurrent_key_12345").await
            }));
        }

        let mut successes = 0;
        for handle in handles {
            if handle.await.expect("Task should not panic").is_ok() {
                successes += 1;
            }
        }

        assert_eq!(successes, 10, "All concurrent requests should succeed");
        assert_eq!(repo.get_find_calls(), 1, "The key should be verified only once");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_different_keys() {
        let repo = Arc::new(MockRepository::new());

        for i in 0..5 {
            let key = create_test_api_key(i, &format!("multi_key_{i}"));
            repo.add_key(key).await;
            repo.add_methods(i, create_test_methods(i)).await;
        }

        let auth = Arc::new(ApiKeyAuth::new(repo.clone() as Arc<dyn ApiKeyRepository>));

        let mut handles = Vec::new();
        for i in 0..5 {
            let auth_clone = Arc::clone(&auth);
            handles.push(tokio::spawn(async move {
                auth_clone.authenticate(&format!("rpc_multi_key_{i}_12345")).await
            }));
        }

        let mut successes = 0;
        for handle in handles {
            if handle.await.expect("Task should not panic").is_ok() {
                successes += 1;
            }
        }

        assert_eq!(successes, 5, "All different key requests should succeed");
        assert_eq!(repo.get_find_calls(), 5);
    }

    #[tokio::test]
    async fn test_key_expires_in_future() {
        let repo = Arc::new(MockRepository::new());
        let mut key = create_test_api_key(1, "future_key");
        key.expires_at = Some(Utc::now() + ChronoDuration::days(30));
        repo.add_key(key).await;
        repo.add_methods(1, create_test_methods(1)).await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_future_key_12345").await;

        assert!(result.is_ok(), "Key with future expiration should work");
    }

    #[tokio::test]
    async fn test_key_never_expires() {
        let repo = Arc::new(MockRepository::new());
        let mut key = create_test_api_key(1, "permanent_key");
        key.expires_at = None;
        repo.add_key(key).await;
        repo.add_methods(1, create_test_methods(1)).await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_permanent_key_12345").await;

        assert!(result.is_ok(), "Key with no expiration should work");
    }

    #[tokio::test]
    async fn test_authenticated_key_id_matches() {
        let repo = Arc::new(MockRepository::new());
        let key = create_test_api_key(42, "id_test_key");
        repo.add_key(key).await;
        repo.add_methods(42, create_test_methods(42)).await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_id_test_key_12345").await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().id, 42);
    }

    #[tokio::test]
    async fn test_key_name_preserved() {
        let repo = Arc::new(MockRepository::new());
        let key = create_test_api_key(1, "my_special_key_name");
        repo.add_key(key).await;
        repo.add_methods(1, create_test_methods(1)).await;

        let auth = ApiKeyAuth::new(repo as Arc<dyn ApiKeyRepository>);
        let result = auth.authenticate("rpc_my_special_key_name_12345").await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().name, "my_special_key_name");
    }
}
