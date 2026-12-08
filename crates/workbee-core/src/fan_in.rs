//! Fan-in helpers shared by the broker, the MCP face and the CLI.
//!
//! Two concerns live here so every face agrees on them:
//!
//! - **Bounded structured output.** `bee_spawn.tasks[].outputSchema` is a JSON Schema the
//!   final summary turn must satisfy. The schema is size- and depth-capped before it is
//!   admitted, and the final text is validated against a documented keyword subset
//!   ([`validate_json`]) instead of trusting the model's own claim.
//! - **Git capability probes.** Batch-wide merge-conflict dry runs need
//!   `git merge-tree --write-tree` (git 2.38+). [`parse_git_version`] and
//!   [`git_supports_merge_tree`] are the one place that decides whether the host can do it.
//!
//! The validator deliberately implements a subset of JSON Schema (draft 2020-12 semantics for
//! the keywords it knows). Unknown keywords are annotations and are ignored, exactly as the
//! specification requires; unsupported *constraints* therefore never reject a value silently
//! by accident but also never enforce anything. The supported set is:
//! `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`, `items`,
//! `minItems`, `maxItems`, `minProperties`, `maxProperties`, `minLength`, `maxLength`,
//! `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `allOf`, `anyOf`, `oneOf`,
//! `not`, and local `$ref` (`#` and `#/...`).

use serde_json::Value;

use crate::error::CoreError;

/// Maximum serialized size of one `outputSchema` accepted from a caller.
pub const MAX_OUTPUT_SCHEMA_BYTES: usize = 16 * 1024;

/// Maximum nesting depth of one `outputSchema` (and of the values it validates).
pub const MAX_OUTPUT_SCHEMA_DEPTH: usize = 32;

/// Maximum characters of model text kept when a structured answer is unusable.
pub const MAX_STRUCTURED_FALLBACK_CHARS: usize = 2_000;

/// Maximum serialized size of a validated `structuredOutput` kept in a status.
///
/// The schema bounds shape, not size: a permissive schema (`{"type": "object"}`) would otherwise
/// let one bee carry an arbitrarily large answer into every `bee_status` response.
pub const MAX_STRUCTURED_OUTPUT_BYTES: usize = 64 * 1024;

/// Oldest git release supporting `git merge-tree --write-tree`.
pub const MIN_GIT_MERGE_TREE_VERSION: (u32, u32) = (2, 38);

/// Rejects an `outputSchema` that is not a bounded JSON object.
///
/// Only shape is checked here: the schema itself is applied by [`validate_json`], where any
/// keyword the validator does not know is an annotation (per the JSON Schema specification).
pub fn validate_output_schema(schema: &Value) -> Result<(), CoreError> {
    if !schema.is_object() {
        return Err(CoreError::InvalidOutputSchema(
            "the schema must be a JSON object".to_string(),
        ));
    }
    let bytes = serde_json::to_vec(schema).map_err(CoreError::from)?.len();
    if bytes > MAX_OUTPUT_SCHEMA_BYTES {
        return Err(CoreError::InvalidOutputSchema(format!(
            "the schema is {bytes} bytes, over the {MAX_OUTPUT_SCHEMA_BYTES}-byte ceiling"
        )));
    }
    let depth = json_depth(schema, 0);
    if depth > MAX_OUTPUT_SCHEMA_DEPTH {
        return Err(CoreError::InvalidOutputSchema(format!(
            "the schema nests {depth} levels deep, over the {MAX_OUTPUT_SCHEMA_DEPTH}-level ceiling"
        )));
    }
    Ok(())
}

fn json_depth(value: &Value, depth: usize) -> usize {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| json_depth(item, depth + 1))
            .max()
            .unwrap_or(depth),
        Value::Object(map) => map
            .values()
            .map(|item| json_depth(item, depth + 1))
            .max()
            .unwrap_or(depth),
        _ => depth,
    }
}

/// Validates `value` against the JSON Schema subset documented on this module.
///
/// Returns the first mismatch with a JSON-pointer-like location, so a retry prompt can tell the
/// model exactly which part of its answer was wrong.
pub fn validate_json(schema: &Value, value: &Value) -> Result<(), String> {
    validate_at(schema, value, "", schema, 0)
}

