//! Finds settings in the configuration file that Prism does not know.
//!
//! Only the file is checked. Environment variables such as `PRISM_SERVICE__HOST` can come from
//! somewhere else, for example from Kubernetes.

use super::AppConfig;
use config::{Config, ConfigError, Value, ValueKind};
use serde_ignored::Path;
use std::fmt;

/// Settings of older versions that can still be in files, and what to do about them.
const REMOVED_SETTINGS: [(&str, &str); 4] = [
    ("cache.retain_blocks", "Use cache.manager_config.retain_blocks instead"),
    ("cache.manager_config.vector_pool_max_size", "It can be removed"),
    ("cache.manager_config.reorg_manager.coalesce_window_ms", "It can be removed"),
    ("cache.manager_config.reorg_manager.reorg_detection_threshold", "It can be removed"),
];

/// Explains why a setting from [`AppConfig::unknown_settings`] has no effect.
pub(super) fn describe(path: &str) -> String {
    match REMOVED_SETTINGS.iter().find(|(removed, _)| *removed == path) {
        Some((_, advice)) => format!("{path} has no effect. {advice}"),
        None => format!("{path} has no effect, because Prism does not know this setting"),
    }
}

/// Creates the configuration, and records which settings of the file it does not contain.
///
/// # Errors
///
/// Returns an error if a setting is missing or has the wrong type. It also names the unknown
/// settings, because one of them may be the missing one with a typing error.
pub(super) fn deserialize(settings: Config, file: &Value) -> Result<AppConfig, ConfigError> {
    let mut unknown_settings = Vec::new();
    let config = serde_ignored::deserialize(settings, |path| {
        let path = SettingPath::from(&path);
        if path.is_in(file) {
            unknown_settings.push(path.to_string());
        }
    });
    unknown_settings.sort();

    match config {
        Ok(config) => Ok(AppConfig { unknown_settings, ..config }),
        Err(error) if unknown_settings.is_empty() => Err(error),
        Err(error) => Err(ConfigError::Message(format!(
            "{error}. The file also has settings that Prism does not know: {}",
            unknown_settings.join(", ")
        ))),
    }
}

/// Position of a setting, shown as `upstreams.providers[0].name`.
#[derive(Default)]
pub(super) struct SettingPath(pub(super) Vec<Segment>);

pub(super) enum Segment {
    Key(String),
    Index(usize),
}

impl SettingPath {
    fn is_in(&self, settings: &Value) -> bool {
        let mut value = Some(settings);
        for segment in &self.0 {
            value = match (segment, value.map(|value| &value.kind)) {
                (Segment::Key(key), Some(ValueKind::Table(table))) => table.get(key),
                (Segment::Index(index), Some(ValueKind::Array(list))) => list.get(*index),
                _ => None,
            };
        }
        value.is_some()
    }
}

impl From<&Path<'_>> for SettingPath {
    fn from(path: &Path) -> Self {
        let (parent, segment) = match path {
            Path::Root => return Self(Vec::new()),
            Path::Seq { parent, index } => (parent, Some(Segment::Index(*index))),
            Path::Map { parent, key } => (parent, Some(Segment::Key(key.clone()))),
            Path::Some { parent } |
            Path::NewtypeStruct { parent } |
            Path::NewtypeVariant { parent } => (parent, None),
        };
        let mut path = Self::from(*parent);
        path.0.extend(segment);
        path
    }
}

