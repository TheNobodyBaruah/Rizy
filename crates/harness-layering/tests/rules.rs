//! What the layering rules accept and reject.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_layering::{lines_containing, violations};
use std::{fs, path::Path, process::Command};

fn source(text: &str) -> Vec<(String, String)> {
    vec![("src/lib.rs".into(), text.into())]
}

#[test]
fn allowed_dependencies_pass() {
    let manifest = "[package]\nname = \"harness-route\"\n[dependencies]\nharness-ai = { path = \"../harness-ai\" }\n[build-dependencies]\nharness-layering = { path = \"../harness-layering\" }\n";
    let found = violations(
        "harness-route",
        manifest,
        &source("use harness_ai::Provider;"),
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn an_upward_import_names_the_place_and_the_reason() {
    let found = violations("harness-core", "", &source("\nuse harness_tui::Screen;\n"));
    assert_eq!(found.len(), 1, "{found:?}");
    for part in [
        "harness-core",
        "harness-tui",
        "src/lib.rs:2",
        "downward",
        "docs/adr/0001",
    ] {
        assert!(found[0].contains(part), "missing {part:?} in {}", found[0]);
    }
}

#[test]
fn a_sideways_dependency_is_rejected_even_without_a_cycle() {
    let direct = "[dependencies]\nharness-sandbox = { path = \"../harness-sandbox\" }\n";
    let renamed = "[dependencies]\nsafe = { package = \"harness-sandbox\", path = \"x\" }\n";
    let table = "[target.'cfg(unix)'.dependencies.harness-sandbox]\npath = \"x\"\n";
    for manifest in [direct, renamed, table] {
        assert!(
            !violations("harness-ext", manifest, &[]).is_empty(),
            "{manifest}"
        );
    }
}

#[test]
fn an_unlisted_crate_is_rejected() {
    assert!(!violations("harness-new", "", &[]).is_empty());
    let manifest = "[dependencies]\nharness-new = \"1\"\n";
    assert!(!violations("harness-core", manifest, &[]).is_empty());
}

#[test]
fn comments_are_not_imports() {
    let found = violations(
        "harness-core",
        "# harness-tui\n",
        &source("//! See harness_tui.\n"),
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn word_scan_ignores_case_and_reports_lines() {
    assert_eq!(lines_containing("a\nMolecules\nb", &["molecule"]), [2]);
    assert!(lines_containing("atom", &["molecule"]).is_empty());
}

/// The phase 0 exit criterion, run through the real compiler.
#[test]
fn importing_the_screen_from_the_core_fails_the_build_with_the_reason() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("bad-core");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src")).unwrap();
    let here = env!("CARGO_MANIFEST_DIR");
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname = \"harness-core\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n[build-dependencies]\nharness-layering = {{ path = {here:?} }}\n"),
    )
    .unwrap();
    fs::write(
        root.join("build.rs"),
        "fn main() { harness_layering::enforce(); }",
    )
    .unwrap();
    let build = |source: &str| {
        fs::write(root.join("src/lib.rs"), source).unwrap();
        let out = Command::new(env!("CARGO"))
            .args(["build", "--offline"])
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (ok, stderr) = build("//! Fine.\n");
    assert!(ok, "a clean core must build: {stderr}");
    let (ok, stderr) = build("use harness_tui::Screen;\n");
    assert!(!ok, "the bad import compiled");
    assert!(
        stderr.contains("harness-core must not use harness-tui"),
        "{stderr}"
    );
}
