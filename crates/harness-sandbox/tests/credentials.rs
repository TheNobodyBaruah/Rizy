//! Turning credentials on for sandboxed programs, which only the user can do (FR-6.6).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_sandbox::{Credentials, CredentialsError};

const ON: &str = r#"
[sandbox]
credentials = true
credential_files = ["~/.aws/credentials"]
credential_variables = ["HF_TOKEN"]
"#;

#[test]
fn credentials_are_off_by_default() {
    assert_eq!(Credentials::default().names(), Vec::<String>::new());
    let nothing = Credentials::load("", "").unwrap();
    assert_eq!(nothing, Credentials::default());
    let others = Credentials::load("[trace]\nlevel = \"full\"", "").unwrap();
    assert_eq!(others, Credentials::default());
}

#[test]
fn the_user_can_turn_them_on_and_off() {
    let on = Credentials::load(ON, "").unwrap();
    assert_eq!(on.names(), ["~/.aws/credentials", "HF_TOKEN"]);
    // The list can stay for the next time.
    for off in [
        ON.replace("true", "false"),
        ON.replace("credentials = true", ""),
    ] {
        assert_eq!(Credentials::load(&off, "").unwrap(), Credentials::default());
    }
}

/// "All of them" is never what a program needs.
#[test]
fn turning_them_on_needs_names() {
    let error = Credentials::load("[sandbox]\ncredentials = true", "").unwrap_err();
    assert!(error.to_string().contains("credential_files"), "{error}");
}

/// A cloned repository must not be able to ask for keys.
#[test]
fn a_project_cannot_turn_them_on() {
    for setting in [
        "credentials = true",
        "credentials = false",
        "credential_files = [\"~/.ssh\"]",
        "credential_variables = [\"HF_TOKEN\"]",
    ] {
        for user in ["", ON] {
            let project = format!("[sandbox]\n{setting}");
            let loaded = Credentials::load(user, &project);
            let refused = matches!(loaded, Err(CredentialsError::NotForProjects(_)));
            assert!(refused, "{setting}: {loaded:?}");
        }
    }
}

#[test]
fn mistakes_are_reported_and_not_guessed_at() {
    for (from, to) in [
        ("credentials = true", "credentials = \"yes\""),
        ("credential_files", "credential_flies"),
        ("~/.aws/credentials", "/etc/shadow"),
        ("~/.aws/credentials", "~/../other/.aws"),
        ("~/.aws/credentials", "~/"),
        ("~/.aws/credentials", "~/."),
        // Rizy's own settings decide what a sandbox shows.
        ("~/.aws/credentials", "~/.rizy"),
        ("~/.aws/credentials", "~/.rizy/policy.toml"),
        ("HF_TOKEN", "PATH"),
        ("HF_TOKEN", "LD_PRELOAD"),
        ("HF_TOKEN", "A=B"),
        ("HF_TOKEN", ""),
    ] {
        let loaded = Credentials::load(&ON.replace(from, to), "");
        assert!(loaded.is_err(), "{to}: {loaded:?}");
    }
}
