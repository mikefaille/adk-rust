use crate::document::SchemaDirection;
use crate::error::Result;
use crate::fields::is_conditional_branch;
use crate::keywords::{KeywordLookup, SchemaKeyword};
use crate::policy::IngestionPolicy;
use serde_json::{Map, Value};

mod sealed {
    pub trait Sealed {}
}

/// Marker trait for schema roles, sealed to prevent external implementation.
pub trait SchemaRole: sealed::Sealed + Send + Sync + 'static {
    /// The runtime direction associated with the role.
    const DIRECTION: SchemaDirection;
    /// The tag used during digest calculation.
    const DIGEST_TAG: u8;
}

/// Role for tool inputs.
#[derive(Debug)]
pub enum Input {}

/// Role for tool outputs.
#[derive(Debug)]
pub enum Output {}

impl sealed::Sealed for Input {}
impl sealed::Sealed for Output {}

impl SchemaRole for Input {
    const DIRECTION: SchemaDirection = SchemaDirection::Input;
    const DIGEST_TAG: u8 = 1;
}

impl SchemaRole for Output {
    const DIRECTION: SchemaDirection = SchemaDirection::Output;
    const DIGEST_TAG: u8 = 2;
}

/// Type alias for input schemas.
pub type InputSchema = crate::document::SchemaDocument<Input>;
/// Type alias for output schemas.
pub type OutputSchema = crate::document::SchemaDocument<Output>;

/// Whether an `allOf` branch can merge losslessly into the top-level
/// object `base`.
///
/// Conditional branches, non-object branches, and branches carrying any
/// keyword besides `properties`/`required` (merging would drop it) stay
/// in `allOf`, as do branches whose property definitions conflict with
/// the top-level ones.
fn can_merge_statically(
    item: &Value,
    item_obj: &Map<String, Value>,
    base: &Map<String, Value>,
) -> bool {
    if is_conditional_branch(item) {
        return false;
    }
    if item_obj.keys().any(|k| {
        !matches!(
            SchemaKeyword::parse(k),
            Some(SchemaKeyword::Properties | SchemaKeyword::Required)
        )
    }) {
        return false;
    }
    if let Some(item_props) =
        item_obj.get_keyword(SchemaKeyword::Properties).and_then(|p| p.as_object())
        && let Some(base_props) =
            base.get_keyword(SchemaKeyword::Properties).and_then(|p| p.as_object())
    {
        return !item_props
            .iter()
            .any(|(k, v)| base_props.get(k).is_some_and(|existing| existing != v));
    }
    true
}

