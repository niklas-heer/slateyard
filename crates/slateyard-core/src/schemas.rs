//! Built-in card schemas and bounded JSON Schema Draft 2020-12 validation.

use serde_json::{Value, json};
use slateyard_model::SchemaId;

use crate::error::{CoreError, CoreResult};

/// Maximum serialized size of a registered schema document.
pub const MAX_SCHEMA_BYTES: usize = 256 * 1024;

/// Maximum serialized size of a card payload.
pub const MAX_PAYLOAD_BYTES: usize = 256 * 1024;

/// Maximum nesting depth of schema documents and card payloads.
pub const MAX_JSON_DEPTH: usize = 64;

/// Maximum number of validation messages reported for one payload.
pub const MAX_REPORTED_ERRORS: usize = 16;

/// Accepted `$schema` dialect URI.
pub const DRAFT_2020_12_URI: &str = "https://json-schema.org/draft/2020-12/schema";

/// A built-in card schema shipped with Slateyard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinSchema {
    /// Stable schema revision ID (for example, `builtin.note@1`).
    pub id: SchemaId,
    /// Card type name.
    pub card_type: &'static str,
    /// Schema revision number.
    pub revision: u32,
    /// JSON Schema Draft 2020-12 document.
    pub schema: Value,
}

/// Return the Draft 2020-12 schema documents for all built-in card types.
///
/// # Errors
/// Returns [`CoreError::Internal`] only if a built-in schema ID were empty.
pub fn builtin_schemas() -> CoreResult<Vec<BuiltinSchema>> {
    let docs = [
        (
            // `to` addresses another actor; `reaction` is a short answer such as
            // `approved`, often to a question's choices.
            "note",
            json!({
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": { "type": "string", "minLength": 1 },
                    "to": { "type": "string" },
                    "reaction": { "type": "string" }
                }
            }),
        ),
        (
            "status",
            json!({
                "type": "object",
                "required": ["state"],
                "properties": {
                    "state": { "type": "string", "minLength": 1 },
                    "detail": { "type": "string" }
                }
            }),
        ),
        (
            "result",
            json!({
                "type": "object",
                "required": ["commit"],
                "properties": {
                    "commit": { "type": "string", "minLength": 1 },
                    "tests_passed": { "type": "integer", "minimum": 0 },
                    "tests_failed": { "type": "integer", "minimum": 0 },
                    "summary": { "type": "string" }
                }
            }),
        ),
        (
            // `choices` offers one-click answers; `context` explains what the asker needs.
            "question",
            json!({
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": { "type": "string", "minLength": 1 },
                    "to": { "type": "string" },
                    "choices": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "maxItems": 8
                    },
                    "context": { "type": "string" }
                }
            }),
        ),
        (
            "handoff",
            json!({
                "type": "object",
                "required": ["summary"],
                "properties": {
                    "summary": { "type": "string", "minLength": 1 },
                    "commit": { "type": "string" },
                    "branch": { "type": "string" }
                }
            }),
        ),
        (
            // Posted by the daemon when Latchrun refuses an alias. Secret-free by design: it
            // names the alias and operation, never the argv or command output.
            "policy_denied",
            json!({
                "type": "object",
                "required": ["alias", "operation_id", "reason"],
                "properties": {
                    "alias": { "type": "string", "minLength": 1 },
                    "operation_id": { "type": "string", "minLength": 1 },
                    "reason": { "type": "string", "minLength": 1 }
                }
            }),
        ),
    ];
    docs.into_iter()
        .map(|(card_type, schema)| {
            Ok(BuiltinSchema {
                id: builtin_schema_id(card_type)?,
                card_type,
                revision: 1,
                schema,
            })
        })
        .collect()
}

/// Stable ID of revision 1 of a built-in card type's schema.
///
/// # Errors
/// Returns [`CoreError::InvalidInput`] if `card_type` is empty.
pub fn builtin_schema_id(card_type: &str) -> CoreResult<SchemaId> {
    Ok(SchemaId::new(format!("builtin.{card_type}@1"))?)
}