fn validate_at(
    schema: &Value,
    value: &Value,
    path: &str,
    root: &Value,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_OUTPUT_SCHEMA_DEPTH {
        return Err(format!(
            "{}: the schema nests deeper than {MAX_OUTPUT_SCHEMA_DEPTH} levels",
            location(path)
        ));
    }
    let object = match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return Err(format!("{}: rejected by the schema", location(path))),
        Value::Object(object) => object,
        other => {
            return Err(format!("{}: invalid schema node {other}", location(path)));
        }
    };

    if let Some(reference) = object.get("$ref") {
        let reference = reference
            .as_str()
            .ok_or_else(|| format!("{}: $ref must be a string", location(path)))?;
        let target = resolve_ref(root, reference)
            .ok_or_else(|| format!("{}: unresolved $ref '{reference}'", location(path)))?;
        validate_at(target, value, path, root, depth + 1)?;
    }

    if let Some(expected) = object.get("type") {
        check_type(expected, value, path)?;
    }

    if let Some(options) = object.get("enum").and_then(Value::as_array)
        && !options.iter().any(|option| option == value)
    {
        return Err(format!(
            "{}: {value} is not one of the allowed values",
            location(path)
        ));
    }

    if let Some(expected) = object.get("const")
        && expected != value
    {
        return Err(format!(
            "{}: expected the constant {expected}",
            location(path)
        ));
    }

    if let (Some(Value::Object(properties)), Some(map)) =
        (object.get("properties"), value.as_object())
    {
        for (name, subschema) in properties {
            if let Some(child) = map.get(name) {
                validate_at(subschema, child, &child_path(path, name), root, depth + 1)?;
            }
        }
    }

    if let Some(required) = object.get("required").and_then(Value::as_array) {
        for name in required {
            let Some(name) = name.as_str() else {
                return Err(format!(
                    "{}: required entries must be strings",
                    location(path)
                ));
            };
            if !value.as_object().is_some_and(|map| map.contains_key(name)) {
                return Err(format!(
                    "{}: missing required property '{name}'",
                    location(path)
                ));
            }
        }
    }

    if let Some(additional) = object.get("additionalProperties")
        && let Some(map) = value.as_object()
    {
        let declared = object.get("properties").and_then(Value::as_object);
        for (name, child) in map {
            if declared.is_some_and(|properties| properties.contains_key(name)) {
                continue;
            }
            match additional {
                Value::Bool(false) => {
                    return Err(format!("{}: unexpected property '{name}'", location(path)));
                }
                Value::Bool(true) => {}
                subschema => {
                    validate_at(subschema, child, &child_path(path, name), root, depth + 1)?;
                }
            }
        }
    }

    if let (Some(items), Some(array)) = (object.get("items"), value.as_array()) {
        for (index, child) in array.iter().enumerate() {
            validate_at(
                items,
                child,
                &child_path(path, &index.to_string()),
                root,
                depth + 1,
            )?;
        }
    }

    check_bounds(object, value, path)?;

    if let Some(all_of) = object.get("allOf").and_then(Value::as_array) {
        for subschema in all_of {
            validate_at(subschema, value, path, root, depth + 1)?;
        }
    }

    if let Some(any_of) = object.get("anyOf").and_then(Value::as_array)
        && !any_of
            .iter()
            .any(|subschema| validate_at(subschema, value, path, root, depth + 1).is_ok())
    {
        return Err(format!(
            "{}: does not match any allowed shape (anyOf)",
            location(path)
        ));
    }

    if let Some(one_of) = object.get("oneOf").and_then(Value::as_array) {
        let matches = one_of
            .iter()
            .filter(|subschema| validate_at(subschema, value, path, root, depth + 1).is_ok())
            .count();
        if matches != 1 {
            return Err(format!(
                "{}: matches {matches} of the allowed shapes (oneOf needs exactly 1)",
                location(path)
            ));
        }
    }

    if let Some(not) = object.get("not")
        && validate_at(not, value, path, root, depth + 1).is_ok()
    {
        return Err(format!(
            "{}: matches a shape the schema forbids (not)",
            location(path)
        ));
    }

    Ok(())
}

