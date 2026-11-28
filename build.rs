//! Stamps the mapping engine (`DXLINT_MAP_STAMP`, read by
//! `src/engine/map_keys.rs`): a hash of every source file a mapping can run
//! through, so kept mappings outlive builds that changed only the front ends
//! (`src/cli`, `src/lsp`, `src/main.rs`), which nothing below them reaches.

use std::hash::Hasher;
use std::path::{Path, PathBuf};

const FRONT_ENDS: [&str; 3] = ["src/cli", "src/lsp", "src/main.rs"];
const INPUTS: [&str; 4] = ["src", "crates", "Cargo.toml", "Cargo.lock"];

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo names the manifest's folder"));
    let mut files = Vec::new();
    for input in INPUTS { collect(&root, &root.join(input), &mut files) }
    files.sort();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for (rel, path) in &files {
        let bytes = std::fs::read(path).expect("a source file reads");
        hash.write(rel.as_bytes());
        hash.write_u8(0);
        // Line endings follow the checkout, not the source.
        hash.write(&bytes.into_iter().filter(|&byte| byte != b'\r').collect::<Vec<u8>>());
        hash.write_u8(0);
    }
    println!("cargo:rustc-env=DXLINT_MAP_STAMP={:016x}", hash.finish());
    for input in INPUTS { println!("cargo:rerun-if-changed={input}") }
}

/// Every file at or under `path`, by its root-relative path, front ends and
/// build output aside.
fn collect(root: &Path, path: &Path, files: &mut Vec<(String, PathBuf)>) {
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
    if FRONT_ENDS.contains(&rel.as_str()) || path.file_name().is_some_and(|name| name == "target") { return }
    if path.is_dir() {
        for entry in std::fs::read_dir(path).expect("a source folder lists").flatten() { collect(root, &entry.path(), files) }
    } else if path.is_file() {
        files.push((rel, path.to_path_buf()));
    }
}
