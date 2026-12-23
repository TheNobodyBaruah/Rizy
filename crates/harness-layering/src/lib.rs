//! The workspace layering rules, enforced from every crate's build script.
//!
//! Cargo already rejects a dependency cycle, but not a sideways dependency, and it explains
//! neither. These checks read the crate's own manifest and sources before it is compiled, so
//! the build fails with the reason. See `docs/adr/0001-layering.md`.

use std::{env, fs, io, path::Path};

/// Each crate and the workspace crates it may use directly.
const RULES: &[(&str, &[&str])] = &[
    ("harness-types", &[]),
    ("harness-ai", &["harness-types"]),
    ("harness-route", &["harness-ai"]),
    ("harness-store", &["harness-types"]),
    ("harness-trace", &["harness-store", "harness-ai"]),
    ("harness-ext", &["harness-types"]),
    ("harness-sandbox", &["harness-types"]),
    ("harness-compute", &["harness-sandbox", "harness-store"]),
    (
        "harness-core",
        &[
            "harness-types",
            "harness-ai",
            "harness-route",
            "harness-store",
            "harness-trace",
            "harness-ext",
            "harness-sandbox",
            "harness-compute",
        ],
    ),
    ("harness-team", &["harness-core"]),
    ("harness-tui", &["harness-team"]),
    ("harness-cli", &["harness-team"]),
    ("harness-rpc", &["harness-team"]),
    ("harness-ffi", &["harness-team"]),
    ("harness-testkit", &["harness-types"]),
];

/// Build and test tooling, which any crate may use.
const TOOLING: &[&str] = &["harness-layering", "harness-testkit"];

/// Checks one crate's manifest and sources; returns one message per broken rule.
///
/// It looks for crate names in the text, not for parsed dependencies, so renamed and
/// target-specific dependencies are caught too.
#[must_use]
pub fn violations(krate: &str, manifest: &str, sources: &[(String, String)]) -> Vec<String> {
    let Some((_, allowed)) = RULES.iter().find(|(name, _)| *name == krate) else {
        return vec![format!(
            "{krate} is not in the layering rules. Add it to RULES in crates/harness-layering/src/lib.rs."
        )];
    };
    let may_use = if allowed.is_empty() {
        "no other workspace crate".into()
    } else {
        allowed.join(", ")
    };
    let mut found = Vec::new();
    let mut scan = |file: &str, text: &str, comment: &str, prefix: &str| {
        for (index, line) in text.lines().enumerate() {
            let code = line.split(comment).next().unwrap_or_default();
            for used in crate_names(code, prefix) {
                if used != krate && !allowed.contains(&&*used) && !TOOLING.contains(&&*used) {
                    found.push(format!(
                        "{krate} must not use {used} ({file}:{}). Dependencies point downward only: \
                         {krate} may use {may_use}. If it needs something from {used}, define a trait \
                         in the lower crate and implement it above. See docs/adr/0001-layering.md.",
                        index + 1
                    ));
                }
            }
        }
    };
    scan("Cargo.toml", manifest, "#", "harness-");
    for (file, text) in sources {
        scan(file, text, "//", "harness_");
    }
    found
}

/// Names in `code` that start with `prefix`, in their hyphenated form, without repeats.
fn crate_names(code: &str, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = code
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|word| word.starts_with(prefix))
        .map(|word| word.replace('_', "-"))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Build-script entry point: fails the build if the crate breaks the layering rules.
pub fn enforce() {
    println!("cargo::rerun-if-changed=Cargo.toml");
    println!("cargo::rerun-if-changed=src");
    let check = || -> io::Result<Vec<String>> {
        let krate = env::var("CARGO_PKG_NAME").map_err(io::Error::other)?;
        let mut sources = Vec::new();
        read_sources(Path::new("src"), &mut sources)?;
        Ok(violations(
            &krate,
            &fs::read_to_string("Cargo.toml")?,
            &sources,
        ))
    };
    match check() {
        Ok(found) => found
            .iter()
            .for_each(|message| println!("cargo::error={message}")),
        Err(error) => println!("cargo::error=the layering check could not run: {error}"),
    }
}

fn read_sources(dir: &Path, out: &mut Vec<(String, String)>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            read_sources(&path, out)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push((path.display().to_string(), fs::read_to_string(&path)?));
        }
    }
    Ok(())
}

/// Lines (1-based) of `text` that contain any of `words`, ignoring case.
#[must_use]
pub fn lines_containing(text: &str, words: &[&str]) -> Vec<usize> {
    let hit = |line: &str| {
        let line = line.to_lowercase();
        words.iter().any(|word| line.contains(word))
    };
    text.lines()
        .zip(1..)
        .filter(|(line, _)| hit(line))
        .map(|(_, number)| number)
        .collect()
}
