//! `rizy route` from the outside.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn setup(name: &str, policy: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("home")).unwrap();
    fs::create_dir_all(root.join("work/.rizy")).unwrap();
    let providers = "[[provider]]\nname = \"acme\"\nformat = \"anthropic\"\nbase_url = \"https://acme.test/v1\"\n[[model]]\nid = \"acme/large\"\ncapabilities = [\"tools\"]\ncontext_window = 1000\nusd_per_mtok_in = 1\nusd_per_mtok_out = 5\n";
    fs::write(root.join("home/providers.toml"), providers).unwrap();
    fs::write(root.join("work/.rizy/policy.toml"), policy).unwrap();
    root
}

fn rizy(root: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rizy"))
        .args(args)
        .env("RIZY_HOME", root.join("home"))
        .current_dir(root.join("work"))
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        out.status.code().unwrap(),
        text(out.stdout),
        text(out.stderr),
    )
}

#[test]
fn explain_prints_the_decision_and_json_on_request() {
    let root = setup("explain", "");
    let (code, out, _) = rizy(
        &root,
        &[
            "route",
            "explain",
            "--stage",
            "plan",
            "--data-class",
            "internal",
        ],
    );
    assert_eq!(code, 0);
    assert!(
        out.contains("acme/large") && out.contains("auto-route"),
        "{out}"
    );
    let (_, out, _) = rizy(
        &root,
        &["route", "explain", "--json", "--model", "acme/large"],
    );
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["outcome"]["Ok"]["scope"], "per_call");
}

#[test]
fn a_refusal_has_its_own_exit_code() {
    let root = setup("refusal", "");
    let (code, out, _) = rizy(&root, &["route", "explain", "--require", "vision"]);
    assert_eq!(code, 3);
    assert!(out.contains("vision"), "{out}");
}

#[test]
fn validate_names_the_file_and_line() {
    let root = setup(
        "validate",
        "[[rule]]\nname = \"r\"\nprefer = \"acme/huge\"\n",
    );
    let (code, out, _) = rizy(&root, &["route", "validate"]);
    assert_eq!(code, 1);
    assert!(
        out.contains("policy.toml") && out.contains("line 3"),
        "{out}"
    );
    let root = setup("broken", "[[rule]\n");
    let (code, _, err) = rizy(&root, &["route", "validate"]);
    assert_eq!(code, 2);
    assert!(
        err.contains("policy.toml") && err.contains("line 1"),
        "{err}"
    );
    let (code, _, _) = rizy(&setup("fine", ""), &["route", "validate"]);
    assert_eq!(code, 0);
}
