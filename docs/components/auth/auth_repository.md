# Authentication Repository Module

## Overview

The authentication repository module (`crates/prism-core/src/auth/repository.rs`) provides database persistence for API key authentication in the Prism RPC aggregator. It implements a repository pattern that abstracts database operations for API keys, method permissions, quota management, and usage tracking.

**Key Responsibilities:**
- Store and retrieve API keys using SHA256 hashing for security
- Manage method-level permissions per API key
- Track daily request quotas and automatic quota resets
- Record usage statistics for analytics
- Support CRUD operations for API key lifecycle management
- Provide cache invalidation callbacks for real-time updates
- Enable database abstraction to easily switch between SQLite and PostgreSQL

**Current Implementation:**
The module provides a `SqliteRepository` implementation using SQLx for async database operations with connection pooling. The repository is designed to support high-concurrency workloads with proper transaction handling.

## Repository Trait

### `ApiKeyRepository` Trait

The `ApiKeyRepository` trait (`crates/prism-core/src/auth/repository.rs`) defines the contract for database operations, enabling easy swapping between database backends.

```rust
#[async_trait]
pub trait ApiKeyRepository: Send + Sync {
    // Authentication and lookup
    async fn find_and_verify_key(&self, plaintext_key: &str) -> Result<Option<ApiKey>, AuthError>;
    async fn find_by_blind_index(&self, blind_index: &str) -> Result<Option<ApiKey>, AuthError>;
    async fn find_by_hash(&self, key_hash: &str) -> Result<Option<ApiKey>, AuthError>;
    async fn get_methods(&self, api_key_id: i64) -> Result<Vec<MethodPermission>, AuthError>;

    // Usage
    async fn record_usage(&self, api_key_id: i64, usage: &UsageUpdate) -> Result<(), AuthError>;
    async fn get_usage_stats(&self, api_key_id: i64, days: i64) -> Result<Vec<UsageStats>, AuthError>;

    // Key management
    async fn create(&self, key: ApiKey, methods: Vec<String>) -> Result<String, AuthError>;
    async fn list_all(&self) -> Result<Vec<ApiKey>, AuthError>;
    async fn revoke(&self, name: &str) -> Result<(), AuthError>;
    async fn update_rate_limits(&self, name: &str, max_tokens: u32, refill_rate: u32) -> Result<(), AuthError>;
    async fn update_daily_limit(&self, name: &str, limit: Option<i64>) -> Result<(), AuthError>;
    async fn update_name(&self, id: i64, name: &str) -> Result<(), AuthError>;
    async fn update_allowed_methods(&self, id: i64, methods: Option<Vec<String>>) -> Result<(), AuthError>;
}
```

- `create` and `update_name` return `AuthError::KeyNameTaken` if another key has the name. If that key is revoked, it is renamed instead, for example from `production-api` to `production-api (revoked #12)`, where 12 is its id.
- `revoke`, `update_rate_limits` and `update_daily_limit` return `AuthError::KeyNotFound` if there is no key with the name.

## SQLite Implementation

### `SqliteRepository` Struct

**Location:** Lines 170-173 (`crates/prism-core/src/auth/repository.rs`)

```rust
pub struct SqliteRepository {
    pool: Pool<Sqlite>,
    cache_callback: Option<Box<dyn CacheInvalidationCallback>>,
}
```

**Fields:**
- `pool`: SQLx connection pool for efficient connection reuse and concurrency
- `cache_callback`: Optional callback for notifying caches about authentication changes

### Initialization

#### `new(database_url: &str) -> Result<Self, AuthError>`

**Location:** Lines 183-189 (`crates/prism-core/src/auth/repository.rs`)

Creates a new SQLite repository instance with a connection pool.

**Parameters:**
- `database_url`: SQLite connection string (e.g., "sqlite://api_keys.db" or "sqlite::memory:")

**Returns:**
- `Ok(SqliteRepository)`: Successfully connected to database
- `Err(AuthError::DatabaseError)`: Connection or migration failed

**Usage:**
```rust
let repo = SqliteRepository::new("sqlite://api_keys.db").await?;
```

**Connection Pool:**
The SQLx pool automatically:
- Manages multiple connections for concurrent requests
- Validates connections before use
- Handles connection recycling
- Provides async-safe connection distribution

**Important:**
If the database does not exist, this constructor creates the file and the tables from `db/init.sql`. It returns an error for a database whose `api_keys` table lacks the `blind_index` or `scope` column.

### Helper Methods