fn check_type(expected: &Value, value: &Value, path: &str) -> Result<(), String> {
    let names: Vec<&str> = match expected {
        Value::String(name) => vec![name.as_str()],
        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
        other => {
            return Err(format!(
                "{}: type must be a string or an array of strings, got {other}",
                location(path)
            ));
        }
    };
    if names.iter().any(|name| matches_type(name, value)) {
        return Ok(());
    }
    Err(format!(
        "{}: expected type {}, got {}",
        location(path),
        names.join(" or "),
        json_type_name(value)
    ))
}

fn matches_type(expected: &str, value: &Value) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|number| number.fract() == 0.0)
        }
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn check_bounds(
    object: &serde_json::Map<String, Value>,
    value: &Value,
    path: &str,
) -> Result<(), String> {
    if let Some(array) = value.as_array() {
        let len = array.len() as u64;
        if let Some(min) = object.get("minItems").and_then(Value::as_u64)
            && len < min
        {
            return Err(format!("{}: needs at least {min} items", location(path)));
        }
        if let Some(max) = object.get("maxItems").and_then(Value::as_u64)
            && len > max
        {
            return Err(format!("{}: needs at most {max} items", location(path)));
        }
    }
    if let Some(map) = value.as_object() {
        let len = map.len() as u64;
        if let Some(min) = object.get("minProperties").and_then(Value::as_u64)
            && len < min
        {
            return Err(format!(
                "{}: needs at least {min} properties",
                location(path)
            ));
        }
        if let Some(max) = object.get("maxProperties").and_then(Value::as_u64)
            && len > max
        {
            return Err(format!(
                "{}: needs at most {max} properties",
                location(path)
            ));
        }
    }
    if let Some(text) = value.as_str() {
        let len = text.chars().count() as u64;
        if let Some(min) = object.get("minLength").and_then(Value::as_u64)
            && len < min
        {
            return Err(format!(
                "{}: needs at least {min} characters",
                location(path)
            ));
        }
        if let Some(max) = object.get("maxLength").and_then(Value::as_u64)
            && len > max
        {
            return Err(format!(
                "{}: needs at most {max} characters",
                location(path)
            ));
        }
    }
    if let Some(number) = value.as_f64() {
        let below = |bound: f64, strict: bool| {
            if strict {
                number <= bound
            } else {
                number < bound
            }
        };
        if let Some(min) = object.get("minimum").and_then(Value::as_f64)
            && below(min, false)
        {
            return Err(format!("{}: must be >= {min}", location(path)));
        }
        if let Some(max) = object.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            return Err(format!("{}: must be <= {max}", location(path)));
        }
        if let Some(min) = object.get("exclusiveMinimum").and_then(Value::as_f64)
            && below(min, true)
        {
            return Err(format!("{}: must be > {min}", location(path)));
        }
        if let Some(max) = object.get("exclusiveMaximum").and_then(Value::as_f64)
            && number >= max
        {
            return Err(format!("{}: must be < {max}", location(path)));
        }
    }
    Ok(())
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    root.pointer(pointer)
}

fn child_path(path: &str, child: &str) -> String {
    format!("{path}/{child}")
}

fn location(path: &str) -> String {
    if path.is_empty() {
        "$".to_string()
    } else {
        format!("${path}")
    }
}

/// Strips one surrounding Markdown code fence, if present.
///
/// Models routinely wrap JSON in ```` ```json ```` fences even when asked for raw JSON; a fence
/// is presentation, not content, so it is removed before parsing.
pub fn extract_json_candidate(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(inner) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    if let Some((_tag, rest)) = inner.split_once('\n')
        && let Some(inner) = rest.trim_end().strip_suffix("```")
    {
        return inner.trim();
    }
    trimmed
}

