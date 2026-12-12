use crate::document::SchemaDocument;
use crate::pointer::child;
use crate::role::SchemaRole;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// One property a schema declares.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FieldEntry {
    /// Property key, unescaped.
    pub name: String,
    /// RFC 6901 pointer to this property's definition.
    pub pointer: String,
    /// Declared types, exactly as written.
    ///
    /// A union stays a union: `["string", "null"]` is reported as two entries,
    /// not collapsed into a nullability flag, because the collapse cannot be
    /// reversed and `anyOf` expresses the same thing differently.
    pub types: Vec<String>,
    /// Whether an unconditional `required` names this property.
    ///
    /// Conditional requirements are never counted here — see
    /// [`SchemaDocument::fields`].
    pub required: bool,
    /// Allowed values from `enum`, exactly as written.
    pub enum_values: Option<Vec<Value>>,
    /// Fixed value from `const`, if declared.
    pub const_value: Option<Value>,
    /// `description` annotation, if declared as a string.
    pub description: Option<String>,
    /// `format` annotation (for example `"date-time"` or `"email"`), if
    /// declared.
    pub format: Option<String>,
    /// `pattern` regex constraint, if declared.
    pub pattern: Option<String>,
    /// Vendor `x-` keywords, uninterpreted.
    pub extensions: Map<String, Value>,
}

impl FieldEntry {
    /// Whether `"null"` appears in [`Self::types`].
    pub fn is_nullable(&self) -> bool {
        self.types.iter().any(|ty| ty == "null")
    }

    /// Declared types excluding `"null"`.
    pub fn non_null_types(&self) -> impl Iterator<Item = &str> {
        self.types.iter().map(String::as_str).filter(|ty| *ty != "null")
    }

    /// Returns all `enum` entries as `&str` when `enum_values` is
    /// present and every entry is a JSON string.
    pub fn string_enum_values(&self) -> Option<Vec<&str>> {
        let values = self.enum_values.as_ref()?;
        values.iter().map(Value::as_str).collect()
    }
}

impl<R: SchemaRole> SchemaDocument<R> {
    /// A flat inventory of the properties this schema declares.
    ///
    /// For consumers with no typed model of their own — dynamic UIs, logging,
    /// generic policy engines — that would otherwise walk the schema tree by
    /// hand. A consumer that already has typed domain objects should read those
    /// instead of recovering facts from a projection.
    ///
    /// Merges unconditional `allOf` branches at any depth — a branch may hold
    /// another `allOf`, and a property declared two layers down is still
    /// declared.
    ///
    /// **Conditional branches are left alone, at every depth.** An `allOf`
    /// entry carrying `if`, `then`, or `else` states an obligation that depends
    /// on a value, and promoting its `required` keys here would report them as
    /// unconditionally required — false for every instance that fails the
    /// condition. Burying such a branch inside another does not change that.
    /// Use [`SchemaDocument::outstanding`] for conditional requirements.
    ///
    /// `anyOf` and `oneOf` are not merged either: they state a choice, so no
    /// single branch's properties are unconditionally declared.
    ///
    /// # Examples
    ///
    /// ```
    /// # use adk_schema::{IngestionPolicy, InputSchema, SchemaError};
    /// let schema = InputSchema::from_value(
    ///     serde_json::json!({
    ///         "properties": { "name": { "type": ["string", "null"] } },
    ///         "required": ["name"]
    ///     }),
    ///     &IngestionPolicy::default(),
    /// )?;
    ///
    /// let fields = schema.fields();
    ///
    /// assert_eq!(fields[0].name, "name");
    /// assert_eq!(fields[0].types, ["string", "null"]);
    /// assert!(fields[0].required);
    /// # Ok::<(), SchemaError>(())
    /// ```
    pub fn fields(&self) -> Vec<FieldEntry> {
        let mut collected: BTreeMap<String, FieldEntry> = BTreeMap::new();
        let mut required_names: BTreeSet<String> = BTreeSet::new();
        collect_from(self.as_value(), "", &mut collected, &mut required_names);
        // Second pass: `required` may be stated before the property is
        // declared (an `allOf` branch constraining a sibling's field
        // would otherwise drop silently).
        for entry in collected.values_mut() {
            if required_names.contains(&entry.name) {
                entry.required = true;
            }
        }
        collected.into_values().collect()
    }