#### `row_to_api_key(row: &SqliteRow) -> Result<ApiKey, AuthError>`

**Location:** Lines 102-133 (`crates/prism-core/src/auth/repository.rs`)

Private helper function that converts a database row into an `ApiKey` struct. Centralizes the row-to-struct mapping logic that was previously duplicated across multiple query methods.

**Purpose:**
- Eliminates duplicate row mapping code across `find_by_blind_index()`, `find_by_hash()`, and `list_all()`
- Provides consistent error handling for field extraction
- Makes database schema changes easier to maintain (single point of change)

**Error Handling:**
- Uses `get_required()` for non-nullable fields (returns error if NULL or decode fails)
- Uses `get_u32()` for integer-to-u32 conversions (returns error on overflow)
- Handles optional fields with `row.get::<Option<T>, _>()` pattern

**Used By:**
- `find_by_blind_index()` (line 179)
- `find_by_hash()` (line 198)
- `list_all()` (line 369)

#### `get_required<T>(row: &SqliteRow, col: &str) -> Result<T, AuthError>`

**Location:** Lines 85-92

Generic helper for extracting required (non-nullable) fields from a database row with proper error messages.

#### `get_u32(row: &SqliteRow, col: &str) -> Result<u32, AuthError>`

**Location:** Lines 94-100

Helper for extracting `i64` database values and safely converting to `u32` with overflow checking.

#### `set_cache_callback(&mut self, callback: Box<dyn CacheInvalidationCallback>)`

**Location:** Lines 195-197 (`crates/prism-core/src/auth/repository.rs`)

Sets a callback for cache invalidation when authentication data changes.

**Parameters:**
- `callback`: Implementation of `CacheInvalidationCallback` trait

**Usage:**
```rust
let mut repo = SqliteRepository::new(&db_url).await?;
let callback = Box::new(CacheManagerCallback::new(cache_manager.clone()));
repo.set_cache_callback(callback);
```

**Note:**
Currently, the cache invalidation is a no-op for blockchain data caches, as authentication is enforced at the middleware layer before cache access. This design prevents unnecessary cache flushes when API keys are modified.

## Database Schema

### `api_keys` Table

**Location:** `db/init.sql` Lines 2-23

Stores API key records with rate limiting, quota, and metadata.

```sql
CREATE TABLE api_keys (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    key_hash TEXT NOT NULL UNIQUE,          -- Argon2 hash of the actual key
    blind_index TEXT NOT NULL UNIQUE,       -- SHA-256 (hex) used to look up the key
    name TEXT NOT NULL UNIQUE,              -- Human-readable identifier
    description TEXT,                         -- Optional description

    -- Rate limiting configuration
    rate_limit_max_tokens INTEGER NOT NULL DEFAULT 100,
    rate_limit_refill_rate INTEGER NOT NULL DEFAULT 10,  -- tokens per second

    -- Quotas
    daily_request_limit INTEGER,            -- NULL means unlimited
    daily_requests_used INTEGER NOT NULL DEFAULT 0,
    quota_reset_at TIMESTAMP NOT NULL,

    -- Metadata
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    last_used_at TIMESTAMP,
    is_active BOOLEAN NOT NULL DEFAULT 1,
    expires_at TIMESTAMP,                    -- NULL means never expires
    scope TEXT NOT NULL DEFAULT 'rpc'        -- 'rpc', 'admin' or 'full'
);
```

**Key Columns:**
- `key_hash`: Argon2 hash of the raw API key. The raw key is NEVER stored.
- `blind_index`: SHA-256 hash of the raw API key (64 hex characters), used to find the key
- `name`: Unique human-readable name for administrative purposes (e.g., "production-app")
- `rate_limit_max_tokens`: Maximum tokens in the rate limiter bucket (burst capacity)
- `rate_limit_refill_rate`: Tokens added per second (sustained rate)
- `daily_request_limit`: Maximum requests per day (NULL = unlimited)
- `daily_requests_used`: Current day's usage counter
- `quota_reset_at`: When to reset `daily_requests_used` to 0
- `is_active`: Soft-delete flag (0 = revoked, 1 = active)
- `expires_at`: Hard expiration date (NULL = never expires)

**Indexes:**
- `idx_api_keys_blind_index`: Fast lookup by blind index (used on every authentication)
- `idx_api_keys_hash`: Fast lookup by key hash
- `idx_api_keys_active`: Filter active keys efficiently

### `api_key_methods` Table

**Location:** `db/init.sql` Lines 26-35

Stores method-level permissions and per-method quotas.

