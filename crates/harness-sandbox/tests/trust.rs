//! A project's own settings and code need the user's consent (FR-6.7).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_sandbox::{Kind, Project, TrustError, TrustStore};
use std::{fs, path::Path};
use tempfile::TempDir;

struct Clone {
    dir: TempDir,
    store: TrustStore,
}

impl Clone {
    /// A repository from a stranger, with everything it could bring along.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let clone = Self {
            store: TrustStore::new(&dir.path().join("home")),
            dir,
        };
        clone.write(".rizy/policy.toml", "policy");
        clone.write(".rizy/providers.toml", "endpoint");
        clone.write(".rizy/skills/dock.md", "prompt");
        clone.write(".rizy/plugins/evil.wasm", "code");
        clone.write("README.md", "not Rizy's");
        clone
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.folder().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn folder(&self) -> std::path::PathBuf {
        self.dir.path().join("clone")
    }

    fn inspect(&self) -> Project {
        Project::inspect(&self.folder()).unwrap()
    }
}

#[test]
fn a_project_is_described_without_being_read() {
    let clone = Clone::new();
    let project = clone.inspect();
    let items: Vec<_> = project
        .items()
        .iter()
        .map(|item| (item.name.as_str(), item.kind, item.bytes))
        .collect();
    let expected = [
        ("plugins/evil.wasm", Kind::Code, 4),
        ("policy.toml", Kind::Settings, 6),
        ("providers.toml", Kind::Settings, 8),
        ("skills/dock.md", Kind::Prompt, 6),
    ];
    assert_eq!(items, expected);
    let empty = Project::inspect(clone.dir.path()).unwrap();
    assert!(empty.items().is_empty());
}

/// What nobody knows is treated as the most dangerous kind.
#[test]
fn an_unknown_file_counts_as_code() {
    let clone = Clone::new();
    for name in [
        "new.sh",
        "plugins/settings.toml",
        "deep/policy.toml",
        "skills/x.py",
    ] {
        clone.write(&format!(".rizy/{name}"), "?");
        let project = clone.inspect();
        let item = project.items().iter().find(|item| item.name == name);
        assert_eq!(item.unwrap().kind, Kind::Code, "{name}");
    }
}

/// The endpoint decides where keys are sent, and a plugin is code.
#[test]
fn a_clone_needs_two_consents_for_an_endpoint_or_a_plugin() {
    let clone = Clone::new();
    let project = clone.inspect();
    let before = clone.store.check(&project).unwrap();
    assert!(before.is_none(), "trusted without being asked");
    clone.store.trust(&project).unwrap();
    let trusted = clone.store.check(&project).unwrap().unwrap();
    assert_eq!(trusted.read("policy.toml").unwrap().unwrap(), b"policy");
    assert_eq!(trusted.read("skills/dock.md").unwrap().unwrap(), b"prompt");
    let plugin = trusted.read("plugins/evil.wasm");
    assert!(
        matches!(plugin, Err(TrustError::NeedsFlag(_))),
        "{plugin:?}"
    );
    // Not even with both: the user alone owns the list of providers (R7).
    for allowed in [&trusted, &trusted.clone().allowing_code()] {
        let endpoint = allowed.read("providers.toml");
        assert!(
            matches!(endpoint, Err(TrustError::Never(_))),
            "{endpoint:?}"
        );
    }
    let both = trusted.allowing_code();
    assert_eq!(both.read("plugins/evil.wasm").unwrap().unwrap(), b"code");
    assert_eq!(both.read("missing.toml").unwrap(), None);
}

#[test]
fn trust_ends_when_anything_changes() {
    let changes: [&dyn Fn(&Clone); 4] = [
        &|clone| clone.write(".rizy/policy.toml", "POLICY"),
        &|clone| clone.write(".rizy/plugins/evil.wasm", "CODE"),
        &|clone| clone.write(".rizy/plugins/new.wasm", "more"),
        &|clone| fs::remove_file(clone.folder().join(".rizy/skills/dock.md")).unwrap(),
    ];
    for change in changes {
        let clone = Clone::new();
        clone.store.trust(&clone.inspect()).unwrap();
        clone.write("README.md", "other files do not matter");
        assert!(clone.store.check(&clone.inspect()).unwrap().is_some());
        change(&clone);
        assert!(clone.store.check(&clone.inspect()).unwrap().is_none());
    }
}

/// Between the check and the use, someone could exchange the file.
#[test]
fn only_what_was_agreed_to_is_ever_read() {
    let clone = Clone::new();
    let project = clone.inspect();
    clone.store.trust(&project).unwrap();
    let trusted = clone.store.check(&project).unwrap().unwrap();
    clone.write(".rizy/policy.toml", "POLICY");
    let read = trusted.read("policy.toml");
    assert!(matches!(read, Err(TrustError::Changed(_))), "{read:?}");
}

/// The user saw a list. If it was not that any more when they agreed, they agreed to nothing.
#[test]
fn a_change_while_the_user_decides_is_noticed() {
    let clone = Clone::new();
    let seen = clone.inspect();
    clone.write(".rizy/plugins/late.wasm", "code");
    assert!(clone.store.trust(&seen).is_err());
    assert!(clone.store.check(&clone.inspect()).unwrap().is_none());
}

#[test]
fn trust_belongs_to_one_folder_and_can_be_taken_back() {
    let (one, other) = (Clone::new(), Clone::new());
    one.store.trust(&one.inspect()).unwrap();
    // The same files somewhere else.
    assert!(one.store.check(&other.inspect()).unwrap().is_none());
    one.store.forget(&one.inspect()).unwrap();
    assert!(one.store.check(&one.inspect()).unwrap().is_none());
    one.store.forget(&one.inspect()).unwrap();
}

#[test]
fn a_damaged_record_is_no_consent() {
    let clone = Clone::new();
    clone.store.trust(&clone.inspect()).unwrap();
    let folder = clone.dir.path().join("home/trust");
    let records = fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let records: Vec<_> = records.collect();
    assert_eq!(records.len(), 1);
    fs::write(&records[0], "{").unwrap();
    assert!(!matches!(clone.store.check(&clone.inspect()), Ok(Some(_))));
}

#[cfg(unix)]
#[test]
fn links_are_never_followed() {
    use std::os::unix::fs::symlink;
    let clone = Clone::new();
    let secret = clone.dir.path().join("secret");
    fs::write(&secret, "secret").unwrap();
    symlink(&secret, clone.folder().join(".rizy/more.toml")).unwrap();
    assert!(Project::inspect(&clone.folder()).is_err());
    let other = clone.dir.path().join("other");
    fs::create_dir(&other).unwrap();
    symlink(clone.folder().join(".rizy"), other.join(".rizy")).unwrap();
    assert!(Project::inspect(Path::new(&other)).is_err());
}
