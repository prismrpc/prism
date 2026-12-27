//! Puts the admin UI into the server, if it was built with `npm run build` in `ui`.
//!
//! Writes a list of all files in `ui/dist`, which `src/admin/ui.rs` includes. The list is empty
//! without them, so Node.js is only necessary for a server with the UI.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

fn main() -> io::Result<()> {
    println!("cargo::rerun-if-changed=build.rs");

    let ui = Path::new(&variable("CARGO_MANIFEST_DIR")).join("../../ui");
    let dist = ui.join("dist");
    let mut files = Vec::new();
    if dist.is_dir() {
        println!("cargo::rerun-if-changed={}", dist.display());
        add_files(&dist, &mut files)?;
        files.sort();
        assert!(files.contains(&dist.join("index.html")), "ui/dist has no index.html");
    } else if ui.is_dir() {
        // Finds out when `dist` is created. Cargo would always build again if it watched a folder
        // that does not exist
        println!("cargo::rerun-if-changed={}", ui.display());
    }

    let mut lines = Vec::new();
    for file in files {
        let name = file.strip_prefix(&dist).expect("file is in dist");
        let name = text(name).replace('\\', "/");
        let path = file.canonicalize()?;
        lines.push(format!("    ({name:?}, include_bytes!({:?})),\n", text(&path)));
    }
    let list = format!("&[\n{}]\n", lines.concat());
    fs::write(Path::new(&variable("OUT_DIR")).join("ui_files.rs"), list)
}

fn text(path: &Path) -> &str {
    path.to_str().expect("path is UTF-8")
}

fn variable(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Cargo sets {name}"))
}

fn add_files(folder: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            add_files(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}