```sql
CREATE TABLE api_key_methods (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    api_key_id INTEGER NOT NULL,
    method_name TEXT NOT NULL,
    max_requests_per_day INTEGER,           -- Per-method daily limit
    requests_today INTEGER NOT NULL DEFAULT 0,

    FOREIGN KEY (api_key_id) REFERENCES api_keys(id) ON DELETE CASCADE,
    UNIQUE(api_key_id, method_name)
);
```

**Key Columns:**
- `api_key_id`: Foreign key to `api_keys.id`
- `method_name`: JSON-RPC method name (e.g., "eth_blockNumber", "eth_getLogs")
- `max_requests_per_day`: Per-method daily limit (NULL = unlimited)
- `requests_today`: Current day's usage counter for this specific method

**Constraints:**
- `CASCADE DELETE`: When an API key is deleted, all method permissions are automatically deleted
- `UNIQUE(api_key_id, method_name)`: Each method can only appear once per API key

**Index:**
- `idx_api_key_methods_lookup`: Fast lookup of methods for a specific API key

**Allowlist Design:**
A key with entries in this table may only use these methods. A key without entries may use all methods.

### `api_key_usage` Table

**Location:** `db/init.sql` Lines 37-49

Stores historical usage analytics for reporting and monitoring.

```sql
CREATE TABLE api_key_usage (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    api_key_id INTEGER NOT NULL,
    date DATE NOT NULL,
    method_name TEXT NOT NULL,
    request_count INTEGER NOT NULL DEFAULT 0,
    total_latency_ms INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,

    FOREIGN KEY (api_key_id) REFERENCES api_keys(id) ON DELETE CASCADE,
    UNIQUE(api_key_id, date, method_name)
);
```

**Key Columns:**
- `date`: The date for this usage record (daily granularity)
- `request_count`: Total requests for this method on this date
- `total_latency_ms`: Cumulative latency for averaging
- `error_count`: Failed requests for this method on this date

**Note:**
`record_usage()` fills this table. The admin API and `prism-cli auth stats` show its content.

## CRUD Operations

### Creating API Keys

#### `create(&self, key: ApiKey, methods: Vec<String>) -> Result<String, AuthError>`

**Location:** Lines 268-313

Creates a new API key with associated method permissions in a single transaction.

**Parameters:**
- `key`: `ApiKey` struct with all fields populated (except `id` which is auto-assigned)
- `methods`: List of allowed JSON-RPC method names

**Returns:**
- `Ok(String)`: The key hash that was inserted
- `Err(AuthError::DatabaseError)`: Transaction failed

**Transaction Flow:**
1. **Begin Transaction** (Line 269-270)
2. **Insert API Key** (Lines 272-295):
   - Inserts into `api_keys` table
   - Returns auto-generated ID via `last_insert_rowid()`
3. **Insert Methods** (Lines 297-309):
   - Inserts one row per method into `api_key_methods`
   - Sets default `max_requests_per_day = 1000`
4. **Commit Transaction** (Line 311)
5. **Return Hash** (Line 312)

**Important:**
- The transaction ensures atomicity - either both the key and all methods are created, or nothing is
- If any method insert fails, the entire transaction is rolled back
- The `key.key_hash` passed in should be generated using `ApiKey::hash_key(raw_key)`
- The raw key string is NEVER stored - only the hash

**Usage Example:**
```rust
// Generate secure random key
let raw_key = ApiKey::generate()?;  // e.g., "rpc_aBc123XyZ..."
let key_hash = ApiKey::hash_key(&raw_key);

let api_key = ApiKey {
    id: 0,  // Will be auto-assigned
    key_hash: key_hash.clone(),
    name: "my-app".to_string(),
    description: Some("Production application".to_string()),
    rate_limit_max_tokens: 100,
    rate_limit_refill_rate: 10,
    daily_request_limit: Some(100000),
    daily_requests_used: 0,
    quota_reset_at: Utc::now() + Duration::days(1),
    created_at: Utc::now(),
    updated_at: Utc::now(),
    last_used_at: None,
    is_active: true,
    expires_at: Some(Utc::now() + Duration::days(365)),
};

let methods = vec![
    "eth_blockNumber".to_string(),
    "eth_getBlockByNumber".to_string(),
    "eth_getLogs".to_string(),
];

repo.create(api_key, methods).await?;

// CRITICAL: Save raw_key securely - it cannot be retrieved later!
println!("API Key (save this): {}", raw_key);
```

### Reading API Keys

