use harness_trace::{ConfigError, DataClass, Level, TraceConfig};
use std::path::Path;

const USER: &str = r#"
[trace]
level = "metadata"
root = "~/records"
retain_days = 30
retain_max_gb = 5
redact = ["pin"]
export_class = "public"

[trace.workspace."/work/open"]
level = "full"
"#;

fn load(user: &str, project: &str, workspace: &str) -> Result<TraceConfig, ConfigError> {
    TraceConfig::load(user, project, Path::new(workspace), Path::new("/home/me"))
}

#[test]
fn nothing_is_recorded_unless_the_user_says_so() {
    let fresh = load("", "", "/work").unwrap();
    assert_eq!(fresh, TraceConfig::off(Path::new("/home/me")));
    assert_eq!(fresh.level, Level::Off);
    assert_eq!(fresh.root, Path::new("/home/me/.rizy/traces"));
}

#[test]
fn the_user_decides_for_each_workspace() {
    let config = load(USER, "", "/work").unwrap();
    assert_eq!(
        (config.level, config.export_class),
        (Level::Metadata, DataClass::Public)
    );
    assert_eq!(
        (config.root.as_path(), config.retain_days),
        (Path::new("/home/me/records"), 30)
    );
    assert_eq!(load(USER, "", "/work/open").unwrap().level, Level::Full);
}

#[test]
fn a_project_can_only_lower_the_level() {
    let level = |level: &str| format!("[trace]\nlevel = \"{level}\"");
    assert_eq!(
        load(USER, &level("off"), "/work").unwrap().level,
        Level::Off
    );
    assert_eq!(
        load(USER, &level("full"), "/work").unwrap().level,
        Level::Metadata
    );
    assert_eq!(load("", &level("full"), "/work").unwrap().level, Level::Off);
    for setting in [
        "root = \"/tmp\"",
        "retain_days = 9999",
        "retain_max_gb = 1",
        "redact = []",
        "export_class = \"proprietary\"",
        "workspace.\"/work\".level = \"full\"",
    ] {
        let refused = load(USER, &format!("[trace]\n{setting}"), "/work");
        assert!(
            matches!(refused, Err(ConfigError::NotForWorkspaces(_))),
            "{setting}"
        );
    }
}

#[test]
fn invalid_settings_are_refused() {
    for setting in [
        "level = \"some\"",
        "levl = \"full\"",
        "retain_max_gb = -1",
        "retain_max_gb = nan",
    ] {
        assert!(
            load(&format!("[trace]\n{setting}"), "", "/work").is_err(),
            "{setting}"
        );
    }
}
