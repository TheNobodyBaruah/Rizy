//! Loading capability descriptors from configuration (FR-2.2).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_ai::{Capability, Catalogue, ModelId};

const GOOD: &str = r#"
[[model]]
id = "acme/large"
capabilities = ["tools", "vision", "reasoning", "reasoning_opaque"]
context_window = 200000
usd_per_mtok_in = 3.0
usd_per_mtok_out = 15.0
"#;

#[test]
fn a_valid_descriptor_loads() {
    let models = Catalogue::from_toml(GOOD).unwrap().models;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id.to_string(), "acme/large");
    assert!(models[0].capabilities.contains(&Capability::Vision));
    assert_eq!(models[0].context_window, 200_000);
}

#[test]
fn an_unknown_capability_or_field_is_rejected_with_its_line() {
    let error = Catalogue::from_toml(&GOOD.replace("vision", "telepathy"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("telepathy") && error.contains("line 4"),
        "{error}"
    );
    let error = Catalogue::from_toml(&format!("{GOOD}speed = 9\n"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("speed") && error.contains("line 8"),
        "{error}"
    );
}

#[test]
fn impossible_descriptors_are_rejected() {
    for (from, to) in [
        ("200000", "0"),
        ("3.0", "-3.0"),
        ("15.0", "nan"),
        ("\"reasoning\", ", ""),
        ("acme/large", "large"),
    ] {
        assert!(
            Catalogue::from_toml(&GOOD.replace(from, to)).is_err(),
            "{from} -> {to}"
        );
    }
    assert!(
        Catalogue::from_toml(&format!("{GOOD}{GOOD}")).is_err(),
        "duplicate"
    );
    assert!(
        Catalogue::from_toml(&GOOD.replace("usd_per_mtok_in = 3.0\n", "")).is_err(),
        "no cost"
    );
}

#[test]
fn model_names_need_a_vendor_and_a_name() {
    assert!("router/lab/model".parse::<ModelId>().is_ok());
    for bad in ["", "model", "/model", "vendor/", "a b/c"] {
        assert!(bad.parse::<ModelId>().is_err(), "{bad:?}");
    }
}

#[test]
fn two_providers_cannot_share_a_name() {
    // Otherwise a cloud endpoint could pass for a local one of the same name.
    let entry = |url: &str| {
        format!("[[provider]]\nname = \"p\"\nformat = \"anthropic\"\nbase_url = \"{url}\"\n")
    };
    let text = entry("http://127.0.0.1/v1") + &entry("https://cloud.test/v1");
    let error = Catalogue::from_toml(&text).unwrap_err().to_string();
    assert!(
        error.contains("\"p\"") && error.contains("twice"),
        "{error}"
    );
}
