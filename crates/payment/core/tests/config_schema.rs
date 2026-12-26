//! Offline contract tests for the declarative settings schema.

use serde_json::json;
use webx_pay::{ConfigFieldSchema, ConfigSchema, ConfigSecretClass, PaymentError, ProviderId};

fn sample_schema() -> ConfigSchema {
    ConfigSchema::new(vec![
        ConfigFieldSchema::array("accounts")
            .required()
            .field(ConfigFieldSchema::string("id").default_value("default"))
            .field(ConfigFieldSchema::string("secret_key").required().secret())
            .field(ConfigFieldSchema::object("meta").field(ConfigFieldSchema::string("region"))),
        ConfigFieldSchema::string("api_base").default_value("https://api.example.com"),
        ConfigFieldSchema::integer("timeout_seconds").default_value(30),
        ConfigFieldSchema::boolean("allow_private_networks").default_value(false),
    ])
}

fn provider() -> ProviderId {
    ProviderId::Stripe
}

#[test]
fn empty_schema_is_empty_and_has_no_fields() {
    let schema = ConfigSchema::default();
    assert!(schema.is_empty());
    assert!(schema.field("anything").is_none());
}

#[test]
fn required_field_missing_is_a_config_error_with_path() {
    let schema = sample_schema();
    let error = schema
        .validate(provider(), &json!({}))
        .expect_err("missing required accounts");
    match error {
        PaymentError::Config { provider, detail } => {
            assert_eq!(provider, ProviderId::Stripe);
            assert!(detail.contains("accounts"), "{detail}");
        }
        other => panic!("expected Config, got {other:?}"),
    }
}

#[test]
fn nested_object_and_array_element_paths_are_reported() {
    let schema = sample_schema();

    let missing_secret = json!({ "accounts": [{ "id": "acct" }] });
    let error = schema
        .validate(provider(), &missing_secret)
        .expect_err("missing secret_key");
    assert!(
        error.to_string().contains("accounts[0].secret_key"),
        "{}",
        error.to_string()
    );

    let bad_meta = json!({
        "accounts": [{
            "secret_key": "sk_test_fixture",
            "meta": { "region": 42 }
        }]
    });
    let error = schema
        .validate(provider(), &bad_meta)
        .expect_err("meta.region must be a string");
    assert!(
        error.to_string().contains("accounts[0].meta.region"),
        "{}",
        error.to_string()
    );
}

#[test]
fn null_is_treated_as_absent() {
    let schema = sample_schema();

    // Optional null field passes; the top-level required `accounts` is still absent.
    let optional_null = json!({ "accounts": null, "api_base": null });
    let error = schema
        .validate(provider(), &optional_null)
        .expect_err("accounts null");
    assert!(error.to_string().contains("accounts"));

    // Required null inside an account is missing.
    let required_null = json!({
        "accounts": [{ "secret_key": null }]
    });
    let error = schema
        .validate(provider(), &required_null)
        .expect_err("secret_key null");
    assert!(
        error.to_string().contains("accounts[0].secret_key"),
        "{}",
        error.to_string()
    );
}

#[test]
fn type_mismatch_reports_expected_kind() {
    let schema = sample_schema();
    let value = json!({
        "accounts": [{ "secret_key": "sk_test_fixture" }],
        "timeout_seconds": "thirty"
    });
    let error = schema
        .validate(provider(), &value)
        .expect_err("bad integer");
    assert!(error
        .to_string()
        .contains("timeout_seconds: expected integer"));

    let float = json!({
        "accounts": [{ "secret_key": "sk_test_fixture" }],
        "timeout_seconds": 1.5
    });
    let error = schema
        .validate(provider(), &float)
        .expect_err("float rejected");
    assert!(error
        .to_string()
        .contains("timeout_seconds: expected integer"));
}

#[test]
fn secret_blank_value_is_rejected_and_never_echoed() {
    let schema = sample_schema();
    let secret = "sk_test_do_not_leak_42";
    let value = json!({
        "accounts": [{ "secret_key": "   " }]
    });
    let error = schema
        .validate(provider(), &value)
        .expect_err("blank secret");
    let PaymentError::Config { detail, .. } = error else {
        panic!("expected Config");
    };
    assert!(detail.contains("accounts[0].secret_key"));
    assert!(detail.contains("non-empty string"));
    assert!(!detail.contains(secret));
    assert!(!detail.contains("sk_test_do_not_leak"));

    // A non-string secret fails the string kind check (same field path, no value echo).
    let value = json!({ "accounts": [{ "secret_key": 42 }] });
    let error = schema
        .validate(provider(), &value)
        .expect_err("non-string secret");
    assert!(error.to_string().contains("accounts[0].secret_key"));
    assert!(error.to_string().contains("expected string"));
}