#### `find_by_hash(&self, key_hash: &str) -> Result<Option<ApiKey>, AuthError>`

**Location:** Lines 105-153

Looks up an API key by its SHA256 hash. This is the primary method used during authentication.

**Parameters:**
- `key_hash`: SHA-256 hash of the raw API key (64 hex characters)

**Returns:**
- `Ok(Some(ApiKey))`: Key found and is active
- `Ok(None)`: Key not found or is inactive
- `Err(AuthError::DatabaseError)`: Query failed

**Query:**
```sql
SELECT id, key_hash, name, description,
       rate_limit_max_tokens, rate_limit_refill_rate,
       daily_request_limit, daily_requests_used,
       quota_reset_at, created_at, updated_at,
       last_used_at, is_active, expires_at
FROM api_keys
WHERE key_hash = ? AND is_active = 1
```

**Performance:**
- Uses `idx_api_keys_hash` index for O(log n) lookup
- Typical query time: 1-2ms on SQLite
- This is the hot path for authentication - cache aggressively

**Note:**
The query filters `is_active = 1`, so revoked keys return `None` rather than an inactive key record.

#### `list_all(&self) -> Result<Vec<ApiKey>, AuthError>`

**Location:** Lines 315-365

Retrieves all API keys (both active and inactive) sorted by creation date.

**Returns:**
- `Ok(Vec<ApiKey>)`: List of all keys (newest first)
- `Err(AuthError::DatabaseError)`: Query failed

**Query:**
```sql
SELECT id, key_hash, name, description,
       rate_limit_max_tokens, rate_limit_refill_rate,
       daily_request_limit, daily_requests_used,
       quota_reset_at, created_at, updated_at,
       last_used_at, is_active, expires_at
FROM api_keys
ORDER BY created_at DESC
```

**Usage:**
This is primarily for administrative interfaces (CLI tools, management dashboards) to list all keys.

**Security Note:**
Only the hash is returned, not the raw key. The raw key cannot be retrieved after creation.

### Updating API Keys

#### `revoke(&self, name: &str) -> Result<(), AuthError>`

**Location:** Lines 367-386

Soft-deletes an API key by setting `is_active = 0`.

**Parameters:**
- `name`: The human-readable name of the key to revoke

**Returns:**
- `Ok(())`: Key successfully revoked
- `Err(AuthError::DatabaseError)`: Update failed

**Query:**
```sql
UPDATE api_keys
SET is_active = 0
WHERE name = ?
```

**Behavior:**
- Does not delete the record - only marks as inactive
- Preserves historical data and quota usage
- Method permissions remain in database
- Authentication will immediately fail for this key (with cache delay)

**Cache Consideration:**
Due to the 60-second authentication cache TTL in the middleware, requests using this key may continue to succeed for up to 60 seconds after revocation. This is logged but considered acceptable for the performance benefit.

#### `update_rate_limits(&self, name: &str, max_tokens: u32, refill_rate: u32) -> Result<(), AuthError>`

**Location:** Lines 388-411

Updates the rate limiting configuration for an existing API key.

**Parameters:**
- `name`: The human-readable name of the key
- `max_tokens`: New maximum token bucket size
- `refill_rate`: New refill rate (tokens per second)

**Returns:**
- `Ok(())`: Rate limits successfully updated
- `Err(AuthError::DatabaseError)`: Update failed

**Query:**
```sql
UPDATE api_keys
SET rate_limit_max_tokens = ?, rate_limit_refill_rate = ?
WHERE name = ?
```

**Usage Example:**
```rust
// Increase rate limit for production key
repo.update_rate_limits("production-app", 500, 50).await?;
```

**Cache Consideration:**
Like revocation, changes take up to 60 seconds to propagate to active cached sessions.

## Method Permissions

### `get_methods(&self, api_key_id: i64) -> Result<Vec<MethodPermission>, AuthError>`

**Location:** Lines 155-179

Retrieves all method permissions for a specific API key.

**Parameters:**
- `api_key_id`: The database ID of the API key

**Returns:**
- `Ok(Vec<MethodPermission>)`: List of allowed methods with quota information
- `Err(AuthError::DatabaseError)`: Query failed

**Query:**
```sql
SELECT id, api_key_id, method_name,
       max_requests_per_day, requests_today
FROM api_key_methods
WHERE api_key_id = ?
```

**Usage:**
This method is called during authentication to build the `allowed_methods` list in `AuthenticatedKey`. The middleware uses this list to enforce method-level permissions.