impl fmt::Display for SettingPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, segment) in self.0.iter().enumerate() {
            match segment {
                Segment::Index(index) => write!(f, "[{index}]")?,
                Segment::Key(key) => {
                    if position > 0 {
                        write!(f, ".")?;
                    }
                    let is_simple =
                        key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
                    if is_simple && !key.is_empty() {
                        write!(f, "{key}")?;
                    } else {
                        write!(f, "{key:?}")?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::{File, FileFormat};
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    const PROVIDER: &str =
        "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\nhttps_url = \"https://a.io\"\n";

    fn load(toml: &str) -> Result<AppConfig, ConfigError> {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        std::io::Write::write_all(&mut file, toml.as_bytes()).unwrap();
        AppConfig::from_file(file.path())
    }

    fn unknown(toml: &str) -> Vec<String> {
        load(toml).unwrap().unknown_settings
    }

    /// Every configuration file in the repository.
    fn config_files() -> Vec<PathBuf> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files: Vec<_> = std::fs::read_dir(root.join("config"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "toml"))
            .collect();
        files.push(root.join("docker/devnet/config.test.toml"));
        files
    }

    #[test]
    fn test_unknown_settings_are_found_with_their_path() {
        let toml = format!(
            "enviroment = \"production\"\n[Server]\nbind_port = 1\n[server]\nport = 1\n\
             {PROVIDER}wieght = 2\n[cache.manager_config]\nretain_block = 5\n\
             [scoring.weights]\nlatenzy = 1.0\n[consensu]\nenabled = true\nmax_count = 3\n\
             [admin]\n\"a b.c\" = 1\n"
        );
        assert_eq!(
            unknown(&toml),
            [
                "Server",
                "admin.\"a b.c\"",
                "cache.manager_config.retain_block",
                "consensu",
                "enviroment",
                "scoring.weights.latenzy",
                "server.port",
                "upstreams.providers[0].wieght",
            ]
        );
    }

    #[test]
    fn test_known_settings_and_free_names_are_not_reported() {
        let toml = format!(
            "{PROVIDER}wss_url = \"wss://a.io\"\n[cache]\ncache_ttl_seconds = 1\n\
             [metrics]\nprometheus_port = 9090\n\
             [admin]\nadmin_token = \"0123456789abcdef\"\nprometheus_labels = {{ any = \"x\" }}\n\
             [consensus]\ndispute_behavior = \"ReturnError\"\ndispute_threshold = 1\n\
             [consensus.ignore_fields]\neth_getLogs = [\"*.blockTimestamp\"]\n"
        );
        assert_eq!(unknown(&toml), [""; 0]);
        assert_eq!(AppConfig::from_file("missing.toml").unwrap().unknown_settings, [""; 0]);
    }

    #[test]
    fn test_only_the_file_is_checked() {
        let read = |toml: &str| {
            Config::builder()
                .add_source(File::from_str(toml, FileFormat::Toml))
                .build()
                .unwrap()
        };
        let file = read(&format!("[server]\nport = 1\n{PROVIDER}"));
        // Like PRISM_SERVICE__HOST and PRISM_SERVER__NAME
        let environment = read("[service]\nhost = \"10.0.0.1\"\n[server]\nname = \"a\"\nport = 2");
        let merged = Config::builder()
            .add_source(file.clone())
            .add_source(environment)
            .build()
            .unwrap();

        let config = deserialize(merged, &file.cache).unwrap();
        assert_eq!(config.unknown_settings, ["server.port"]);
    }

    #[test]
    fn test_an_error_names_the_misspelled_setting() {
        let toml = PROVIDER.replace("https_url", "htps_url");
        let error = load(&toml).unwrap_err().to_string();
        assert!(error.contains("missing field `https_url`"), "{error}");
        assert!(error.contains("upstreams.providers[0].htps_url"), "{error}");
    }

    #[test]
    fn test_unknown_settings_do_not_make_the_configuration_invalid() {
        let config = load(&format!("{PROVIDER}[cache]\nretain_blocks = 5\nother = 1")).unwrap();
        assert_eq!(config.unknown_settings, ["cache.other", "cache.retain_blocks"]);
        assert_eq!(config.validate(), Ok(()));

        assert!(describe("cache.other").contains("does not know"));
        assert!(describe("cache.retain_blocks").contains("cache.manager_config.retain_blocks"));
        for (removed, _) in REMOVED_SETTINGS {
            let (section, key) = removed.rsplit_once('.').unwrap();
            assert_eq!(unknown(&format!("{PROVIDER}[{section}]\n{key} = 1")), [removed]);
        }
    }

    #[test]
    fn test_validate_warns_about_unknown_settings() {
        #[derive(Clone, Default)]
        struct Output(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Output {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = Output::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        // With only one subscriber, `tracing` turns a message off for all threads if a test in a
        // thread without a subscriber logs it first
        let _second = tracing::Dispatch::new(tracing_subscriber::fmt().finish());
        let _guard = tracing::subscriber::set_default(subscriber);

        let toml = format!("{PROVIDER}wieght = 2\n[cache]\nretain_blocks = 5\n");
        for (toml, is_valid) in [
            (toml.clone(), true),
            (toml.replace("https://a.io", "a.io"), false),
            (format!("{toml}[server]\nbind_port = 0"), false),
        ] {
            output.0.lock().unwrap().clear();
            assert_eq!(load(&toml).unwrap().validate().is_ok(), is_valid, "{toml}");

            let logged = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
            for path in ["upstreams.providers[0].wieght", "cache.retain_blocks"] {
                let is_warning =
                    |line: &str| line.contains("WARN") && line.contains(&describe(path));
                assert_eq!(logged.lines().filter(|line| is_warning(line)).count(), 1, "{logged}");
            }
        }
    }

    #[test]
    fn test_config_files_of_the_repository_have_no_unknown_settings() {
        let files = config_files();
        assert!(files.len() >= 6, "{files:?}");
        for file in files {
            let config = AppConfig::from_existing_file(&file).unwrap();
            assert_eq!(config.unknown_settings, [""; 0], "{}", file.display());
            assert_eq!(config.validate(), Ok(()), "{}", file.display());
        }
    }
}