/// Check a custom schema document before registering it.
///
/// Enforces the size and depth bounds, rejects `$ref`/`$dynamicRef` targets outside the
/// document, requires the Draft 2020-12 dialect when `$schema` is present, validates the
/// document against the Draft 2020-12 meta-schema, and compiles it.
///
/// # Errors
/// Returns [`CoreError::InvalidInput`] for bound violations or external references and
/// [`CoreError::SchemaValidation`] if the document is not a valid schema.
pub fn check_schema_document(card_type: &str, schema: &Value) -> CoreResult<()> {
    check_bounds("schema", schema, MAX_SCHEMA_BYTES)?;
    if !schema.is_object() && !schema.is_boolean() {
        return Err(CoreError::invalid(
            "schema must be a JSON object or boolean",
        ));
    }
    if let Some(dialect) = schema.get("$schema")
        && dialect.as_str() != Some(DRAFT_2020_12_URI)
    {
        return Err(CoreError::invalid(format!(
            "schema `$schema` must be `{DRAFT_2020_12_URI}`"
        )));
    }
    reject_external_refs(schema)?;
    jsonschema::draft202012::meta::validate(schema).map_err(|error| {
        CoreError::SchemaValidation {
            card_type: card_type.to_owned(),
            errors: vec![format!(
                "{}: {error}",
                display_path(&error.instance_path().to_string())
            )],
        }
    })?;
    compile(card_type, schema).map(drop)
}

