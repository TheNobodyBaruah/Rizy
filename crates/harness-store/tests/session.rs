//! Append-only session files (FR-4.1).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_store::{Session, StoreError};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::PathBuf};
use tempfile::TempDir;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Note {
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<serde_json::Value>,
}

fn note(text: &str) -> Note {
    Note {
        text: text.into(),
        value: None,
    }
}

fn scratch() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deep/session.jsonl");
    (dir, path)
}

fn texts(session: &Session<Note>, to: harness_types::Id) -> Vec<String> {
    session
        .path_to(to)
        .unwrap()
        .iter()
        .map(|entry| entry.data.text.clone())
        .collect()
}

#[test]
fn what_goes_in_comes_out() {
    let (_dir, path) = scratch();
    let awkward = Note {
        text: "line\nbreak \u{2028} \"quoted\" \u{1F600} \0".into(),
        value: Some(serde_json::json!({"x": 0.1 + 0.2, "big": u64::MAX, "tiny": 5e-324})),
    };
    let mut session = Session::create(&path).unwrap();
    let first = session.append(None, note("one")).unwrap();
    let second = session.append(Some(first), awkward.clone()).unwrap();
    let written = session.entries().to_vec();
    let id = session.id();
    drop(session);
    let session = Session::<Note>::open(&path).unwrap();
    assert_eq!((session.id(), session.entries()), (id, &written[..]));
    assert_eq!(session.path_to(second).unwrap()[1].data, awkward);
    assert!(session.damaged_lines().is_empty());
}

#[test]
fn branches_stay_independent() {
    let (_dir, path) = scratch();
    let mut session = Session::create(&path).unwrap();
    let root = session.append(None, note("root")).unwrap();
    let left = session.append(Some(root), note("left")).unwrap();
    let right = session.append(Some(root), note("right")).unwrap();
    let left_2 = session.append(Some(left), note("left 2")).unwrap();
    assert_eq!(texts(&session, left_2), ["root", "left", "left 2"]);
    assert_eq!(texts(&session, right), ["root", "right"]);
    let nowhere = session.append(Some(harness_types::Id::generate()), note("lost"));
    assert!(matches!(nowhere, Err(StoreError::UnknownEntry(_))));
}

#[test]
fn a_file_cut_anywhere_keeps_every_whole_line_and_is_never_rewritten() {
    let (_dir, path) = scratch();
    let mut session = Session::create(&path).unwrap();
    let header = fs::metadata(&path).unwrap().len() as usize;
    let mut last = None;
    for text in ["one", "two", "thr\u{e9}e"] {
        last = Some(session.append(last, note(text)).unwrap());
    }
    drop(session);
    let whole = fs::read(&path).unwrap();
    for length in header..=whole.len() {
        let cut = &whole[..length];
        fs::write(&path, cut).unwrap();
        // An entry that lacks only its line break is complete.
        let complete = cut[header..].iter().filter(|b| **b == b'\n').count();
        let mut session = Session::<Note>::open(&path).unwrap();
        let loaded = session.entries().len();
        assert!(
            loaded == complete || loaded == complete + 1,
            "cut at {length}"
        );
        assert!(session.damaged_lines().len() <= 1);
        assert_eq!(fs::read(&path).unwrap(), cut, "opening must not write");

        let parent = session.entries().last().map(|entry| entry.id);
        let added = session.append(parent, note("after")).unwrap();
        drop(session);
        assert!(fs::read(&path).unwrap().starts_with(cut), "cut at {length}");
        let session = Session::<Note>::open(&path).unwrap();
        assert_eq!(session.entries().len(), loaded + 1);
        assert_eq!(texts(&session, added).last().unwrap(), "after");
    }
}

#[test]
fn files_from_every_released_version_still_read() {
    let (_dir, path) = scratch();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, include_str!("fixtures/session-v1.jsonl")).unwrap();
    let session = Session::<Note>::open(&path).unwrap();
    let last = session.entries().last().unwrap().id;
    assert_eq!(texts(&session, last), ["first", "second"]);
}

#[test]
fn other_files_and_newer_versions_are_refused() {
    let (_dir, path) = scratch();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for text in [
        "",
        "{\"schema\":",
        "hello\n",
        "{\"schema\":\"rizy.trace/1\"}\n",
    ] {
        fs::write(&path, text).unwrap();
        let error = Session::<Note>::open(&path).unwrap_err();
        assert!(
            matches!(error, StoreError::NotASession { .. }),
            "{text:?}: {error}"
        );
    }
    let newer = include_str!("fixtures/session-v1.jsonl").replace("session/1", "session/2");
    fs::write(&path, newer).unwrap();
    let error = Session::<Note>::open(&path).unwrap_err();
    assert!(matches!(error, StoreError::NewerVersion { .. }), "{error}");
}

#[test]
fn a_session_has_one_writer_and_is_not_overwritten() {
    let (_dir, path) = scratch();
    let session = Session::<Note>::create(&path).unwrap();
    assert!(matches!(
        Session::<Note>::open(&path),
        Err(StoreError::InUse { .. })
    ));
    drop(session);
    assert!(matches!(
        Session::<Note>::create(&path),
        Err(StoreError::Io { .. })
    ));
    Session::<Note>::open(&path).unwrap();
}

#[cfg(unix)]
#[test]
fn only_the_owner_can_read_a_session() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, path) = scratch();
    Session::<Note>::create(&path).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
}

#[test]
fn a_damaged_line_in_the_middle_is_reported() {
    let (_dir, path) = scratch();
    let mut session = Session::create(&path).unwrap();
    let first = session.append(None, note("one")).unwrap();
    drop(session);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"garbage\n")
        .unwrap();
    let mut session = Session::<Note>::open(&path).unwrap();
    let second = session.append(Some(first), note("two")).unwrap();
    drop(session);
    let session = Session::<Note>::open(&path).unwrap();
    assert_eq!(session.damaged_lines(), [3]);
    assert_eq!(texts(&session, second), ["one", "two"]);
}

#[cfg(unix)]
#[test]
fn a_lock_that_is_about_to_go_is_waited_for() {
    let (_dir, path) = scratch();
    let session = Session::<Note>::create(&path).unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(30));
        drop(session);
    });
    Session::<Note>::open(&path).unwrap();
    release.join().unwrap();
}