    /// Looks up one declared property by unescaped name.
    pub fn field(&self, name: &str) -> Option<FieldEntry> {
        self.fields().into_iter().find(|entry| entry.name == name)
    }

    /// Deterministic set of all unconditionally declared property names.
    pub fn field_names(&self) -> BTreeSet<String> {
        self.fields().into_iter().map(|entry| entry.name).collect()
    }

    /// Returns a new JSON object containing only keys declared in
    /// [`Self::fields`], preserving values and discarding undeclared keys.
    pub fn retain_declared_properties(&self, mut input: Map<String, Value>) -> Map<String, Value> {
        let declared = self.field_names();
        input.retain(|key, _| declared.contains(key));
        input
    }
}

/// Collects `node`'s own properties, then descends through its unconditional
/// `allOf` branches.
///
/// Recursive because `allOf` nests: a branch may hold another `allOf`, and a
/// single-level scan reports a property declared two layers down as absent. The
/// conditional test is applied at every depth, not just the first, so burying a
/// conditional branch does not smuggle its fields into the flat view.
fn collect_from(
    node: &Value,
    prefix: &str,
    out: &mut BTreeMap<String, FieldEntry>,
    required_names: &mut BTreeSet<String>,
) {
    collect_properties(node, prefix, out, required_names);

    for (index, branch) in
        node.get("allOf").and_then(Value::as_array).into_iter().flatten().enumerate()
    {
        if is_conditional_branch(branch) {
            continue;
        }
        collect_from(branch, &format!("{prefix}/allOf/{index}"), out, required_names);
    }
}

/// Whether an `allOf` branch states a conditional obligation rather than a
/// plain intersection.
pub(crate) fn is_conditional_branch(branch: &Value) -> bool {
    ["if", "then", "else"].iter().any(|keyword| branch.get(*keyword).is_some())
}

fn collect_properties(
    schema: &Value,
    prefix: &str,
    out: &mut BTreeMap<String, FieldEntry>,
    required_names: &mut BTreeSet<String>,
) {
    // Recorded for the second pass in `fields()`: a branch may state
    // `required` before (or without) redeclaring the property.
    required_names.extend(
        schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string),
    );

    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };

    let properties_pointer = child(prefix, "properties");

    for (name, definition) in properties {
        let is_required = required_names.contains(name);
        out.entry(name.clone())
            .and_modify(|existing| merge_definition(existing, definition))
            .or_insert_with(|| FieldEntry {
                pointer: child(&properties_pointer, name),
                name: name.clone(),
                types: declared_types(definition),
                required: is_required,
                enum_values: declared_enum_values(definition),
                const_value: definition.get("const").cloned(),
                description: declared_string(definition, "description"),
                format: declared_string(definition, "format"),
                pattern: declared_string(definition, "pattern"),
                extensions: vendor_extensions(definition),
            });
    }
}

/// Merges a later `allOf` refinement of an already-declared property:
/// types union in declaration order, scalar metadata overwrites when
/// present, vendor extensions merge per key.
fn merge_definition(existing: &mut FieldEntry, definition: &Value) {
    for ty in declared_types(definition) {
        if !existing.types.contains(&ty) {
            existing.types.push(ty);
        }
    }
    if let Some(values) = declared_enum_values(definition) {
        existing.enum_values = Some(values);
    }
    if let Some(value) = definition.get("const") {
        existing.const_value = Some(value.clone());
    }
    if let Some(description) = declared_string(definition, "description") {
        existing.description = Some(description);
    }
    if let Some(format) = declared_string(definition, "format") {
        existing.format = Some(format);
    }
    if let Some(pattern) = declared_string(definition, "pattern") {
        existing.pattern = Some(pattern);
    }
    existing.extensions.extend(vendor_extensions(definition));
}

fn declared_enum_values(definition: &Value) -> Option<Vec<Value>> {
    definition.get("enum").and_then(Value::as_array).map(|values| values.to_vec())
}

