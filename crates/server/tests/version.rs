//! Checks the options of the server binary.

use std::process::Command;

#[test]
fn prints_its_version_without_starting() {
    for option in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_server"))
            .arg(option)
            .env("PRISM_CONFIG", "/does/not/exist.toml")
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("prism-server {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}
