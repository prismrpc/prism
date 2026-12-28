//! Checks which API key database `auth` commands use.

#![allow(clippy::unwrap_used)]

use std::{path::Path, process::Command};

/// Runs the CLI in `dir` and returns whether it succeeded, and what it printed.
fn run(dir: &Path, variables: &[(&str, &str)], arguments: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_cli"))
        .current_dir(dir)
        .env_remove("DATABASE_URL")
        .env_remove("PRISM_CONFIG")
        .env_remove("PRISM__AUTH__DATABASE_URL")
        .env_remove("PRISM_AUTH__DATABASE_URL")
        .envs(variables.iter().copied())
        .args(arguments)
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (output.status.success(), String::from_utf8(text).unwrap())
}

const CREATE: [&str; 4] = ["auth", "create", "--name", "app"];

#[test]
fn test_database_of_the_configuration_is_used() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("config")).unwrap();
    std::fs::write(
        dir.path().join("config/config.toml"),
        "[auth]\ndatabase_url = \"sqlite://from_file.db\"\n",
    )
    .unwrap();

    let argument = ["--database", "sqlite://from_argument.db"];
    let with_argument = [&argument[..], &CREATE[..]].concat();
    let from_config = ("PRISM__AUTH__DATABASE_URL", "sqlite://from_setting.db");
    let from_variable = ("DATABASE_URL", "sqlite://from_variable.db");
    for (variables, arguments, file) in [
        (&[][..], &CREATE[..], "from_file.db"),
        (&[from_config], &CREATE, "from_setting.db"),
        (&[from_config, from_variable], &CREATE, "from_variable.db"),
        (&[from_config, from_variable], &with_argument, "from_argument.db"),
    ] {
        let path = dir.path().join(file);
        assert!(!path.exists());
        let (is_ok, text) = run(dir.path(), variables, arguments);
        assert!(is_ok && path.exists(), "{text}");
        assert!(text.contains("Created a new API key database"), "{text}");
        assert!(text.contains(file), "{text}");
    }
    assert!(!dir.path().join("db").exists());

    let (is_ok, text) = run(dir.path(), &[], &["auth", "list"]);
    assert!(is_ok && text.contains("app") && text.contains("from_file.db"), "{text}");
    assert!(!text.contains("Created"), "{text}");
}

#[test]
fn test_only_create_creates_a_database() {
    let dir = tempfile::tempdir().unwrap();
    for arguments in
        [&["auth", "list"][..], &["auth", "revoke", "--name", "app"], &["auth", "stats"]]
    {
        let (is_ok, text) = run(dir.path(), &[], arguments);
        assert!(!is_ok, "{text}");
        assert!(text.contains("There is no API key database at /"), "{text}");
        assert!(text.contains("db/auth.db"), "{text}");
    }
    assert!(!dir.path().join("db").exists());
}

#[test]
fn test_broken_configuration_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (is_ok, text) = run(dir.path(), &[("PRISM_CONFIG", "missing.toml")], &CREATE);
    assert!(!is_ok, "{text}");
    assert!(text.contains("missing.toml") && text.contains("--database"), "{text}");
}