**MethodPermission Structure:**
```rust
pub struct MethodPermission {
    pub id: i64,
    pub api_key_id: i64,
    pub method_name: String,
    pub max_requests_per_day: Option<i64>,
    pub requests_today: i64,
}
```

**Performance:**
- Uses `idx_api_key_methods_lookup` index for fast lookup
- Returns empty vector if no methods are configured (denies all requests)

## Usage and Quotas

`ApiKeyAuth` (see [middleware_auth.md](../middleware/middleware_auth.md)) enforces the limits in memory and calls `record_usage` every few seconds with the usage since the last call. The repository only stores it:

- If `new_window_end` is set, a new daily window started. The stored counters restart from zero and `quota_reset_at` is set to the new end.
- `quota_requests` are added to `api_keys.daily_requests_used` and `api_key_methods.requests_today`, and `last_used_at` is updated.
- `finished_requests`, `errors` and `latency_ms` are added to the row of the day (UTC) in `api_key_usage`.

One call is one transaction, so a failed call can be repeated without counting twice.

`daily_requests_used` keeps its old value after a window ended, until the next request. `ApiKey::requests_in_window()` takes this into account.

## Connection Pooling

### SQLx Pool Configuration

**Location:** Lines 80-82, 90-92

The `SqliteRepository` uses SQLx's connection pool for efficient connection management.

**Pool Characteristics:**
- **Type**: `Pool<Sqlite>` from SQLx
- **Async**: All operations are non-blocking
- **Shared**: The pool is cloned (Arc internally) and shared across threads
- **Configuration**: Uses SQLx defaults (typically 10 connections for SQLite)

**Default Behavior:**
- Creates connections lazily as needed
- Validates connections before use
- Recycles connections after queries
- Handles connection failures with retries
- Thread-safe for concurrent access

**Usage in Server:**
```rust
let repo = SqliteRepository::new(&database_url).await?;
let repo = Arc::new(repo);  // Share across middleware
```

**Concurrency:**
SQLite in WAL (Write-Ahead Logging) mode supports:
- Multiple concurrent readers (unlimited)
- Single concurrent writer
- Write contention is handled via internal locking

**Performance Implications:**
- Read queries (authentication): Highly concurrent, no blocking
- Write queries (quota increments): Serialized by SQLite, potential bottleneck at high write rates
- Typical throughput: 500-1000 writes/sec, unlimited reads/sec

## Error Handling

### Error Types

**Location:** `crates/prism-core/src/auth/mod.rs` Lines 6-34

The repository uses the `AuthError` enum for all error cases:

```rust
pub enum AuthError {
    InvalidApiKey,              // Key not found
    ExpiredApiKey,              // Key expired
    InactiveApiKey,             // Key revoked
    MethodNotAllowed(String),   // Method not permitted
    RateLimitExceeded,          // Rate limit hit
    QuotaExceeded,              // Daily quota exceeded
    DatabaseError(String),      // Database operation failed
    ConfigError(String),        // Configuration invalid
    KeyGenerationError(String), // Key generation failed
}
```

### Database Error Handling

**Pattern Used Throughout Repository:**
```rust
.await
.map_err(|e| AuthError::DatabaseError(e.to_string()))?
```

**Where Applied:**
- All SQLx query executions (Lines 119-120, 167, 193, etc.)
- Pool connections (Line 91-92)
- Transaction operations (Line 270, 311)

**Error Information:**
- Original SQLx error is converted to string and wrapped
- Error includes query-specific context from SQLx
- Common errors: "no such table", "UNIQUE constraint failed", "database locked"

**Logging:**
Database errors are typically logged by the middleware or caller, not within the repository itself. The repository focuses on error propagation.

### Transaction Error Handling

**Location:** Lines 268-312 (create method)

Transactions provide automatic rollback on error:

```rust
let mut tx = self.pool.begin().await.map_err(|e| AuthError::DatabaseError(e.to_string()))?;

// ... multiple queries ...

tx.commit().await.map_err(|e| AuthError::DatabaseError(e.to_string()))?;
```

**Rollback Behavior:**
- If any query fails before `commit()`, the transaction is automatically rolled back
- No partial state is committed to the database
- Original error is propagated to caller

**Usage:**
The `create()` method is the only operation using transactions, as it modifies multiple tables atomically.

## Migration and Initialization

### Database Schema Creation

**Location:** `db/init.sql`

`SqliteRepository::new` creates the database from this file when it does not exist yet. The file is compiled into the server and the CLI, so nothing has to be run by hand. To create the database yourself:

```bash
sqlite3 db/auth.db < db/init.sql
```

**Schema Components:**
1. **Tables**: `api_keys`, `api_key_methods`, `api_key_usage`
2. **Indexes**: 5 indexes for performance
3. **Constraints**: Foreign keys, unique constraints

Existing tables are never changed. There is no migration system yet.

**Future Enhancements:**
Consider adding a migration system using tools like:
- SQLx's compile-time verified migrations
- Refinery or Diesel migrations
- Custom migration runner in the CLI tool

### In-Memory Testing

**Location:** Lines 463-478

For testing, you can use in-memory databases:

```rust
let repo = SqliteRepository::new(":memory:").await?;
// The tables exist, the database has no keys yet
```

**Note:**
The contents of an in-memory database are lost when the connection closes.

## Usage Examples

### Example 1: Complete API Key Creation Flow

```rust
use prism_core::auth::{
    api_key::ApiKey,
    repository::{SqliteRepository, ApiKeyRepository},
};
use chrono::{Utc, Duration};
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize repository
    let repo = SqliteRepository::new("sqlite://api_keys.db").await?;
    let repo = Arc::new(repo);

    // Generate secure random key
    let raw_key = ApiKey::generate()?;
    println!("Generated API key: {}", raw_key);

    // Hash the key for storage
    let key_hash = ApiKey::hash_key(&raw_key);

    // Build API key record
    let api_key = ApiKey {
        id: 0,  // Auto-assigned
        key_hash,
        name: "production-app".to_string(),
        description: Some("Main production application".to_string()),
        rate_limit_max_tokens: 100,
        rate_limit_refill_rate: 10,
        daily_request_limit: Some(100000),
        daily_requests_used: 0,
        quota_reset_at: Utc::now() + Duration::days(1),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        last_used_at: None,
        is_active: true,
        expires_at: Some(Utc::now() + Duration::days(365)),
    };

    // Define allowed methods
    let methods = vec![
        "eth_blockNumber".to_string(),
        "eth_getBlockByNumber".to_string(),
        "eth_getBlockByHash".to_string(),
        "eth_getLogs".to_string(),
        "eth_getTransactionByHash".to_string(),
        "eth_getTransactionReceipt".to_string(),
    ];

    // Create in database
    repo.create(api_key, methods).await?;
    println!("API key created successfully");

    // CRITICAL: Save raw_key securely - cannot retrieve later
    // Store in password manager, environment variable, or secure vault

    Ok(())
}
```

### Example 2: Administrative Operations

```rust
use prism_core::auth::repository::{SqliteRepository, ApiKeyRepository};

async fn admin_operations(repo: &SqliteRepository) -> Result<(), Box<dyn std::error::Error>> {
    // List all API keys
    let keys = repo.list_all().await?;
    println!("Total API keys: {}", keys.len());

    for key in &keys {
        println!("- {} ({}): active={}, requests={}/{:?}",
            key.name,
            &key.key_hash[..16],  // Show first 16 chars of hash
            key.is_active,
            key.daily_requests_used,
            key.daily_request_limit
        );
    }

    // Revoke a compromised key
    repo.revoke("compromised-key").await?;
    println!("Key revoked");

    // Update rate limits for high-traffic key
    repo.update_rate_limits("production-app", 500, 50).await?;
    println!("Rate limits updated");

    Ok(())
}
```

## Cache Invalidation Callbacks

### `CacheInvalidationCallback` Trait

**Location:** Lines 11-18

Defines a callback interface for notifying caches when authentication data changes.

```rust
#[async_trait]
pub trait CacheInvalidationCallback: Send + Sync {
    async fn invalidate_cache(&self);
    fn invalidate_key(&self, api_key: &str);
}
```

**Methods:**
- `invalidate_cache()`: Full cache flush when multiple keys change
- `invalidate_key()`: Targeted invalidation for a specific key

### `CacheManagerCallback` Implementation

**Location:** Lines 20-48

Integrates with the `CacheManager` for blockchain data caches.

```rust
pub struct CacheManagerCallback {
    cache_manager: Arc<CacheManager>,
}
```

**Current Behavior:**
Both methods are no-ops with informational logging:

```rust
async fn invalidate_cache(&self) {
    tracing::info!(
        "Authentication change detected - cache invalidation not required for blockchain data"
    );
}

fn invalidate_key(&self, api_key: &str) {
    tracing::info!("API key change detected for key {} - cache invalidation not required for blockchain data", api_key);
}
```

