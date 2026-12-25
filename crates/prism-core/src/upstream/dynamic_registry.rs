//! Dynamic upstream registry for tracking dynamically-added upstreams.
//!
//! Dynamic upstreams are added via the admin API at runtime. They are stored in a file, so that
//! they are still there after a restart.

use crate::types::UpstreamConfig;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{debug, error, info};

/// Configuration for a dynamically-added upstream.
///
/// This is persisted to disk and contains all information needed to reconstruct
/// the upstream after a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DynamicUpstreamConfig {
    pub id: String,
    pub name: String,
    pub url: String,
    pub ws_url: Option<String>,
    pub weight: u32,
    pub chain_id: u64,
    pub timeout_seconds: u64,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl DynamicUpstreamConfig {
    /// Failures after which the circuit breaker of a dynamic upstream opens.
    pub const CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
    /// Seconds until a dynamic upstream is tried again after its circuit breaker opened.
    pub const CIRCUIT_BREAKER_TIMEOUT_SECONDS: u64 = 60;

    /// Returns the configuration for the load balancer.
    #[must_use]
    pub fn to_upstream_config(&self) -> UpstreamConfig {
        UpstreamConfig {
            name: Arc::from(self.name.as_str()),
            url: self.url.clone(),
            ws_url: self.ws_url.clone(),
            weight: self.weight,
            chain_id: self.chain_id,
            timeout_seconds: self.timeout_seconds,
            supports_websocket: self.ws_url.is_some(),
            circuit_breaker_threshold: Self::CIRCUIT_BREAKER_THRESHOLD,
            circuit_breaker_timeout_seconds: Self::CIRCUIT_BREAKER_TIMEOUT_SECONDS,
        }
    }
}

/// Registry for tracking dynamically-added upstreams.
///
/// It only knows dynamic upstreams. `UpstreamManager` makes sure that they do not use the name of
/// a configured one.
pub struct DynamicUpstreamRegistry {
    /// Dynamically-added upstreams indexed by ID.
    dynamic_upstreams: RwLock<HashMap<String, DynamicUpstreamConfig>>,
    /// Optional file path for persistence.
    storage_path: Option<PathBuf>,
}

impl DynamicUpstreamRegistry {
    /// Creates a new dynamic upstream registry.
    ///
    /// # Arguments
    ///
    /// * `storage_path` - Optional path to JSON file for persisting dynamic upstreams
    #[must_use]
    pub fn new(storage_path: Option<PathBuf>) -> Self {
        Self { dynamic_upstreams: RwLock::new(HashMap::new()), storage_path }
    }

    /// Returns the file in which dynamic upstreams are stored, if there is one.
    #[must_use]
    pub fn storage_path(&self) -> Option<&Path> {
        self.storage_path.as_deref()
    }

    /// Adds a dynamic upstream to the registry.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - An upstream with the same name already exists
    pub fn add(&self, config: &DynamicUpstreamConfig) -> Result<String, String> {
        let id = config.id.clone();
        {
            let mut upstreams = self.dynamic_upstreams.write();
            if upstreams.values().any(|u| u.name == config.name) {
                return Err(format!(
                    "Cannot add dynamic upstream '{}': name already exists",
                    config.name
                ));
            }
            upstreams.insert(id.clone(), config.clone());
        }

        // Persist to disk
        if let Err(e) = self.save_to_disk() {
            error!(error = %e, "failed to persist dynamic upstreams");
            // Don't fail the operation, but log the error
        }

        info!(id = %id, name = %config.name, "added dynamic upstream");
        Ok(id)
    }

    /// Updates a dynamic upstream.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The upstream ID doesn't exist
    /// - The new name conflicts with another dynamic upstream
    pub fn update(&self, id: &str, updates: DynamicUpstreamUpdate) -> Result<(), String> {
        let mut upstreams = self.dynamic_upstreams.write();

        if let Some(ref new_name) = updates.name {
            if upstreams.values().any(|u| u.id != id && &u.name == new_name) {
                return Err(format!("Cannot rename to '{new_name}': name already exists"));
            }
        }

        let config = upstreams
            .get_mut(id)
            .ok_or_else(|| format!("Dynamic upstream '{id}' not found"))?;

        // Apply updates
        if let Some(name) = updates.name {
            config.name = name;
        }
        if let Some(url) = updates.url {
            config.url = url;
        }
        if let Some(ws_url) = updates.ws_url {
            config.ws_url = ws_url;
        }
        if let Some(weight) = updates.weight {
            config.weight = weight;
        }
        if let Some(enabled) = updates.enabled {
            config.enabled = enabled;
        }

        // Update timestamp
        config.updated_at = chrono::Utc::now().to_rfc3339();

        drop(upstreams);

        // Persist to disk
        if let Err(e) = self.save_to_disk() {
            error!(error = %e, "failed to persist dynamic upstreams");
        }

        info!(id = %id, "updated dynamic upstream");
        Ok(())
    }

    /// Removes a dynamic upstream from the registry.
    ///
    /// # Errors
    ///
    /// Returns an error if the upstream ID doesn't exist.
    pub fn remove(&self, id: &str) -> Result<DynamicUpstreamConfig, String> {
        let mut upstreams = self.dynamic_upstreams.write();

        let config = upstreams
            .remove(id)
            .ok_or_else(|| format!("Dynamic upstream '{id}' not found"))?;

        drop(upstreams);

        // Persist to disk
        if let Err(e) = self.save_to_disk() {
            error!(error = %e, "failed to persist dynamic upstreams");
        }

        info!(id = %id, name = %config.name, "removed dynamic upstream");
        Ok(config)
    }

