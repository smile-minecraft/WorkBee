//! Opaque tracking tags carried from the MCP/ACP boundary into broker telemetry.
//!
//! Tags are a free-form `BTreeMap` so orchestration tools can attach their own bookkeeping
//! (issue numbers, PR ids, parent agent names) without WorkBee learning any of those vocabularies.
//! `workId` and `projectId` stay first-class fields; a tag with the same name is only promoted out
//! of the map when the caller left the first-class field empty.

use std::collections::BTreeMap;

use crate::error::CoreError;

/// Maximum number of tags accepted per task.
pub const MAX_TAGS: usize = 32;

/// Maximum accepted tag key length in characters.
pub const MAX_TAG_KEY_LEN: usize = 64;

/// Maximum accepted tag value length in characters.
pub const MAX_TAG_VALUE_LEN: usize = 256;

/// Opaque orchestration tags, ordered deterministically so telemetry bytes are stable.
pub type Tags = BTreeMap<String, String>;

/// Validates the tag map as a whole so one bad entry rejects the entire batch.
///
/// Keys must match `[A-Za-z0-9_.-]{1,64}`; values are at most 256 characters and may not carry
/// control characters, which would corrupt line-delimited telemetry.
pub fn validate_tags(tags: &Tags) -> Result<(), CoreError> {
    if tags.len() > MAX_TAGS {
        return Err(CoreError::InvalidTags(format!(
            "{} tags exceed the limit of {MAX_TAGS}",
            tags.len()
        )));
    }
    for (key, value) in tags {
        if key.is_empty()
            || key.chars().count() > MAX_TAG_KEY_LEN
            || !key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
        {
            return Err(CoreError::InvalidTags(format!(
                "key '{key}' must match [A-Za-z0-9_.-]{{1,{MAX_TAG_KEY_LEN}}}"
            )));
        }
        let value_len = value.chars().count();
        if value_len > MAX_TAG_VALUE_LEN {
            return Err(CoreError::InvalidTags(format!(
                "value of key '{key}' is {value_len} characters, exceeding the limit of {MAX_TAG_VALUE_LEN}"
            )));
        }
        if value.chars().any(char::is_control) {
            return Err(CoreError::InvalidTags(format!(
                "value of key '{key}' must not contain control characters"
            )));
        }
    }
    Ok(())
}

/// Fills empty first-class tracking ids from `tags` and reports conflicting tags.
///
/// `workId`/`projectId` remain first-class: when the caller already supplied one, that value wins
/// and the conflicting tag produces a human-readable warning instead of silently overriding it.
/// The tag map itself is never modified, so callers can still see exactly what they sent.
pub fn promote_tracking_ids(
    work_id: &mut Option<String>,
    project_id: &mut Option<String>,
    tags: &Tags,
) -> Vec<String> {
    let mut warnings = Vec::new();
    promote_id("workId", work_id, tags, &mut warnings);
    promote_id("projectId", project_id, tags, &mut warnings);
    warnings
}

