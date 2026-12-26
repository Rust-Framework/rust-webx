//! Declarative field schema for payment provider settings.
//!
//! A [`ConfigSchema`] describes the keys, value kinds, requiredness, secret
//! classification and per-field defaults of a provider's `settings` object.
//! The schema drives offline validation ([`ConfigSchema::validate`]) and default
//! assembly ([`ConfigSchema::assemble`]); adapters only declare the data and
//! override [`crate::IPaymentProviderBuilder::validate_constraints`] for rules
//! the schema cannot express.
//!
//! The contract is deliberately data-only: it carries no label, help text or
//! example copy (i18n belongs to the business language pack). Unknown keys are
//! preserved untouched, and JSON `null` is treated as an absent field.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::PaymentError;
use crate::ids::ProviderId;

/// Declared value kind of a configuration field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigFieldKind {
    /// UTF-8 string.
    String,
    /// Integer number (no fraction or exponent fraction).
    Integer,
    /// Any JSON number.
    Number,
    /// Boolean.
    Boolean,
    /// Nested object; child fields are described by [`ConfigFieldSchema::fields`].
    Object,
    /// Array; when [`ConfigFieldSchema::fields`] is non-empty, each element must
    /// be an object validated against those element fields.
    Array,
}

impl ConfigFieldKind {
    /// Lowercase wire name used in validation messages.
    fn as_str(&self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Object => "object",
            Self::Array => "array",
        }
    }
}

/// Sensitivity class of a field: drives redacted display and secret-reference
/// resolution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSecretClass {
    /// Ordinary configuration value.
    #[default]
    None,
    /// Credential or key material; never echoed back in error messages.
    Secret,
}

/// One configuration field (nested objects and object arrays are described
/// recursively through [`Self::fields`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigFieldSchema {
    /// Settings object key.
    pub key: String,
    /// Declared value kind.
    pub kind: ConfigFieldKind,
    /// Whether the field must be present (a JSON `null` counts as absent).
    pub required: bool,
    /// Sensitivity class.
    #[serde(default)]
    pub secret: ConfigSecretClass,
    /// Value filled by [`ConfigSchema::assemble`] when the field is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// Child fields for [`ConfigFieldKind::Object`]; element fields for an
    /// object-valued [`ConfigFieldKind::Array`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<ConfigFieldSchema>,
}

impl ConfigFieldSchema {
    fn new(key: impl Into<String>, kind: ConfigFieldKind) -> Self {
        Self {
            key: key.into(),
            kind,
            required: false,
            secret: ConfigSecretClass::None,
            default: None,
            fields: Vec::new(),
        }
    }

    /// A string field.
    pub fn string(key: impl Into<String>) -> Self {
        Self::new(key, ConfigFieldKind::String)
    }

    /// An integer field.
    pub fn integer(key: impl Into<String>) -> Self {
        Self::new(key, ConfigFieldKind::Integer)
    }

    /// A number field.
    pub fn number(key: impl Into<String>) -> Self {
        Self::new(key, ConfigFieldKind::Number)
    }

    /// A boolean field.
    pub fn boolean(key: impl Into<String>) -> Self {
        Self::new(key, ConfigFieldKind::Boolean)
    }

    /// A nested object field.
    pub fn object(key: impl Into<String>) -> Self {
        Self::new(key, ConfigFieldKind::Object)
    }

    /// An array field.
    pub fn array(key: impl Into<String>) -> Self {
        Self::new(key, ConfigFieldKind::Array)
    }

    /// Mark the field required.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Mark the field as secret material.
    pub fn secret(mut self) -> Self {
        self.secret = ConfigSecretClass::Secret;
        self
    }

    /// Set the default value assembled when the field is absent.
    pub fn default_value(mut self, value: impl Into<Value>) -> Self {
        self.default = Some(value.into());
        self
    }

    /// Append a child (nested object property or array element property).
    pub fn field(mut self, child: ConfigFieldSchema) -> Self {
        self.fields.push(child);
        self
    }
}

/// Field table for one settings object.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigSchema {
    /// Declared fields.
    pub fields: Vec<ConfigFieldSchema>,
}

impl ConfigSchema {
    /// Build a schema from an iterator of field schemas.
    pub fn new(fields: impl IntoIterator<Item = ConfigFieldSchema>) -> Self {
        Self {
            fields: fields.into_iter().collect(),
        }
    }

    /// Whether the schema declares no fields.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Look up the declared field for `key`.
    pub fn field(&self, key: &str) -> Option<&ConfigFieldSchema> {
        self.fields.iter().find(|field| field.key == key)
    }

    /// Validate `settings` against the schema (offline, no network).
    ///
    /// Checks requiredness, declared kinds, and that secret fields carry a
    /// non-empty string when present. Unknown keys are ignored. Errors are
    /// [`PaymentError::config`] carrying the field path (e.g. `accounts[0].secret_key`)
    /// and the expected kind; they never echo a secret value.
    pub fn validate(&self, provider: ProviderId, settings: &Value) -> Result<(), PaymentError> {
        validate_fields(&provider, &self.fields, settings, "")
    }

