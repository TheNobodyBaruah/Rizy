//! Behaviour of hashes, identifiers and the secret scrubber.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_types::{ContentHash, Error, Id, secrets};
use std::{collections::HashSet, thread};

const EMPTY: &str = "blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

#[test]
fn hash_matches_the_published_vector_and_round_trips() {
    let hash = ContentHash::of(b"");
    assert_eq!(hash.to_string(), EMPTY);
    assert_eq!(EMPTY.parse::<ContentHash>().unwrap(), hash);
    let json = serde_json::to_string(&hash).unwrap();
    assert_eq!(json, format!("{EMPTY:?}"));
    assert_eq!(serde_json::from_str::<ContentHash>(&json).unwrap(), hash);
}

#[test]
fn corrupted_content_fails_verification() {
    let hash = ContentHash::of(b"data");
    hash.verify(b"data").unwrap();
    assert!(matches!(
        hash.verify(b"dat4"),
        Err(Error::HashMismatch { .. })
    ));
}

#[test]
fn malformed_hashes_are_rejected() {
    let hex = &EMPTY[7..];
    let upper = format!("blake3:{}", hex.to_uppercase());
    let other = format!("sha256:{hex}");
    for bad in ["", hex, "blake3:", &EMPTY[..70], &upper, &other] {
        assert!(bad.parse::<ContentHash>().is_err(), "{bad}");
    }
}

#[test]
fn ids_increase_even_within_one_millisecond() {
    let ids: Vec<Id> = (0..10_000).map(|_| Id::generate()).collect();
    assert!(ids.is_sorted_by(|a, b| a < b));
    assert!(ids.is_sorted_by(|a, b| a.to_string() < b.to_string()));
}

#[test]
fn ids_from_many_threads_are_unique() {
    let workers: Vec<_> = (0..8)
        .map(|_| thread::spawn(|| (0..1_000).map(|_| Id::generate()).collect::<Vec<_>>()))
        .collect();
    let ids: HashSet<Id> = workers
        .into_iter()
        .flat_map(|w| w.join().unwrap())
        .collect();
    assert_eq!(ids.len(), 8_000);
}

#[test]
fn ids_round_trip_and_reject_other_spellings() {
    let id = Id::generate();
    let text = id.to_string();
    assert_eq!(text.parse::<Id>().unwrap(), id);
    assert_eq!(
        serde_json::from_str::<Id>(&serde_json::to_string(&id).unwrap()).unwrap(),
        id
    );
    for bad in ["", "short", &text.to_lowercase(), &"Z".repeat(26)] {
        assert!(bad.parse::<Id>().is_err(), "{bad}");
    }
}

/// Fake credentials, assembled at run time so no scanner mistakes this file for a leak.
fn fakes() -> Vec<String> {
    let a = |n| "a1B2".repeat(n);
    vec![
        format!("sk-ant-api03-{}", a(10)),
        format!("sk-proj-{}", a(10)),
        format!("AIza{}abc", a(8)),
        format!("nvapi-{}", a(10)),
        format!("ghp_{}", a(9)),
        format!("AKIA{}", "ABCD".repeat(4)),
        format!("Bearer {}", a(8)),
        format!(
            "-----BEGIN {} KEY-----\nabc\n-----END {0} KEY-----",
            "PRIVATE"
        ),
        format!("https://host/v1?key={}", a(3)),
    ]
}

#[test]
fn credentials_are_found_and_removed() {
    for fake in fakes() {
        let text = format!("before \"{fake}\" after");
        assert!(secrets::find(&text).is_some(), "missed {fake}");
        let clean = secrets::redact(&text);
        assert!(clean.contains(secrets::REDACTED), "{clean}");
        assert!(
            clean.starts_with("before ") && clean.ends_with(" after"),
            "{clean}"
        );
        assert_eq!(secrets::find(&clean), None, "{clean}");
    }
}

#[test]
fn ordinary_text_is_untouched() {
    for text in [
        "task-management",
        "the bearer of news",
        "monkey=1",
        EMPTY,
        "?page=2",
    ] {
        assert_eq!(secrets::find(text), None, "{text}");
        assert_eq!(secrets::redact(text), text);
    }
}

#[test]
fn credential_headers_are_recognised_by_name() {
    for name in [
        "Authorization",
        "x-api-key",
        "X-Goog-Api-Key",
        "cookie",
        "Set-Cookie",
    ] {
        assert!(secrets::is_sensitive_header(name), "{name}");
    }
    assert!(!secrets::is_sensitive_header("content-type"));
}

#[test]
fn a_session_sees_no_more_than_its_class_allows() {
    use harness_types::DataClass::{self, *};
    let all = [None, Some(Public), Some(Internal), Some(Proprietary)];
    let seen = |own| all.map(|data| DataClass::may_see(own, data));
    assert_eq!(seen(None), [true, true, false, false]);
    assert_eq!(seen(Some(Public)), [false, true, false, false]);
    assert_eq!(seen(Some(Internal)), [false, true, true, false]);
    assert_eq!(seen(Some(Proprietary)), [true; 4]);
}

#[test]
fn a_mix_is_as_sensitive_as_its_most_sensitive_part() {
    use harness_types::DataClass::{self, *};
    for (parts, whole) in [
        (vec![Some(Public)], Some(Public)),
        (vec![Some(Public), Some(Internal)], Some(Internal)),
        (
            vec![Some(Internal), Some(Proprietary), None],
            Some(Proprietary),
        ),
        (vec![Some(Internal), None], None),
        (vec![], None),
    ] {
        assert_eq!(DataClass::of_all(parts.clone()), whole, "{parts:?}");
    }
}