**Design Rationale:**
The blockchain data cache (blocks, transactions, logs) is independent of authentication state. Authentication is enforced at the middleware layer BEFORE cache access, so cache invalidation on auth changes would be wasteful.

**When It Matters:**
If you implement application-level caching where cached responses include user-specific data or permissions, you would need to implement actual cache invalidation in these callbacks.

## Performance Characteristics

### Query Performance

**find_by_hash()**: 1-2ms
- Single indexed lookup on `key_hash`
- Most frequently called operation
- Hot path for every authentication

**get_methods()**: 0.5-1ms
- Indexed lookup on `api_key_id`
- Called once per authentication (cache miss)
- Returns 5-20 rows typically

**record_usage()**
- One transaction with a few updates per used method
- Called every 10 seconds per key with new usage, not for every request

**create()**: 5-10ms
- Transaction with multiple inserts
- Called rarely (administrative operation)
- Includes index updates

**list_all()**: 10-100ms
- Full table scan (no WHERE clause)
- Scales linearly with number of keys
- Administrative operation only

### Concurrency

**Read Concurrency:**
- SQLite in WAL mode: Unlimited concurrent readers
- No blocking between read operations
- `find_by_hash()` and `get_methods()` scale horizontally

**Write Concurrency:**
- SQLite: Single writer at a time
- Write operations serialized internally
- Bottleneck at ~500-1000 writes/sec
- `record_usage()` is the primary write path

**Connection Pool:**
- Default: 10 connections
- Sufficient for read-heavy workloads
- Consider increasing for write-heavy scenarios

### Optimization Recommendations

1. **Authentication Caching (Implemented)**:
   - Middleware caches authentication results for 60 seconds
   - Reduces database load by 95%+
   - Cache hit: 100-200ns vs 1-2ms database lookup

2. **Batched Usage Updates (Implemented)**:
   - `ApiKeyAuth` counts usage in memory and calls `record_usage()` every 10 seconds

3. **Read Replicas**:
   - For multi-server deployments, use PostgreSQL with read replicas
   - Repository trait allows easy migration
   - Write to primary, read from replicas

4. **Index Monitoring**:
   - All critical queries use indexes (verified in schema)
   - Monitor query plans with `EXPLAIN QUERY PLAN`

5. **Connection Pool Tuning**:
   - Increase pool size for write-heavy workloads
   - Monitor connection wait times
   - Consider connection timeout configuration

## Related Components

**Integration Points:**

- **`crates/prism-core/src/auth/api_key.rs`**: Defines `ApiKey` and `MethodPermission` structs, key generation and hashing (Lines 1-99)

- **`crates/prism-core/src/middleware/auth.rs`**: Uses repository for authentication, implements 60-second caching layer (Lines 1-117)

- **`crates/prism-core/src/auth/mod.rs`**: Defines `AuthError` enum and `AuthenticatedKey` struct (Lines 6-46)

- **`crates/server/src/main.rs`**: Initializes repository during server startup, sets up cache callback (Lines 219-231)

- **`db/init.sql`**: Database schema definition with tables and indexes (Lines 1-55)

**Documentation:**

- See `docs/components/middleware/middleware_auth.md` for complete authentication flow and middleware integration

- See `architecture.md` for system-level authentication architecture

**CLI Integration:**

The CLI tool uses this repository for administrative commands:
- `prism-cli auth create`: Creates new API keys
- `prism-cli auth list`: Lists all keys
- `prism-cli auth revoke`: Revokes keys
- `prism-cli auth update-limits`: Updates rate limits

## Testing

### Unit Tests

**Location:** Lines 414-479

The module includes tests for cache callback integration:

```rust
#[tokio::test]
async fn test_cache_manager_callback_integration() {
    let chain_state = Arc::new(ChainState::new());
    let config = CacheManagerConfig::default();
    let cache_manager = Arc::new(
        CacheManager::new(&config, chain_state).expect("Failed to create cache manager")
    );
    let callback = CacheManagerCallback::new(cache_manager.clone());

    callback.invalidate_cache().await;
    callback.invalidate_key("test-key");

    // No panic means success
}

#[tokio::test]
async fn test_repository_callback_integration() {
    let repo = SqliteRepository::new(":memory:").await;
    assert!(repo.is_ok());

    let mut repo = repo.unwrap();
    let (test_callback, called) = TestCallback::new();

    repo.set_cache_callback(Box::new(test_callback));
    assert!(!called.load(Ordering::SeqCst));
}
```