fn promote_id(field: &str, target: &mut Option<String>, tags: &Tags, warnings: &mut Vec<String>) {
    let Some(raw) = tags.get(field) else {
        return;
    };
    let value = raw.trim();
    if value.is_empty() {
        return;
    }
    let current = target.as_deref().map(str::trim).unwrap_or_default();
    if current.is_empty() {
        *target = Some(value.to_string());
        return;
    }
    if current != value {
        warnings.push(format!(
            "tags.{field} '{value}' ignored because the first-class {field} is '{current}'"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> Tags {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn valid_tag_maps_pass_validation() {
        assert!(validate_tags(&Tags::new()).is_ok());
        assert!(
            validate_tags(&tags(&[
                ("workId", "W-1"),
                ("project.id", "proj_2"),
                ("nested-key_name", ""),
                ("a", &"v".repeat(MAX_TAG_VALUE_LEN)),
                (&"k".repeat(MAX_TAG_KEY_LEN), "ok"),
            ]))
            .is_ok()
        );

        let full: Tags = (0..MAX_TAGS)
            .map(|index| (format!("k{index}"), "v".to_string()))
            .collect();
        assert!(validate_tags(&full).is_ok());
    }

    #[test]
    fn too_many_tags_are_rejected() {
        let oversized: Tags = (0..=MAX_TAGS)
            .map(|index| (format!("k{index}"), "v".to_string()))
            .collect();
        let err = validate_tags(&oversized).expect_err("tag ceiling");
        assert!(err.to_string().contains("exceed the limit of 32"), "{err}");
    }

    #[test]
    fn invalid_keys_are_rejected_with_the_key_named() {
        let too_long = "k".repeat(MAX_TAG_KEY_LEN + 1);
        for key in [
            "",
            "has space",
            "slash/name",
            "colon:name",
            "tab\tkey",
            "非ascii",
            too_long.as_str(),
        ] {
            let err = validate_tags(&tags(&[(key, "v")])).expect_err("invalid key");
            assert!(err.to_string().contains(key), "{key:?}: {err}");
            assert!(err.to_string().contains("A-Za-z0-9_.-"), "{err}");
        }
    }

    #[test]
    fn invalid_values_are_rejected_with_the_key_named() {
        let cases = [
            "v".repeat(MAX_TAG_VALUE_LEN + 1),
            "line\nbreak".to_string(),
            "del\u{7f}".to_string(),
        ];
        for value in cases {
            let err = validate_tags(&tags(&[("note", value.as_str())])).expect_err("invalid value");
            assert!(err.to_string().contains("'note'"), "{err}");
        }

        assert!(validate_tags(&tags(&[("note", "multi word value")])).is_ok());
    }

    #[test]
    fn empty_first_class_ids_are_promoted_from_tags() {
        let mut work_id = None;
        let mut project_id = None;
        let warnings = promote_tracking_ids(
            &mut work_id,
            &mut project_id,
            &tags(&[("workId", "  W-42  "), ("projectId", "proj_7")]),
        );

        assert!(warnings.is_empty());
        assert_eq!(work_id.as_deref(), Some("W-42"));
        assert_eq!(project_id.as_deref(), Some("proj_7"));

        let mut blank_work_id = Some("   ".to_string());
        let mut blank_project_id = Some(String::new());
        promote_tracking_ids(
            &mut blank_work_id,
            &mut blank_project_id,
            &tags(&[("workId", "W-9"), ("projectId", "proj_9")]),
        );
        assert_eq!(blank_work_id.as_deref(), Some("W-9"));
        assert_eq!(blank_project_id.as_deref(), Some("proj_9"));
    }

    #[test]
    fn conflicting_tags_keep_the_first_class_field_and_warn() {
        let mut work_id = Some("W-first".to_string());
        let mut project_id = None;
        let tags = tags(&[("workId", "W-tag"), ("projectId", "proj_tag")]);

        let warnings = promote_tracking_ids(&mut work_id, &mut project_id, &tags);

        assert_eq!(work_id.as_deref(), Some("W-first"));
        assert_eq!(project_id.as_deref(), Some("proj_tag"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("W-tag"), "{warnings:?}");
        assert!(warnings[0].contains("W-first"), "{warnings:?}");
        assert_eq!(
            tags.get("workId").map(String::as_str),
            Some("W-tag"),
            "the caller's tag map must never be mutated"
        );
    }

    #[test]
    fn equal_values_and_blank_tags_do_not_warn() {
        let mut work_id = Some("W-1".to_string());
        let mut project_id = None;
        let warnings = promote_tracking_ids(
            &mut work_id,
            &mut project_id,
            &tags(&[("workId", "W-1"), ("projectId", "  "), ("other", "x")]),
        );

        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(work_id.as_deref(), Some("W-1"));
        assert_eq!(project_id, None);
    }

    #[test]
    fn tag_serialization_is_deterministic() {
        let ordered = tags(&[("b", "2"), ("a", "1"), ("c", "3")]);
        let serialized = serde_json::to_string(&ordered).expect("serialize tags");
        assert_eq!(serialized, r#"{"a":"1","b":"2","c":"3"}"#);
    }
}
