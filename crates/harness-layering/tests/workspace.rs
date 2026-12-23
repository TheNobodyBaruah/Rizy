//! Rules that hold across the real workspace.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_layering::lines_containing;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Crates that must stay free of any scientific domain, so other fields can reuse them.
const DOMAIN_NEUTRAL: &[&str] = &["core", "ai", "route", "trace", "sandbox", "compute"];

/// The core asks for capabilities, never for a vendor or product (FR-3.1).
const MODEL_NAMES: &[&str] = &[
    "anthropic",
    "claude",
    "openai",
    "gpt",
    "gemini",
    "google",
    "deepseek",
    "kimi",
    "moonshot",
    "nvidia",
    "openrouter",
    "llama",
    "mistral",
    "qwen",
    "grok",
];

fn crates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn assert_absent(name: &str, words: &[&str]) {
    let mut files = Vec::new();
    rust_files(&crates().join(format!("harness-{name}")), &mut files);
    assert!(!files.is_empty(), "no sources found for {name}");
    for file in files {
        let lines = lines_containing(&fs::read_to_string(&file).unwrap(), words);
        assert!(
            lines.is_empty(),
            "{}: forbidden word on lines {lines:?}",
            file.display()
        );
    }
}

#[test]
fn neutral_crates_never_mention_molecules() {
    for name in DOMAIN_NEUTRAL {
        assert_absent(name, &["molecule"]);
    }
}

#[test]
fn the_core_never_names_a_model() {
    assert_absent("core", MODEL_NAMES);
}

#[test]
fn every_crate_opts_in_to_the_rules_and_lints() {
    for entry in fs::read_dir(crates()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue; // left by an editor or another tool; no crate is named like this
        }
        let dir = entry.path();
        let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
        assert!(
            manifest.contains("[lints]\nworkspace = true"),
            "{}",
            dir.display()
        );
        if !dir.ends_with("harness-layering") {
            let build = fs::read_to_string(dir.join("build.rs")).unwrap_or_default();
            assert!(
                build.contains("harness_layering::enforce()"),
                "{}",
                dir.display()
            );
        }
    }
}