### Integration Testing

**Recommended Test Coverage:**

1. **CRUD Operations**:
   - Create key with methods
   - Find by hash (found and not found)
   - List all keys
   - Revoke key
   - Update rate limits

2. **Quota Management**:
   - Increment usage tracking
   - Quota reset when period expires
   - Per-method quota tracking

3. **Concurrency**:
   - Concurrent reads (no blocking)
   - Concurrent writes (serialization)
   - Transaction isolation

4. **Error Handling**:
   - Database connection failures
   - Constraint violations (unique key hash)
   - Foreign key violations

5. **Performance**:
   - Benchmark authentication flow
   - Stress test write throughput
   - Measure query latency under load

### Test Database Setup

```rust
async fn setup_test_db() -> SqliteRepository {
    // Creates the tables as well
    SqliteRepository::new(":memory:").await.unwrap()
}
```

## Security Considerations

### Key Hashing

- **Algorithm**: SHA-256 (cryptographically secure)
- **Storage**: Only hashes are stored, never plaintext keys
- **Recovery**: Lost keys cannot be recovered - users must create new keys
- **Rainbow Tables**: Infeasible due to high-entropy key generation

### API Key Generation

- **Entropy Source**: `ring::rand::SystemRandom` (CSPRNG)
- **Length**: 32 characters from 62-character charset = ~190 bits of entropy
- **Format**: `rpc_` prefix + 32 random alphanumeric characters
- **Collision Risk**: Negligible (1 in 2^190)

### SQL Injection Protection

- **All queries use parameterized statements** (e.g., `WHERE key_hash = ?`)
- **No string concatenation** for query building
- **SQLx compile-time verification** ensures type safety

### Database Security

- **Connection String**: Should use file permissions to restrict access
- **Encryption at Rest**: Not implemented - relies on filesystem encryption
- **Audit Trail**: `api_key_usage` table provides request history
- **Soft Deletes**: Revoked keys preserved for audit purposes

### Concurrency Safety

- **No SQL Transactions**: Most operations are atomic single-row updates
- **Transaction for Creates**: Ensures atomicity of key + methods insertion
- **Row-Level Locking**: SQLite handles concurrent updates correctly
- **No Race Conditions**: Quota resets are idempotent

### Rate Limit Bypass Risk

**60-Second Cache Window:**
- Revoked keys may work for up to 60 seconds
- Permission changes delayed by cache TTL
- Rate limit changes delayed by cache TTL

**Mitigation:**
- Acceptable trade-off for 95%+ performance improvement
- Critical revocations should also block at network/firewall level
- Consider shorter TTL for high-security deployments

## Migration Guide: SQLite to PostgreSQL

The repository trait enables easy migration to PostgreSQL for production deployments.

### Implementation Steps

1. **Create PostgresRepository struct**:
```rust
pub struct PostgresRepository {
    pool: Pool<Postgres>,
    cache_callback: Option<Box<dyn CacheInvalidationCallback>>,
}
```

2. **Implement ApiKeyRepository trait**:
   - Same method signatures
   - Use PostgreSQL-specific SQL syntax where needed
   - Handle PostgreSQL-specific error types

3. **Update SQL Queries**:
   - `AUTOINCREMENT` → `SERIAL`
   - `CURRENT_TIMESTAMP` remains the same
   - `BOOLEAN` remains the same
   - `RETURNING id` instead of `last_insert_rowid()`

4. **Connection Pooling**:
   - Use `PgPool` instead of `SqlitePool`
   - Configure pool size for production load
   - Enable connection health checks

5. **Configuration**:
   - Add `DATABASE_TYPE=postgres` to config
   - Update connection string format
   - Handle SSL/TLS for remote databases

### Performance Comparison

**SQLite**:
- Embedded, no network latency
- Single-writer bottleneck at ~1000 writes/sec
- Excellent for single-server deployments
- Simple operational model

**PostgreSQL**:
- Network overhead (~1-2ms additional latency)
- MVCC enables concurrent writes (5000-10000 writes/sec)
- Scales to multiple servers with replication
- Requires separate database server management

### When to Migrate

**Stick with SQLite if:**
- Single-server deployment
- <500 authenticated requests/sec
- Simple operational requirements
- Development/testing environments

**Migrate to PostgreSQL if:**
- Multi-server deployment
- >1000 authenticated requests/sec
- Need read replicas
- Enterprise reliability requirements
- Existing PostgreSQL infrastructure

The repository abstraction makes this migration straightforward - no changes required to calling code.
