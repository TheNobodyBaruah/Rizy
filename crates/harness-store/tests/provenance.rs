//! The provenance manifest (FR-4.6).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_store::{ContentHash, ContentStore, DataClass, Manifest, Origin, Record, StoreError};
use serde_json::json;
use std::{fs, path::Path, process::Command};

fn source(content: ContentHash) -> Record {
    let origin = Origin::Source {
        from: "assay.csv, supplied by the user".into(),
    };
    Record {
        content,
        parents: vec![],
        data_class: None,
        origin,
    }
}

fn made(content: ContentHash, parents: Vec<ContentHash>, tool: &str) -> Record {
    let origin = Origin::Tool {
        tool: tool.into(),
        version: "1.2.0".into(),
        settings: json!({ "exhaustiveness": 8, "seed": 0.1 }),
        model: "acme/large".into(),
        step: harness_types::Id::generate(),
        why: "to rank the poses".into(),
    };
    Record {
        content,
        parents,
        data_class: None,
        origin,
    }
}

fn open(dir: &Path) -> (ContentStore, Manifest) {
    let store = ContentStore::open(&dir.join("content")).unwrap();
    (store, Manifest::open(&dir.join("manifest")).unwrap())
}

#[test]
fn a_result_walks_back_to_its_raw_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let (store, manifest) = open(dir.path());
    let add = |content: &[u8], make: &dyn Fn(ContentHash) -> Record| {
        manifest
            .add(&make(store.put(content).unwrap()), &store)
            .unwrap()
    };
    let assay = add(b"assay", &source);
    let protein = add(b"protein", &source);
    let cleaned = add(b"cleaned", &|c| made(c, vec![assay], "clean"));
    let result = add(b"ranking", &|c| made(c, vec![cleaned, protein], "dock"));
    add(b"unrelated", &source);

    let lineage = manifest.lineage(result).unwrap();
    let ids: Vec<_> = lineage.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids[0], result);
    assert_eq!(ids.len(), 4);
    let raw: Vec<_> = lineage
        .iter()
        .filter(|(_, r)| matches!(r.origin, Origin::Source { .. }))
        .collect();
    assert_eq!(raw.len(), 2);
    assert!(raw.iter().all(|(id, _)| [assay, protein].contains(id)));
}

#[test]
fn a_missing_parent_or_content_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (store, manifest) = open(dir.path());
    let content = store.put(b"result").unwrap();
    let nowhere = ContentHash::of(b"never recorded");
    let error = manifest
        .add(&made(content, vec![nowhere], "dock"), &store)
        .unwrap_err();
    assert!(matches!(error, StoreError::UnknownParent(parent) if parent == nowhere));
    let error = manifest.add(&source(nowhere), &store).unwrap_err();
    assert!(matches!(error, StoreError::Missing(_)));
    let orphan = made(content, vec![], "dock");
    assert!(
        manifest.add(&orphan, &store).is_ok(),
        "a tool can need no input"
    );
    // Content is not enough: the parent must say where it came from.
    let unrecorded = store.put(b"stored only").unwrap();
    assert!(
        manifest
            .add(&made(content, vec![unrecorded], "dock"), &store)
            .is_err()
    );
}

#[test]
fn a_changed_record_is_noticed() {
    let dir = tempfile::tempdir().unwrap();
    let (store, manifest) = open(dir.path());
    let id = manifest
        .add(&source(store.put(b"x").unwrap()), &store)
        .unwrap();
    let file = fs::read_dir(dir.path().join("manifest"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = fs::read_to_string(&file)
        .unwrap()
        .replace("user", "journal");
    let mut permissions = fs::metadata(&file).unwrap().permissions();
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "a test file, soon deleted"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(&file, permissions).unwrap();
    fs::write(&file, text).unwrap();
    assert!(matches!(manifest.get(id), Err(StoreError::Corrupt { .. })));
}

#[test]
fn the_manifest_survives_a_branch_and_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let (store, manifest) = open(dir.path());
    let git = |arguments: &[&str]| {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "core.autocrlf=true", "-c", "commit.gpgsign=false"])
            .args(arguments)
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let add = |content: &[u8], parents: Vec<ContentHash>| {
        let record = made(store.put(content).unwrap(), parents, "dock");
        let id = manifest.add(&record, &store).unwrap();
        git(&["add", "manifest"]);
        git(&["commit", "-qm", "work"]);
        id
    };
    git(&["init", "-q", "-b", "main"]);
    let base = add(b"base", vec![]);
    git(&["switch", "-qc", "other"]);
    let theirs = add(b"theirs", vec![base]);
    git(&["switch", "-q", "main"]);
    assert!(manifest.get(theirs).is_err(), "it is on the other branch");
    let ours = add(b"ours", vec![base]);
    git(&["merge", "-q", "--no-edit", "other"]);
    let both = add(b"both", vec![ours, theirs]);
    assert_eq!(manifest.lineage(both).unwrap().len(), 4);
}

/// Files of earlier versions say nothing about it, and stay valid.
#[test]
fn the_data_class_is_kept_and_old_records_have_none() {
    let dir = tempfile::tempdir().unwrap();
    let (store, manifest) = open(dir.path());
    let content = store.put(b"assay").unwrap();
    let old = source(content);
    let text = serde_json::to_string(&old).unwrap();
    assert!(!text.contains("data_class"), "{text}");
    let id = manifest.add(&old, &store).unwrap();
    assert_eq!(manifest.get(id).unwrap().data_class, None);
    let new = Record {
        data_class: Some(DataClass::Internal),
        ..old
    };
    let id = manifest.add(&new, &store).unwrap();
    assert_eq!(manifest.get(id).unwrap(), new);
}