    /// Fill missing declared defaults onto a clone of `settings`, then return it.
    ///
    /// Only absent fields receive a default; existing values are not rewritten,
    /// unknown keys are not removed, and a missing optional object/array is not
    /// created out of thin air. Nested defaults are filled only inside objects
    /// and array elements that are already present. A non-object `settings`
    /// returns [`PaymentError::config`].
    pub fn assemble(&self, provider: ProviderId, settings: &Value) -> Result<Value, PaymentError> {
        let Some(object) = settings.as_object() else {
            return Err(PaymentError::config(provider, "settings must be an object"));
        };
        let mut assembled = object.clone();
        assemble_fields(&self.fields, &mut assembled, "")?;
        Ok(Value::Object(assembled))
    }
}

fn child_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn validate_fields(
    provider: &ProviderId,
    fields: &[ConfigFieldSchema],
    settings: &Value,
    path: &str,
) -> Result<(), PaymentError> {
    let Some(object) = settings.as_object() else {
        return Err(PaymentError::config(
            provider.clone(),
            format!("{path} must be an object", path = path),
        ));
    };

    for field in fields {
        let path = child_path(path, &field.key);
        let present = match object.get(&field.key) {
            Some(Value::Null) | None => None,
            Some(value) => Some(value),
        };
        let Some(value) = present else {
            if field.required {
                return Err(PaymentError::config(
                    provider.clone(),
                    format!("{path} is required"),
                ));
            }
            continue;
        };

        check_kind(provider, field, value, &path)?;

        if field.secret == ConfigSecretClass::Secret {
            let is_empty_secret = match value.as_str() {
                Some(text) => text.trim().is_empty(),
                None => true,
            };
            if is_empty_secret {
                return Err(PaymentError::config(
                    provider.clone(),
                    format!("{path} must be a non-empty string"),
                ));
            }
        }

        match field.kind {
            ConfigFieldKind::Object => {
                if !field.fields.is_empty() {
                    validate_fields(provider, &field.fields, value, &path)?;
                }
            }
            ConfigFieldKind::Array => {
                if !field.fields.is_empty() {
                    let Some(items) = value.as_array() else {
                        unreachable!("kind checked above");
                    };
                    for (index, item) in items.iter().enumerate() {
                        let element_path = format!("{path}[{index}]");
                        validate_fields(provider, &field.fields, item, &element_path)?;
                    }
                }
            }
            ConfigFieldKind::String
            | ConfigFieldKind::Integer
            | ConfigFieldKind::Number
            | ConfigFieldKind::Boolean => {}
        }
    }
    Ok(())
}

fn check_kind(
    provider: &ProviderId,
    field: &ConfigFieldSchema,
    value: &Value,
    path: &str,
) -> Result<(), PaymentError> {
    let ok = match field.kind {
        ConfigFieldKind::String => value.is_string(),
        ConfigFieldKind::Integer => value.is_i64() || value.is_u64(),
        ConfigFieldKind::Number => value.is_number(),
        ConfigFieldKind::Boolean => value.as_bool().is_some(),
        ConfigFieldKind::Object => value.is_object(),
        ConfigFieldKind::Array => value.is_array(),
    };
    if ok {
        Ok(())
    } else {
        Err(PaymentError::config(
            provider.clone(),
            format!("{path}: expected {}", field.kind.as_str()),
        ))
    }
}

fn assemble_fields(
    fields: &[ConfigFieldSchema],
    object: &mut serde_json::Map<String, Value>,
    path: &str,
) -> Result<(), PaymentError> {
    for field in fields {
        let path = child_path(path, &field.key);
        let absent = matches!(object.get(&field.key), None | Some(Value::Null));
        if absent {
            if let Some(default) = &field.default {
                object.insert(field.key.clone(), default.clone());
            }
            continue;
        }

        match field.kind {
            ConfigFieldKind::Object => {
                if let Some(child) = object.get_mut(&field.key).and_then(Value::as_object_mut) {
                    assemble_fields(&field.fields, child, &path)?;
                }
            }
            ConfigFieldKind::Array => {
                if let Some(items) = object.get_mut(&field.key).and_then(Value::as_array_mut) {
                    for (index, item) in items.iter_mut().enumerate() {
                        if let Some(child) = item.as_object_mut() {
                            let element_path = format!("{path}[{index}]");
                            assemble_fields(&field.fields, child, &element_path)?;
                        }
                    }
                }
            }
            ConfigFieldKind::String
            | ConfigFieldKind::Integer
            | ConfigFieldKind::Number
            | ConfigFieldKind::Boolean => {}
        }
    }
    Ok(())
}