/// Parses and validates the final summary text as structured output.
///
/// The whole answer (after fence stripping) is tried first; models that wrap the JSON in a
/// sentence (`here you go: {…}`) get one embedded-object/array attempt per opening bracket.
/// A value that parses as JSON but fails the schema never falls through to a nested candidate,
/// so a wrapper object cannot smuggle an inner match past `required`/`additionalProperties`.
///
/// Returns the validated JSON value, or a human-readable reason the text cannot be used. The
/// caller keeps the session alive either way: an unusable answer only loses the structured form.
pub fn parse_structured_output(text: &str, schema: &Value) -> Result<Value, String> {
    let candidate = extract_json_candidate(text);
    match serde_json::from_str::<Value>(candidate) {
        Ok(value) => return validated(value, schema),
        Err(parse_err) => {
            let mut validation_error: Option<String> = None;
            for (start, _) in candidate
                .char_indices()
                .filter(|(_, ch)| matches!(ch, '{' | '['))
            {
                let mut stream =
                    serde_json::Deserializer::from_str(&candidate[start..]).into_iter::<Value>();
                let Some(Ok(value)) = stream.next() else {
                    continue;
                };
                match validated(value, schema) {
                    Ok(value) => return Ok(value),
                    Err(reason) => validation_error.get_or_insert(reason),
                };
            }
            if let Some(reason) = validation_error {
                return Err(reason);
            }
            Err(format!("the final answer is not valid JSON ({parse_err})"))
        }
    }
}

fn validated(value: Value, schema: &Value) -> Result<Value, String> {
    validate_json(schema, &value)
        .map_err(|err| format!("the final answer does not match outputSchema: {err}"))?;
    let bytes = serde_json::to_vec(&value)
        .map_err(|err| format!("the final answer could not be measured ({err})"))?
        .len();
    if bytes > MAX_STRUCTURED_OUTPUT_BYTES {
        return Err(format!(
            "the final answer is {bytes} bytes, over the {MAX_STRUCTURED_OUTPUT_BYTES}-byte \
             structuredOutput ceiling"
        ));
    }
    Ok(value)
}

/// Parses a `git --version` line into `(major, minor, patch)`.
///
/// Vendor suffixes (`(Apple Git-145)`, `.windows.1`) are ignored.
pub fn parse_git_version(line: &str) -> Option<(u32, u32, u32)> {
    let token = line.split_whitespace().find(|token| {
        token
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_digit())
            && token.contains('.')
    })?;
    let mut parts = token.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts
        .next()
        .and_then(|part| {
            part.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .ok()
        })
        .unwrap_or(0);
    Some((major, minor, patch))
}