#[test]
fn assemble_fills_defaults_and_is_idempotent() {
    let schema = sample_schema();
    let assembled = schema
        .assemble(provider(), &json!({}))
        .expect("assemble empty settings");

    assert_eq!(
        assembled.get("api_base").and_then(|v| v.as_str()),
        Some("https://api.example.com")
    );
    assert_eq!(
        assembled.get("timeout_seconds").and_then(|v| v.as_u64()),
        Some(30)
    );
    assert_eq!(
        assembled
            .get("allow_private_networks")
            .and_then(|v| v.as_bool()),
        Some(false)
    );

    // A second assemble does not change the assembled value.
    let again = schema
        .assemble(provider(), &assembled)
        .expect("re-assemble");
    assert_eq!(assembled, again);
}

#[test]
fn assemble_keeps_unknown_keys_and_existing_values() {
    let schema = sample_schema();
    let input = json!({
        "accounts": [{ "secret_key": "sk_test_fixture", "region": "cn" }],
        "unknown_top_level": "kept",
        "timeout_seconds": 12
    });

    let assembled = schema.assemble(provider(), &input).expect("assemble");
    assert_eq!(
        assembled.get("unknown_top_level").and_then(|v| v.as_str()),
        Some("kept")
    );
    assert_eq!(
        assembled.get("timeout_seconds").and_then(|v| v.as_u64()),
        Some(12)
    );
    // Existing nested values are rewritten neither nor dropped.
    let account = assembled["accounts"][0].as_object().unwrap();
    assert_eq!(account.get("region").and_then(|v| v.as_str()), Some("cn"));
    // The original input is untouched.
    assert_eq!(input["timeout_seconds"], json!(12));
}

#[test]
fn assemble_does_not_create_missing_optional_objects() {
    let schema = sample_schema();
    let assembled = schema
        .assemble(provider(), &json!({ "accounts": [{}] }))
        .expect("assemble");
    let account = &assembled["accounts"][0];
    assert!(account.get("meta").is_none());
    assert_eq!(account.get("id").and_then(|v| v.as_str()), Some("default"));
}

#[test]
fn non_object_settings_are_rejected() {
    let schema = sample_schema();
    let error = schema
        .assemble(provider(), &json!("not-an-object"))
        .expect_err("non-object assemble");
    assert!(matches!(error, PaymentError::Config { .. }));
    let error = schema
        .validate(provider(), &json!([1, 2, 3]))
        .expect_err("non-object validate");
    assert!(matches!(error, PaymentError::Config { .. }));
}

#[test]
fn serialized_field_shape_is_limited_to_the_contract_whitelist() {
    let leaf = ConfigFieldSchema::string("secret_key")
        .required()
        .secret()
        .default_value("placeholder");
    let leaf_value = serde_json::to_value(&leaf).expect("serialize field");
    let leaf_keys: Vec<&str> = leaf_value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        !leaf_keys.contains(&"fields"),
        "empty fields must be omitted"
    );

    let nested = ConfigFieldSchema::object("meta").field(ConfigFieldSchema::string("region"));
    let nested_value = serde_json::to_value(&nested).expect("serialize nested");
    let nested_keys: Vec<&str> = nested_value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    let mut expected = vec!["fields", "key", "kind", "required", "secret"];
    expected.sort_unstable();
    let mut nested_sorted = nested_keys;
    nested_sorted.sort_unstable();
    assert_eq!(nested_sorted, expected);

    // No copywriting fields may leak into the serialized schema.
    let text = serde_json::to_string(&nested_value).unwrap();
    for forbidden in ["label", "help", "example", "description", "title"] {
        assert!(
            !text.contains(forbidden),
            "forbidden key `{forbidden}` in {text}"
        );
    }

    assert_eq!(leaf.secret, ConfigSecretClass::Secret);
}

#[test]
fn field_lookup_is_by_key() {
    let schema = sample_schema();
    assert!(schema.field("api_base").is_some());
    assert!(schema.field("not_declared").is_none());
}
