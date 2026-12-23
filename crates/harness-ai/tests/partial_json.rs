//! Reading tool arguments while they are still arriving (FR-2.1).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_ai::partial_json::parse;
use serde_json::{Value, json};

#[test]
fn unfinished_objects_show_what_is_known() {
    for (text, expected) in [
        ("", json!({})),
        ("{", json!({})),
        (r#"{"pa"#, json!({})),
        (r#"{"path":"#, json!({})),
        (r#"{"path":"src/ma"#, json!({"path": "src/ma"})),
        (r#"{"a":"x\"#, json!({"a": "x"})),
        (r#"{"a":"x\u00"#, json!({"a": "x"})),
        (r#"{"a":"x\ud83d\ude"#, json!({"a": "x"})),
        (r#"{"n":12"#, json!({})),
        (r#"{"n":12,"#, json!({"n": 12})),
        (r#"{"ok":tru"#, json!({})),
        (
            r#"{"edits":[{"old":"a","new":"b"},{"old":"c"#,
            json!({"edits": [{"old": "a", "new": "b"}, {"old": "c"}]}),
        ),
        ("[1,2", json!({})),
        ("nonsense", json!({})),
    ] {
        assert_eq!(parse(text), expected, "{text}");
    }
}

#[test]
fn every_prefix_is_an_object_and_the_whole_is_exact() {
    let whole = json!({
        "s": "caf\u{e9} \"q\" \\ \n \u{1F600}", "n": -1.5e3, "t": true, "z": null,
        "nested": {"list": [1, [], {}, "x"], "empty": ""}
    });
    for text in [
        whole.to_string(),
        serde_json::to_string_pretty(&whole).unwrap(),
    ] {
        for (end, _) in text.char_indices() {
            assert!(parse(&text[..end]).is_object(), "{}", &text[..end]);
        }
        assert_eq!(parse(&text), whole);
    }
}

#[test]
fn hostile_nesting_does_not_overflow_the_stack() {
    let text = format!("{{\"a\":{}", "[".repeat(1_000_000));
    assert!(matches!(parse(&text), Value::Object(_)));
}