/// Whether `version` supports `git merge-tree --write-tree` (git 2.38+).
pub fn git_supports_merge_tree(version: (u32, u32, u32)) -> bool {
    let (major, minor, _) = version;
    major > MIN_GIT_MERGE_TREE_VERSION.0
        || (major == MIN_GIT_MERGE_TREE_VERSION.0 && minor >= MIN_GIT_MERGE_TREE_VERSION.1)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn output_schema_is_bounded_in_size_and_depth() {
        assert!(validate_output_schema(&json!({ "type": "object" })).is_ok());
        assert!(validate_output_schema(&json!([])).is_err());
        assert!(validate_output_schema(&json!("object")).is_err());

        let huge = json!({ "description": "x".repeat(MAX_OUTPUT_SCHEMA_BYTES) });
        let err = validate_output_schema(&huge).expect_err("oversized");
        assert!(err.to_string().contains("ceiling"), "{err}");

        let mut deep = json!({ "type": "string" });
        for _ in 0..MAX_OUTPUT_SCHEMA_DEPTH + 2 {
            deep = json!({ "items": deep });
        }
        let err = validate_output_schema(&deep).expect_err("too deep");
        assert!(err.to_string().contains("levels deep"), "{err}");
    }

    #[test]
    fn validator_accepts_matching_values() {
        let schema = json!({
            "type": "object",
            "required": ["files", "ok"],
            "additionalProperties": false,
            "properties": {
                "files": { "type": "array", "minItems": 1, "items": { "type": "string", "minLength": 1 } },
                "ok": { "type": "boolean" },
                "count": { "type": "integer", "minimum": 1, "maximum": 10 },
                "shape": { "enum": ["fine", "rough"] },
                "nested": {
                    "type": "object",
                    "properties": { "id": { "$ref": "#/$defs/id" } }
                }
            },
            "$defs": { "id": { "type": "string", "maxLength": 4 } }
        });
        let value = json!({
            "files": ["a.rs"],
            "ok": true,
            "count": 3,
            "shape": "fine",
            "nested": { "id": "abc" }
        });
        assert_eq!(validate_json(&schema, &value), Ok(()));
    }

    #[test]
    fn validator_reports_the_first_mismatch_with_its_location() {
        let schema = json!({
            "type": "object",
            "required": ["files"],
            "additionalProperties": false,
            "properties": {
                "files": { "type": "array", "items": { "type": "string" } },
                "ok": { "type": "boolean" }
            }
        });
        let err = validate_json(&schema, &json!({ "files": [1] })).expect_err("item type");
        assert!(err.contains("$/files/0"), "{err}");
        let err = validate_json(&schema, &json!({ "ok": true })).expect_err("required");
        assert!(err.contains("missing required property 'files'"), "{err}");
        let err = validate_json(&schema, &json!({ "files": [], "ok": 1 })).expect_err("type");
        assert!(err.contains("expected type boolean"), "{err}");
        let err = validate_json(&schema, &json!({ "files": [], "extra": 1 })).expect_err("extra");
        assert!(err.contains("unexpected property 'extra'"), "{err}");
    }

    #[test]
    fn validator_handles_combinators_and_negative_keywords() {
        let schema = json!({
            "anyOf": [
                { "type": "string", "maxLength": 3 },
                { "type": "integer" }
            ],
            "not": { "const": 7 }
        });
        assert!(validate_json(&schema, &json!("abc")).is_ok());
        assert!(validate_json(&schema, &json!(7)).is_err());
        assert!(validate_json(&schema, &json!(8)).is_ok());
        assert!(validate_json(&schema, &json!("abcd")).is_err());

        let exactly_one = json!({ "oneOf": [{ "type": "number" }, { "type": "integer" }] });
        assert!(validate_json(&exactly_one, &json!(1.5)).is_ok());
        let err = validate_json(&exactly_one, &json!(2)).expect_err("overlap");
        assert!(err.contains("oneOf"), "{err}");
    }

    #[test]
    fn structured_output_strips_fences_and_reports_bad_json() {
        let schema = json!({ "type": "object", "required": ["ok"], "properties": { "ok": { "type": "boolean" } } });
        let value =
            parse_structured_output("```json\n{\"ok\": true}\n```", &schema).expect("fenced json");
        assert_eq!(value, json!({ "ok": true }));

        // Prose around exactly one JSON value is presentation noise, not a mismatch.
        let value = parse_structured_output("here you go: {\"ok\": true} — done", &schema)
            .expect("embedded json");
        assert_eq!(value, json!({ "ok": true }));
        // A wrapper object that parses but fails the schema must not fall through to its inner
        // object: `required`/`additionalProperties` are the caller's contract.
        let err =
            parse_structured_output("{\"wrap\": {\"ok\": true}}", &schema).expect_err("wrapped");
        assert!(err.contains("outputSchema"), "{err}");

        let err = parse_structured_output("done!", &schema).expect_err("prose");
        assert!(err.contains("not valid JSON"), "{err}");
        let err = parse_structured_output("{\"ok\": \"yes\"}", &schema).expect_err("mismatch");
        assert!(err.contains("outputSchema"), "{err}");
    }

    #[test]
    fn git_versions_decide_merge_tree_support() {
        assert_eq!(
            parse_git_version("git version 2.39.3 (Apple Git-145)"),
            Some((2, 39, 3))
        );
        assert_eq!(
            parse_git_version("git version 2.38.1.windows.1"),
            Some((2, 38, 1))
        );
        assert_eq!(parse_git_version("git version 3.0"), Some((3, 0, 0)));
        assert_eq!(parse_git_version("git version unknown"), None);

        assert!(git_supports_merge_tree((2, 38, 0)));
        assert!(git_supports_merge_tree((2, 45, 1)));
        assert!(git_supports_merge_tree((3, 0, 0)));
        assert!(!git_supports_merge_tree((2, 37, 9)));
        assert!(!git_supports_merge_tree((1, 9, 0)));
    }
}
