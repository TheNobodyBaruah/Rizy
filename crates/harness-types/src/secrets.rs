//! Finds and removes credentials. Recordings and traces share this scrubber (FR-2.6, FR-5.7).
use regex::Regex;
use std::{borrow::Cow, sync::LazyLock};

/// What a removed credential is replaced with.
pub const REDACTED: &str = "[REDACTED]";

/// Kinds of credential. A `keep` group is the part of the match that stays after redaction.
static PATTERNS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        (
            "private key",
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----(?s:.*?)(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
        ),
        (
            "API key",
            r"\b(?:sk-|nvapi-|hf_|gsk_|xox[a-z]-)[A-Za-z0-9_-]{20,}",
        ),
        ("Google API key", r"\bAIza[A-Za-z0-9_-]{35}"),
        (
            "GitHub token",
            r"\b(?:gh[a-z]_|github_pat_)[A-Za-z0-9_]{36,}",
        ),
        ("AWS access key", r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b"),
        (
            "bearer token",
            r"(?P<keep>(?i:\bbearer)\s+)[A-Za-z0-9._~+/-]{16,}=*",
        ),
        (
            "URL credential",
            r#"(?P<keep>[?&](?:key|api_key|token|access_token)=)[^&\s"\[]+"#,
        ),
    ]
    .into_iter()
    .map(|(kind, pattern)| {
        #[allow(
            clippy::expect_used,
            reason = "constant patterns, compiled by every test"
        )]
        let regex = Regex::new(pattern).expect("valid pattern");
        (kind, regex)
    })
    .collect()
});

/// Returns the kind of the first credential found in `text`.
#[must_use]
pub fn find(text: &str) -> Option<&'static str> {
    PATTERNS
        .iter()
        .find(|(_, regex)| regex.is_match(text))
        .map(|(kind, _)| *kind)
}

/// Replaces every credential in `text` with [`REDACTED`].
#[must_use]
pub fn redact(text: &str) -> Cow<'_, str> {
    let mut clean = Cow::Borrowed(text);
    for (_, regex) in PATTERNS.iter() {
        let replaced = regex.replace_all(&clean, |found: &regex::Captures<'_>| {
            format!(
                "{}{REDACTED}",
                found.name("keep").map_or("", |keep| keep.as_str())
            )
        });
        if let Cow::Owned(replaced) = replaced {
            clean = Cow::Owned(replaced);
        }
    }
    clean
}

/// Whether a header with this name carries a credential, whatever its value looks like.
#[must_use]
pub fn is_sensitive_header(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "cookie",
        "set-cookie",
    ];
    NAMES.iter().any(|known| name.eq_ignore_ascii_case(known))
}
