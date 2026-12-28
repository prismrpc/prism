//! Storage for state that has to survive a restart.

use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs,
    io::{Error, ErrorKind, Result, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

/// A JSON file that is always replaced as a whole.
///
/// The content can be secret, for example URLs with API keys, so only the owner of the file can
/// read it.
#[derive(Debug)]
pub struct JsonFile {
    path: PathBuf,
    /// Two writers would write to the same temporary file.
    write_lock: Mutex<()>,
    /// Whether the last attempt to write the file failed.
    is_outdated: AtomicBool,
}

impl JsonFile {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path, write_lock: Mutex::new(()), is_outdated: AtomicBool::new(false) }
    }

    /// Returns `true` if the last changes could not be written, so they are lost after a restart.
    #[must_use]
    pub fn is_outdated(&self) -> bool {
        self.is_outdated.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the file. Returns `None` if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or has another content.
    pub fn load<T: DeserializeOwned>(&self) -> Result<Option<T>> {
        let content = match fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| Error::new(ErrorKind::InvalidData, e))
    }

    /// Replaces the file.
    ///
    /// `value` is called when no other writer is active, so the last writer stores the latest
    /// state.
    ///
    /// # Errors
    ///
    /// Returns an error if the file or its directory cannot be written.
    pub fn save<T: Serialize>(&self, value: impl FnOnce() -> T) -> Result<()> {
        let _guard = self.write_lock.lock();
        let result = self.replace(&value());
        self.is_outdated.store(result.is_err(), Ordering::Release);
        result
    }

    fn replace(&self, value: &impl Serialize) -> Result<()> {
        let content = serde_json::to_string_pretty(value)
            .map_err(|e| Error::new(ErrorKind::InvalidData, e))?;

        if let Some(directory) = self.path.parent() {
            fs::create_dir_all(directory)?;
        }

        // A crash must not leave half a file
        let temp_path = self.path.with_extension("tmp");
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp_path, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_missing_file_is_empty_and_invalid_file_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let file = JsonFile::new(directory.path().join("state.json"));
        assert_eq!(file.load::<Vec<u32>>().unwrap(), None);

        fs::write(file.path(), "[1, ").unwrap();
        assert_eq!(file.load::<Vec<u32>>().unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn test_file_is_outdated_until_it_can_be_written() {
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("blocked");
        fs::write(&blocked, "").unwrap();
        let file = JsonFile::new(blocked.join("state.json"));
        assert!(!file.is_outdated());
        assert!(file.save(|| 1).is_err());
        assert!(file.is_outdated());

        fs::remove_file(&blocked).unwrap();
        file.save(|| 1).unwrap();
        assert!(!file.is_outdated());
    }

    #[test]
    fn test_concurrent_writers_leave_the_latest_state() {
        let directory = tempfile::tempdir().unwrap();
        let file = JsonFile::new(directory.path().join("new/state.json"));
        let state = AtomicUsize::new(0);

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        state.fetch_add(1, Ordering::SeqCst);
                        file.save(|| vec![state.load(Ordering::SeqCst); 1000]).unwrap();
                    }
                });
            }
        });

        assert_eq!(file.load::<Vec<usize>>().unwrap(), Some(vec![160; 1000]));
    }
}