    /// Gets a dynamic upstream by ID.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<DynamicUpstreamConfig> {
        let upstreams = self.dynamic_upstreams.read();
        upstreams.get(id).cloned()
    }

    /// Gets a dynamic upstream by name.
    #[must_use]
    pub fn get_by_name(&self, name: &str) -> Option<DynamicUpstreamConfig> {
        self.dynamic_upstreams.read().values().find(|u| u.name == name).cloned()
    }

    /// Lists all dynamic upstreams, oldest first.
    #[must_use]
    pub fn list_all(&self) -> Vec<DynamicUpstreamConfig> {
        let mut upstreams: Vec<_> = self.dynamic_upstreams.read().values().cloned().collect();
        upstreams.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        upstreams
    }

    /// Loads dynamic upstreams from disk.
    ///
    /// # Errors
    ///
    /// Returns an error if file reading or JSON parsing fails.
    pub fn load_from_disk(&self) -> Result<(), std::io::Error> {
        let Some(ref path) = self.storage_path else {
            return Ok(()); // No storage path configured
        };

        if !path.exists() {
            debug!("no dynamic upstreams file found, starting fresh");
            return Ok(());
        }

        let contents = fs::read_to_string(path)?;
        let configs: Vec<DynamicUpstreamConfig> = serde_json::from_str(&contents)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let mut upstreams = self.dynamic_upstreams.write();
        upstreams.clear();
        for config in configs {
            upstreams.insert(config.id.clone(), config);
        }

        info!(
            count = upstreams.len(),
            path = %path.display(),
            "loaded dynamic upstreams from disk"
        );

        Ok(())
    }

    /// Saves dynamic upstreams to disk. This also happens after every change.
    ///
    /// # Errors
    ///
    /// Returns an error if file writing or JSON serialization fails.
    pub fn save_to_disk(&self) -> Result<(), std::io::Error> {
        let Some(ref path) = self.storage_path else {
            return Ok(()); // No storage path configured
        };

        let configs = self.list_all();

        // Create parent directory if needed
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let contents = serde_json::to_string_pretty(&configs)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        // A crash must not leave half a file, and URLs often contain keys
        let temp_path = path.with_extension("tmp");
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp_path, path)?;

        debug!(
            count = configs.len(),
            path = %path.display(),
            "saved dynamic upstreams to disk"
        );

        Ok(())
    }
}

/// Updates to apply to a dynamic upstream.
#[derive(Debug, Clone, Default)]
pub struct DynamicUpstreamUpdate {
    pub name: Option<String>,
    pub url: Option<String>,
    pub ws_url: Option<Option<String>>,
    pub weight: Option<u32>,
    pub enabled: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_config(id: &str, name: &str) -> DynamicUpstreamConfig {
        DynamicUpstreamConfig {
            id: id.to_string(),
            name: name.to_string(),
            url: format!("https://{name}.example.com"),
            ws_url: None,
            weight: 100,
            chain_id: 1,
            timeout_seconds: 30,
            enabled: true,
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }

    #[test]
    fn test_add_dynamic_upstream() {
        let registry = DynamicUpstreamRegistry::new(None);
        let config = create_test_config("1", "test-upstream");

        let result = registry.add(&config);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "1");

        let retrieved = registry.get("1");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().name, "test-upstream");
    }

    #[test]
    fn test_duplicate_name_rejection() {
        let registry = DynamicUpstreamRegistry::new(None);

        let config1 = create_test_config("1", "test-upstream");
        let config2 = create_test_config("2", "test-upstream");

        assert!(registry.add(&config1).is_ok());
        assert!(registry.add(&config2).is_err());
    }

    #[test]
    fn test_update_upstream() {
        let registry = DynamicUpstreamRegistry::new(None);
        let config = create_test_config("1", "test-upstream");

        registry.add(&config).unwrap();

        let updates = DynamicUpstreamUpdate {
            name: Some("updated-name".to_string()),
            weight: Some(200),
            ..Default::default()
        };

        let result = registry.update("1", updates);
        assert!(result.is_ok());

        let retrieved = registry.get("1").unwrap();
        assert_eq!(retrieved.name, "updated-name");
        assert_eq!(retrieved.weight, 200);
    }

    #[test]
    fn test_remove_upstream() {
        let registry = DynamicUpstreamRegistry::new(None);
        let config = create_test_config("1", "test-upstream");

        registry.add(&config).unwrap();
        assert!(registry.get("1").is_some());

        let result = registry.remove("1");
        assert!(result.is_ok());
        assert!(registry.get("1").is_none());
    }

    #[test]
    fn test_list_all() {
        let registry = DynamicUpstreamRegistry::new(None);

        let config1 = create_test_config("1", "upstream-1");
        let config2 = create_test_config("2", "upstream-2");

        registry.add(&config1).unwrap();
        registry.add(&config2).unwrap();

        let all = registry.list_all();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_persistence() {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("dynamic_upstreams.json");

        // Create registry and add upstreams
        {
            let registry = DynamicUpstreamRegistry::new(Some(storage_path.clone()));
            let config = create_test_config("1", "test-upstream");
            registry.add(&config).unwrap();
        }

        // Load from disk in new registry
        {
            let registry = DynamicUpstreamRegistry::new(Some(storage_path));
            registry.load_from_disk().unwrap();

            let upstreams = registry.list_all();
            assert_eq!(upstreams.len(), 1);
            assert_eq!(upstreams[0].name, "test-upstream");
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("new/upstreams.json");
        let registry = DynamicUpstreamRegistry::new(Some(path.clone()));
        registry.add(&create_test_config("1", "test-upstream")).unwrap();

        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
