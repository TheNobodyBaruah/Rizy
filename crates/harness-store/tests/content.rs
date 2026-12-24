//! The content store (FR-4.5).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_store::{ContentHash, ContentStore, StoreError};
use std::fs;

#[test]
fn the_same_input_has_the_same_address() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let hash = store.put(b"pose 1").unwrap();
    assert_eq!(hash, ContentHash::of(b"pose 1"));
    assert_eq!(store.put(b"pose 1").unwrap(), hash);
    assert_ne!(store.put(b"pose 2").unwrap(), hash);
    let file = dir.path().join("big.sdf");
    fs::write(&file, b"pose 1").unwrap();
    assert_eq!(store.put_file(&file).unwrap(), hash);
    assert_eq!(store.get(hash).unwrap(), b"pose 1");
    assert_eq!(fs::read(store.file(hash).unwrap()).unwrap(), b"pose 1");
}

#[test]
fn a_corrupted_file_fails_on_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let hash = store.put(b"IC50 = 12 nM").unwrap();
    let path = store.file(hash).unwrap();
    make_writable(&path);
    fs::write(&path, b"IC50 = 13 nM").unwrap();
    assert!(matches!(store.get(hash), Err(StoreError::Corrupt { .. })));
    assert!(matches!(store.file(hash), Err(StoreError::Corrupt { .. })));
    // Storing the content again mends it.
    assert_eq!(store.put(b"IC50 = 12 nM").unwrap(), hash);
    assert_eq!(store.get(hash).unwrap(), b"IC50 = 12 nM");
}

#[test]
fn what_was_never_stored_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let hash = ContentHash::of(b"nothing");
    assert!(!store.contains(hash));
    assert!(matches!(store.get(hash), Err(StoreError::Missing(missing)) if missing == hash));
}

#[test]
fn many_writers_of_one_content_agree_and_leave_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let content = vec![7; 100_000];
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| store.put(&content).unwrap());
        }
    });
    assert_eq!(store.get(ContentHash::of(&content)).unwrap(), content);
    assert_eq!(files(dir.path()), 1, "temporary files are left");
}

fn files(dir: &std::path::Path) -> usize {
    let entries = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    entries
        .map(|path| if path.is_dir() { files(&path) } else { 1 })
        .sum()
}

#[allow(
    clippy::permissions_set_readonly_false,
    reason = "a test file about to be deleted"
)]
fn make_writable(path: &std::path::Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn a_copy_is_checked_after_it_was_made() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(&dir.path().join("store")).unwrap();
    let hash = store.put(b"content").unwrap();
    let copy = dir.path().join("copy");
    store.copy_to(hash, &copy).unwrap();
    assert_eq!(std::fs::read(&copy).unwrap(), b"content");
    // It is the caller's own, so changing it must not be a surprise for others.
    std::fs::write(&copy, "changed").unwrap();
    assert_eq!(store.get(hash).unwrap(), b"content");

    let path = store.file(hash).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "damaged").unwrap();
    let again = dir.path().join("again");
    let error = store.copy_to(hash, &again).unwrap_err();
    assert!(matches!(error, StoreError::Corrupt { .. }), "{error}");
    assert!(!again.exists(), "nobody must use a damaged copy");
}

#[test]
fn what_is_too_large_is_not_kept() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let hash = store.put_from(&b"12345"[..], 5).unwrap();
    assert_eq!(store.get(hash).unwrap(), b"12345");
    let error = store.put_from(&b"123456"[..], 5).unwrap_err();
    assert!(matches!(error, StoreError::TooLarge { most: 5 }), "{error}");
    assert_eq!(store.list().unwrap().len(), 1);
}