impl InputSchema {
    /// Merges static `allOf` subschemas (those containing static `properties` and `required` arrays
    /// without conditional `if`/`then` rules) into the top-level object schema.
    ///
    /// This produces an ideal, flattened schema representation at compile/init time, removing
    /// redundant nesting and simplifying runtime validation for Gemini and tools.
    pub fn flatten_static_all_of(&self, policy: &IngestionPolicy) -> Result<Self> {
        let reuse_or_reingest = || {
            if self.satisfies_policy(policy) {
                Ok(self.clone())
            } else {
                Self::from_value(self.as_value().clone(), policy)
            }
        };

        let Some(base_obj) = self.as_value().as_object() else {
            return reuse_or_reingest();
        };
        let Some(all_of_ref) =
            base_obj.get_keyword(SchemaKeyword::AllOf).and_then(|v| v.as_array())
        else {
            return reuse_or_reingest();
        };
        let has_mergeable = all_of_ref.iter().any(|item| {
            item.as_object().is_some_and(|item_obj| can_merge_statically(item, item_obj, base_obj))
        });
        if !has_mergeable {
            return reuse_or_reingest();
        }

        let mut val = self.as_value().clone();
        let Some(obj) = val.as_object_mut() else {
            return reuse_or_reingest();
        };

        let Some(all_of_val) =
            obj.get_keyword(SchemaKeyword::AllOf).and_then(|v| v.as_array()).cloned()
        else {
            return reuse_or_reingest();
        };

        let mut remaining_all_of = Vec::new();

        for item in all_of_val {
            // Merge the branch losslessly, or preserve it in `allOf`.
            match item.as_object() {
                Some(item_obj) if can_merge_statically(&item, item_obj, obj) => {
                    if let Some(item_props) =
                        item_obj.get_keyword(SchemaKeyword::Properties).and_then(|p| p.as_object())
                    {
                        let base_props = obj
                            .entry(SchemaKeyword::Properties.as_str())
                            .or_insert_with(|| serde_json::json!({}))
                            .as_object_mut();
                        if let Some(base_map) = base_props {
                            for (k, v) in item_props {
                                base_map.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                    }

                    if let Some(item_req) =
                        item_obj.get_keyword(SchemaKeyword::Required).and_then(|r| r.as_array())
                    {
                        let base_req = obj
                            .entry(SchemaKeyword::Required.as_str())
                            .or_insert_with(|| serde_json::json!([]))
                            .as_array_mut();
                        if let Some(base_arr) = base_req {
                            for r_val in item_req {
                                if !base_arr.contains(r_val) {
                                    base_arr.push(r_val.clone());
                                }
                            }
                        }
                    }
                }
                _ => remaining_all_of.push(item),
            }
        }

        if remaining_all_of.is_empty() {
            obj.remove(SchemaKeyword::AllOf.as_str());
        } else {
            obj.insert(
                SchemaKeyword::AllOf.as_str().to_string(),
                serde_json::Value::Array(remaining_all_of),
            );
        }

        Self::from_value(val, policy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flatten_static_all_of_preserves_non_mergeable_and_conflicting_branches() {
        let policy = IngestionPolicy::default();
        let raw = serde_json::json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" }
            },
            "allOf": [
                {
                    "properties": {
                        "name": { "type": "integer" } // Conflicting definition
                    }
                },
                {
                    "properties": {
                        "tag": { "type": "string" }
                    },
                    "additionalProperties": false // Extra constraint
                }
            ]
        });

        let schema = InputSchema::from_value(raw, &policy).expect("valid schema");
        let flattened = schema.flatten_static_all_of(&policy).expect("flatten succeeds");
        let val = flattened.as_value();

        let remaining = val.get("allOf").and_then(|a| a.as_array()).expect("allOf preserved");
        assert_eq!(remaining.len(), 2, "both non-mergeable allOf branches must remain");
    }

    #[test]
    fn test_flatten_static_all_of_preserves_branches_with_type_or_annotations() {
        let policy = IngestionPolicy::default();
        let raw = serde_json::json!({
            "type": "object",
            "allOf": [
                { "type": "string" },
                {
                    "properties": { "age": { "type": "integer" } },
                    "description": "Person age block"
                }
            ]
        });

        let schema = InputSchema::from_value(raw, &policy).expect("valid schema");
        let flattened = schema.flatten_static_all_of(&policy).expect("flatten succeeds");
        let val = flattened.as_value();

        let remaining = val.get("allOf").and_then(|a| a.as_array()).expect("allOf preserved");
        assert_eq!(
            remaining.len(),
            2,
            "branches containing type or description must be preserved in allOf"
        );
    }

    /// A conditional branch states an obligation that depends on a value,
    /// so flattening must leave it in `allOf` even when a sibling branch
    /// merges statically.
    #[test]
    fn test_flatten_static_all_of_preserves_conditional_branches() {
        let policy = IngestionPolicy::default();
        let raw = serde_json::json!({
            "type": "object",
            "properties": { "name": { "type": "string" } },
            "allOf": [
                {
                    "if": { "properties": { "kind": { "const": "order" } } },
                    "then": { "required": ["caller_name"] }
                },
                { "properties": { "age": { "type": "integer" } } }
            ]
        });

        let schema = InputSchema::from_value(raw, &policy).expect("valid schema");
        let flattened = schema.flatten_static_all_of(&policy).expect("flatten succeeds");
        let val = flattened.as_value();

        let remaining = val.get("allOf").and_then(|a| a.as_array()).expect("allOf preserved");
        assert_eq!(remaining.len(), 1, "conditional branch must remain: {val}");
        assert!(remaining[0].get("if").is_some(), "conditional branch altered: {val}");
        let properties = val.get("properties").and_then(|p| p.as_object()).expect("properties");
        assert!(properties.contains_key("age"), "mergeable sibling was not merged: {val}");
        assert!(properties.contains_key("name"), "base property lost: {val}");
    }

    #[test]
    fn test_flatten_static_all_of_noop_reuses_arc_and_enforces_stricter_policy() {
        let policy = IngestionPolicy::default();
        let raw = serde_json::json!({
            "type": "object",
            "allOf": [{ "type": "string" }]
        });
        let schema = InputSchema::from_value(raw, &policy).expect("valid schema");
        let flattened = schema.flatten_static_all_of(&policy).expect("noop flatten succeeds");
        assert_eq!(flattened.digest(), schema.digest());

        let strict = IngestionPolicy { max_nodes: 1, ..IngestionPolicy::default() };
        let err = schema
            .flatten_static_all_of(&strict)
            .expect_err("noop flatten must not bypass stricter policy");
        assert!(matches!(err, crate::SchemaError::LimitExceeded { .. }), "unexpected: {err:?}");
    }
}