fn declared_string(definition: &Value, keyword: &str) -> Option<String> {
    definition.get(keyword).and_then(Value::as_str).map(str::to_string)
}

/// `type` is a string or an array of strings; both are reported as written.
fn declared_types(definition: &Value) -> Vec<String> {
    match definition.get("type") {
        Some(Value::String(single)) => vec![single.clone()],
        Some(Value::Array(many)) => {
            many.iter().filter_map(Value::as_str).map(str::to_string).collect()
        }
        _ => Vec::new(),
    }
}

fn vendor_extensions(definition: &Value) -> Map<String, Value> {
    definition
        .as_object()
        .map(|object| {
            object
                .iter()
                .filter(|(key, _)| key.starts_with("x-"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use crate::{IngestionPolicy, InputSchema};
    use serde_json::{Value, json};

    fn schema(value: Value) -> InputSchema {
        InputSchema::from_value(value, &IngestionPolicy::default()).expect("fixture ingests")
    }

    mod fields {
        use super::*;

        #[test]
        fn reports_a_declared_property() {
            let fields = schema(json!({ "properties": { "name": { "type": "string" } } })).fields();

            assert_eq!(fields[0].name, "name");
        }

        #[test]
        fn marks_an_unconditionally_required_property() {
            let fields = schema(json!({
                "properties": { "name": {} },
                "required": ["name"]
            }))
            .fields();

            assert!(fields[0].required);
        }

        /// A union stays a union: collapsing it to a nullability flag cannot be
        /// reversed.
        #[test]
        fn preserves_a_type_union_as_written() {
            let fields =
                schema(json!({ "properties": { "n": { "type": ["string", "null"] } } })).fields();

            assert_eq!(fields[0].types, ["string", "null"]);
        }

        #[test]
        fn passes_vendor_extensions_through_uninterpreted() {
            let fields = schema(json!({
                "properties": { "n": { "x-caller-confirmation": "required" } }
            }))
            .fields();

            assert_eq!(fields[0].extensions["x-caller-confirmation"], "required");
        }

        /// The name is unescaped while the pointer is escaped — pointer syntax
        /// must not leak into a field name.
        #[test]
        fn reports_an_unescaped_name_for_a_property_containing_a_separator() {
            let fields = schema(json!({ "properties": { "a/b": {} } })).fields();

            assert_eq!(fields[0].name, "a/b");
        }

        #[test]
        fn reports_an_escaped_pointer_for_a_property_containing_a_separator() {
            let fields = schema(json!({ "properties": { "a/b": {} } })).fields();

            assert_eq!(fields[0].pointer, "/properties/a~1b");
        }
    }

    mod all_of {
        use super::*;

        #[test]
        fn merges_an_unconditional_branch() {
            let fields = schema(json!({
                "properties": { "a": {} },
                "allOf": [{ "properties": { "b": {} } }]
            }))
            .fields();

            let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["a", "b"]);
        }

        #[test]
        fn honours_a_requirement_stated_in_an_unconditional_branch() {
            let fields = schema(json!({
                "properties": { "a": {} },
                "allOf": [{ "required": ["a"] }]
            }))
            .fields();

            assert!(fields[0].required);
        }

        /// `allOf` nests, and a single-level scan reports a property declared
        /// two layers down as absent.
        #[test]
        fn merges_a_branch_nested_inside_another_branch() {
            let fields = schema(json!({
                "allOf": [{ "allOf": [{ "properties": { "deep": {} } }] }]
            }))
            .fields();

            let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["deep"]);
        }

        #[test]
        fn honours_a_requirement_stated_in_a_nested_branch() {
            let fields = schema(json!({
                "properties": { "a": {} },
                "allOf": [{ "allOf": [{ "required": ["a"] }] }]
            }))
            .fields();

            assert!(fields[0].required);
        }

        /// The pointer records the path actually walked, so a nested branch is
        /// addressable rather than collapsed onto the outer one.
        #[test]
        fn reports_the_full_path_to_a_nested_branch() {
            let fields = schema(json!({
                "allOf": [{ "allOf": [{ "properties": { "deep": {} } }] }]
            }))
            .fields();

            assert_eq!(fields[0].pointer, "/allOf/0/allOf/0/properties/deep");
        }

        /// Burying a conditional must not smuggle its fields in: the test is
        /// applied at every depth, not just the first.
        #[test]
        fn does_not_merge_a_conditional_branch_found_while_nested() {
            let fields = schema(json!({
                "properties": { "a": {} },
                "allOf": [{ "allOf": [{
                    "if": { "properties": { "a": { "const": 1 } } },
                    "then": { "properties": { "conditional_only": {} } }
                }] }]
            }))
            .fields();

            let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["a"]);
        }

        /// The rule this primitive exists to respect. Promoting a conditional
        /// `then.required` would report `caller_name` as unconditionally
        /// required — false for every request that is not an order, and the
        /// exact bug `outstanding()` was built to fix.
        #[test]
        fn does_not_promote_a_conditional_requirement() {
            let fields = schema(json!({
                "properties": { "request_kind": {}, "caller_name": {} },
                "allOf": [{
                    "if": { "properties": { "request_kind": { "const": "order" } } },
                    "then": { "required": ["caller_name"] }
                }]
            }))
            .fields();

            let caller_name = fields.iter().find(|f| f.name == "caller_name").expect("declared");
            assert!(
                !caller_name.required,
                "a conditional obligation was reported as unconditional: {caller_name:?}",
            );
        }

        /// A conditional branch may also declare properties; those are not
        /// merged, so the flat view never gains a field that only exists under
        /// a condition.
        #[test]
        fn does_not_merge_properties_from_a_conditional_branch() {
            let fields = schema(json!({
                "properties": { "a": {} },
                "allOf": [{
                    "if": { "properties": { "a": { "const": 1 } } },
                    "then": { "properties": { "conditional_only": {} } }
                }]
            }))
            .fields();

            let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["a"]);
        }
    }
    /// Regressions: order-independent `required`, `allOf`
    /// refinement merging, and the projection helpers.
    mod refinements {
        use super::*;

        #[test]
        fn required_stated_before_declaration_is_honoured() {
            let fields = schema(json!({
                "allOf": [
                    { "required": ["a"] },
                    { "properties": { "a": { "type": "string" } } }
                ]
            }))
            .fields();

            assert_eq!(fields.len(), 1);
            assert!(fields[0].required, "late-declared required dropped: {fields:?}");
        }

        #[test]
        fn later_branch_refinements_merge_into_entry() {
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "string" } } },
                    { "properties": { "a": { "enum": ["x", "y"], "description": "Aye" } } }
                ]
            }))
            .fields();

            assert_eq!(fields[0].types, ["string"]);
            assert_eq!(
                fields[0].enum_values,
                Some(vec![serde_json::json!("x"), serde_json::json!("y")])
            );
            assert_eq!(fields[0].description.as_deref(), Some("Aye"));
        }

        #[test]
        fn field_lookup_names_and_retain_declared() {
            let doc = schema(json!({
                "properties": { "a": {}, "b": {} },
                "required": ["a"]
            }));

            let a = doc.field("a").expect("declared field resolves");
            assert!(a.required);
            assert!(doc.field("nope").is_none());
            assert_eq!(doc.field_names(), ["a".to_string(), "b".to_string()].into_iter().collect());

            let mut input =
                serde_json::json!({ "a": 1, "undeclared": 2 }).as_object().unwrap().clone();
            let retained = doc.retain_declared_properties(input.clone());
            assert!(retained.contains_key("a") && !retained.contains_key("undeclared"));
            input.clear();
        }

        #[test]
        fn nullable_and_string_enum_accessors() {
            let fields = schema(json!({
                "properties": {
                    "n": { "type": ["string", "null"], "enum": ["x", "y"] }
                }
            }))
            .fields();

            assert!(fields[0].is_nullable());
            assert_eq!(fields[0].non_null_types().collect::<Vec<_>>(), ["string"]);
            assert_eq!(fields[0].string_enum_values(), Some(vec!["x", "y"]));
        }
    }
}