/// Validate a card payload against a (previously checked) schema document.
///
/// # Errors
/// Returns [`CoreError::InvalidInput`] for bound violations and
/// [`CoreError::SchemaValidation`] with path-qualified messages if the payload is invalid.
pub fn validate_payload(card_type: &str, schema: &Value, payload: &Value) -> CoreResult<()> {
    check_bounds("card payload", payload, MAX_PAYLOAD_BYTES)?;
    let validator = compile(card_type, schema)?;
    let errors: Vec<String> = validator
        .iter_errors(payload)
        .take(MAX_REPORTED_ERRORS)
        .map(|error| {
            format!(
                "{}: {error}",
                display_path(&error.instance_path().to_string())
            )
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(CoreError::SchemaValidation {
            card_type: card_type.to_owned(),
            errors,
        })
    }
}

fn compile(card_type: &str, schema: &Value) -> CoreResult<jsonschema::Validator> {
    jsonschema::draft202012::new(schema).map_err(|error| CoreError::SchemaValidation {
        card_type: card_type.to_owned(),
        errors: vec![format!("schema does not compile: {error}")],
    })
}

const fn display_path(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

fn check_bounds(what: &str, value: &Value, max_bytes: usize) -> CoreResult<()> {
    let size = serde_json::to_vec(value)?.len();
    if size > max_bytes {
        return Err(CoreError::invalid(format!(
            "{what} is {size} bytes; the limit is {max_bytes} bytes"
        )));
    }
    if exceeds_depth(value, MAX_JSON_DEPTH) {
        return Err(CoreError::invalid(format!(
            "{what} nesting exceeds the depth limit of {MAX_JSON_DEPTH}"
        )));
    }
    Ok(())
}

/// Return `true` if `value` nests deeper than `remaining` levels.
fn exceeds_depth(value: &Value, remaining: usize) -> bool {
    let mut children: Box<dyn Iterator<Item = &Value>> = match value {
        Value::Array(items) => Box::new(items.iter()),
        Value::Object(map) => Box::new(map.values()),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => return false,
    };
    remaining
        .checked_sub(1)
        .is_none_or(|next| children.any(|child| exceeds_depth(child, next)))
}

fn reject_external_refs(value: &Value) -> CoreResult<()> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "$ref" || key == "$dynamicRef" {
                    let target = child.as_str().unwrap_or_default();
                    if !target.starts_with('#') {
                        return Err(CoreError::invalid(format!(
                            "schema `{key}` must reference a location inside the document (got `{target}`)"
                        )));
                    }
                }
                reject_external_refs(child)?;
            }
            Ok(())
        }
        Value::Array(items) => items.iter().try_for_each(reject_external_refs),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin(card_type: &str) -> Value {
        builtin_schemas()
            .unwrap()
            .into_iter()
            .find(|s| s.card_type == card_type)
            .unwrap()
            .schema
    }

    #[test]
    fn builtin_schemas_are_valid_documents() {
        let schemas = builtin_schemas().unwrap();
        assert_eq!(schemas.len(), slateyard_model::BUILTIN_CARD_TYPES.len());
        for schema in schemas {
            check_schema_document(schema.card_type, &schema.schema).unwrap();
            assert_eq!(
                schema.id.as_str(),
                format!("builtin.{}@1", schema.card_type)
            );
        }
    }

    #[test]
    fn builtin_payloads_validate() {
        validate_payload("note", &builtin("note"), &json!({"text": "hi"})).unwrap();
        validate_payload(
            "result",
            &builtin("result"),
            &json!({"commit": "abc", "tests_passed": 3, "tests_failed": 0}),
        )
        .unwrap();
        let err = validate_payload("result", &builtin("result"), &json!({"tests_passed": -1}))
            .unwrap_err();
        let CoreError::SchemaValidation { errors, .. } = err else {
            panic!("unexpected error {err:?}");
        };
        assert!(errors.iter().any(|e| e.contains("commit")), "{errors:?}");
        assert!(
            errors.iter().any(|e| e.starts_with("/tests_passed")),
            "{errors:?}"
        );
    }

    #[test]
    fn questions_offer_typed_choices_and_notes_carry_reactions() {
        let question = builtin("question");
        validate_payload("question", &question, &json!({"text": "ship?"})).unwrap();
        validate_payload(
            "question",
            &question,
            &json!({
                "text": "ship?",
                "to": "human",
                "context": "tests pass",
                "choices": ["yes", "no"]
            }),
        )
        .unwrap();
        for bad in [
            json!({"text": "ship?", "choices": "yes"}),
            json!({"text": "ship?", "choices": [""]}),
            json!({"text": "ship?", "choices": [1]}),
            json!({"text": "ship?", "choices": ["1", "2", "3", "4", "5", "6", "7", "8", "9"]}),
            json!({"text": "ship?", "context": 3}),
        ] {
            let err = validate_payload("question", &question, &bad).unwrap_err();
            assert_eq!(
                err.code(),
                slateyard_model::ErrorCode::SchemaValidation,
                "{bad}"
            );
        }
        let note = builtin("note");
        validate_payload(
            "note",
            &note,
            &json!({"text": "go", "to": "claude-1", "reaction": "approved"}),
        )
        .unwrap();
        assert!(validate_payload("note", &note, &json!({"text": "go", "reaction": 1})).is_err());
    }

    #[test]
    fn empty_required_strings_are_rejected() {
        let err = validate_payload("note", &builtin("note"), &json!({"text": ""})).unwrap_err();
        assert_eq!(err.code(), slateyard_model::ErrorCode::SchemaValidation);
    }

    #[test]
    fn external_refs_are_rejected() {
        let schema = json!({"$ref": "https://example.com/schema.json"});
        let err = check_schema_document("bench", &schema).unwrap_err();
        assert_eq!(err.code(), slateyard_model::ErrorCode::InvalidInput);
        let nested = json!({"properties": {"a": {"$ref": "other.json#/x"}}});
        assert!(check_schema_document("bench", &nested).is_err());
        let local = json!({
            "$defs": {"n": {"type": "integer"}},
            "properties": {"a": {"$ref": "#/$defs/n"}}
        });
        check_schema_document("bench", &local).unwrap();
        validate_payload("bench", &local, &json!({"a": 1})).unwrap();
        assert!(validate_payload("bench", &local, &json!({"a": "x"})).is_err());
    }

    #[test]
    fn invalid_documents_and_dialects_are_rejected() {
        assert!(check_schema_document("bench", &json!({"type": "nope"})).is_err());
        assert!(check_schema_document("bench", &json!(42)).is_err());
        let old = json!({"$schema": "http://json-schema.org/draft-07/schema#"});
        assert!(check_schema_document("bench", &old).is_err());
    }

    #[test]
    fn size_and_depth_bounds_apply() {
        let big = json!({"text": "x".repeat(MAX_PAYLOAD_BYTES)});
        let err = validate_payload("note", &builtin("note"), &big).unwrap_err();
        assert_eq!(err.code(), slateyard_model::ErrorCode::InvalidInput);
        let mut deep = json!(1);
        for _ in 0..=MAX_JSON_DEPTH {
            deep = json!([deep]);
        }
        let payload = json!({"text": "ok", "deep": deep});
        assert!(validate_payload("note", &builtin("note"), &payload).is_err());
    }
}
