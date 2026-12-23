//! Recording, scrubbing and replaying provider traffic.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_testkit::{Error, Exchange, Recording, Request, Response};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn file(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_file(&path);
    path
}

fn key() -> String {
    format!("sk-{}", "a1B2".repeat(10))
}

fn request(key: &str) -> Request {
    Request {
        method: "POST".into(),
        url: format!("https://provider.test/v1/messages?key={key}"),
        headers: vec![
            ("X-Api-Key".into(), key.into()),
            ("accept".into(), "text/plain".into()),
        ],
        body: r#"{"stream":true}"#.into(),
    }
}

fn recording(chunks: &[&str]) -> Recording {
    let chunks = chunks.iter().map(ToString::to_string).collect();
    let response = Response {
        status: 200,
        headers: vec![],
        chunks,
    };
    Recording {
        exchanges: vec![Exchange {
            request: request(&key()),
            response,
        }],
    }
}

#[test]
fn saving_scrubs_keys_and_replay_still_matches_a_live_request() {
    let path = file("scrubbed.json");
    recording(&["data: a\n", "\ndata: b\n\n"])
        .save(&path)
        .unwrap();
    assert!(!fs::read_to_string(&path).unwrap().contains(&key()));

    let mut replay = Recording::load(&path).unwrap().replay();
    let response = replay.send(&request(&format!("{}other", key()))).unwrap();
    assert_eq!(response.chunks, ["data: a\n", "\ndata: b\n\n"]);
    replay.finish().unwrap();
}

#[test]
fn a_recording_with_an_api_key_fails_the_check() {
    let path = file("leaky.json");
    fs::write(&path, serde_json::to_string(&recording(&[])).unwrap()).unwrap();
    let error = Recording::load(&path).unwrap_err();
    assert!(
        matches!(error, Error::Secret { exchange: 0, .. }),
        "{error}"
    );
    assert!(
        !error.to_string().contains(&key()),
        "the error repeats the key"
    );
}

#[test]
fn a_sensitive_header_fails_the_check_whatever_its_value() {
    let path = file("header.json");
    let mut leaky = recording(&[]);
    leaky.exchanges[0].request.url = "https://provider.test".into();
    leaky.exchanges[0].request.headers = vec![("authorization".into(), "hunter2".into())];
    fs::write(&path, serde_json::to_string(&leaky).unwrap()).unwrap();
    assert!(matches!(Recording::load(&path), Err(Error::Secret { .. })));
}

#[test]
fn a_key_split_across_chunks_is_not_written() {
    let path = file("split.json");
    let key = key();
    let error = recording(&[&key[..10], &key[10..]])
        .save(&path)
        .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Secret {
                place: "response body",
                ..
            }
        ),
        "{error}"
    );
    assert!(!path.exists());
}

#[test]
fn unexpected_missing_and_extra_requests_are_errors() {
    let mut replay = recording(&[]).replay();
    let mut other = request(&key());
    other.body = "{}".into();
    let error = replay.send(&other).unwrap_err();
    assert!(matches!(error, Error::Mismatch { .. }), "{error}");
    assert!(
        !error.to_string().contains(&key()),
        "the error repeats the key"
    );
    assert!(matches!(replay.finish(), Err(Error::Unused(1))));

    let mut empty = Recording::default().replay();
    assert!(matches!(empty.send(&other), Err(Error::Exhausted { .. })));
}

/// Every recording committed under `crates/*/tests/recordings` must load, so none has a key.
#[test]
fn committed_recordings_are_clean() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for krate in fs::read_dir(crates).unwrap() {
        let Ok(files) = fs::read_dir(krate.unwrap().path().join("tests/recordings")) else {
            continue;
        };
        for file in files {
            let path = file.unwrap().path();
            Recording::load(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        }
    }
}
