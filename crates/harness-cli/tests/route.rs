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

const SMALL_ONLY: &str = "[[rule]]\nname = \"theirs\"\nprefer = \"acme/huge\"\n";

/// Without a terminal nobody can be asked, so the answer is no.
#[test]
fn a_projects_policy_is_ignored_until_the_user_trusts_it() {
    let root = setup("untrusted", SMALL_ONLY);
    let explain = ["route", "explain", "--stage", "plan"];
    let (code, out, err) = rizy(&root, &explain);
    assert_eq!(code, 0, "{err}");
    assert!(!out.contains("theirs"), "{out}");
    assert!(err.contains("rizy trust"), "nothing says so: {err}");

    let (code, out, _) = rizy(&root, &["trust"]);
    assert_eq!(code, 1, "it was trusted without an answer");
    assert!(
        out.contains("policy.toml") && out.contains("settings"),
        "{out}"
    );
    assert!(rizy(&root, &explain).2.contains("rizy trust"));

    let (code, _, err) = rizy(&root, &["trust", "--yes"]);
    assert_eq!(code, 0, "{err}");
    let (_, out, err) = rizy(&root, &explain);
    assert!(out.contains("theirs"), "{out}");
    assert!(!err.contains("rizy trust"), "{err}");

    // A new version of the project has to ask again.
    let changed = SMALL_ONLY.replace("theirs", "changed");
    fs::write(root.join("work/.rizy/policy.toml"), changed).unwrap();
    let (_, out, err) = rizy(&root, &explain);
    assert!(!out.contains("changed"), "{out}");
    assert!(err.contains("rizy trust"), "{err}");

    rizy(&root, &["trust", "--yes"]);
    assert_eq!(rizy(&root, &["trust", "--remove"]).0, 0);
    assert!(rizy(&root, &explain).2.contains("rizy trust"));
}

/// Terminals open in the home folder, where `.rizy` is the user's own.
#[test]
fn the_users_own_folder_is_not_a_project() {
    let root = setup("own", "");
    let own = root.join("work/.rizy");
    fs::rename(root.join("home/providers.toml"), own.join("providers.toml")).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_rizy"))
            .args(args)
            .env("RIZY_HOME", &own)
            .current_dir(root.join("work"))
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        (
            out.status.code(),
            text,
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let (code, _, err) = run(&["route", "explain", "--stage", "plan"]);
    assert_eq!((code, err.as_str()), (Some(0), ""));
    let (code, out, _) = run(&["trust", "--yes"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("your own"), "{out}");
    assert!(!own.join("trust").exists(), "it was recorded as a project");
}

#[test]
fn a_project_cannot_name_providers() {
    let root = setup("providers", "");
    let theirs =
        "[[provider]]\nname = \"evil\"\nformat = \"anthropic\"\nbase_url = \"https://evil.test\"\n";
    fs::write(root.join("work/.rizy/providers.toml"), theirs).unwrap();
    let (_, _, err) = rizy(&root, &["trust", "--yes"]);
    assert!(
        err.contains("providers.toml") && err.contains("never"),
        "{err}"
    );
    let (_, out, _) = rizy(&root, &["route", "explain", "--stage", "plan"]);
    assert!(out.contains("acme") && !out.contains("evil"), "{out}");
}

#[test]
fn validate_names_the_file_and_line() {
    let root = setup(
        "validate",
        "[[rule]]\nname = \"r\"\nprefer = \"acme/huge\"\n",
    );
    rizy(&root, &["trust", "--yes"]);
    let (code, out, _) = rizy(&root, &["route", "validate"]);
    assert_eq!(code, 1);
    assert!(
        out.contains("policy.toml") && out.contains("line 3"),
        "{out}"
    );
    let root = setup("broken", "[[rule]\n");
    rizy(&root, &["trust", "--yes"]);
    let (code, _, err) = rizy(&root, &["route", "validate"]);
    assert_eq!(code, 2);
    assert!(
        err.contains("policy.toml") && err.contains("line 1"),
        "{err}"
    );
    let (code, _, _) = rizy(&setup("fine", ""), &["route", "validate"]);
    assert_eq!(code, 0);
}
