use crate::document::SchemaDocument;
use crate::keywords::{JsonSchemaType, KeywordLookup, SchemaKeyword, is_vendor_extension};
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
    /// `minLength` string-length floor, if declared.
    pub min_length: Option<u64>,
    /// `maxLength` string-length ceiling, if declared.
    pub max_length: Option<u64>,
    /// `minimum` numeric floor, if declared.
    pub minimum: Option<serde_json::Number>,
    /// `maximum` numeric ceiling, if declared.
    pub maximum: Option<serde_json::Number>,
    /// Vendor `x-` keywords, uninterpreted.
    pub extensions: Map<String, Value>,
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
        let mut collected: BTreeMap<String, CollectedField> = BTreeMap::new();
        let mut required_names: BTreeSet<String> = BTreeSet::new();
        collect_from(self.as_value(), "", &mut collected, &mut required_names);
        // Second pass: `required` may be stated before the property is
        // declared (an `allOf` branch constraining a sibling's field
        // would otherwise drop silently).
        for collected_field in collected.values_mut() {
            if required_names.contains(&collected_field.entry.name) {
                collected_field.entry.required = true;
            }
        }
        collected.into_values().map(|field| field.entry).collect()
    }
}

/// Collects `node`'s own properties, then descends through its unconditional
/// `allOf` branches.
///
/// Recursive because `allOf` nests: a branch may hold another `allOf`, and a
/// single-level scan reports a property declared two layers down as absent. The
/// conditional test is applied at every depth, not just the first, so burying a
/// conditional branch does not smuggle its fields into the flat view.
/// Accumulation state for one property across `allOf` branches:
/// distinguishes "no type declared yet" from an empty type
/// intersection, and a settled `const` from a conflicted one.
struct CollectedField {
    entry: FieldEntry,
    has_type_constraint: bool,
    const_conflict: bool,
}

fn collect_from(
    node: &Value,
    prefix: &str,
    out: &mut BTreeMap<String, CollectedField>,
    required_names: &mut BTreeSet<String>,
) {
    collect_properties(node, prefix, out, required_names);

    for (index, branch) in all_of_branches(node).enumerate() {
        if is_conditional_branch(branch) {
            continue;
        }
        collect_from(
            branch,
            &format!("{prefix}/{}/{index}", SchemaKeyword::AllOf.as_str()),
            out,
            required_names,
        );
    }
}

/// Whether an `allOf` branch states a conditional obligation rather than a
/// plain intersection.
pub(crate) fn is_conditional_branch(branch: &Value) -> bool {
    [SchemaKeyword::If, SchemaKeyword::Then, SchemaKeyword::Else]
        .iter()
        .any(|keyword| branch.get_keyword(*keyword).is_some())
}

/// Names listed in `node`'s `required`, in order; empty when `required`
/// is absent or not an array of strings.
pub(crate) fn required_keys(node: &Value) -> Vec<&str> {
    node.get_keyword(SchemaKeyword::Required)
        .and_then(Value::as_array)
        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// String members of an array value, in order; empty for a non-array.
pub(crate) fn array_strings(value: &Value) -> impl Iterator<Item = String> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string)
}

/// The `allOf` branches of `node`; empty when `allOf` is absent or not an
/// array.
pub(crate) fn all_of_branches(node: &Value) -> impl Iterator<Item = &Value> {
    node.get_keyword(SchemaKeyword::AllOf)
        .and_then(Value::as_array)
        .map(|branches| branches.iter())
        .into_iter()
        .flatten()
}

/// The facets declared by one property definition, extracted once so the
/// initial entry and later `allOf` refinements read the same values.
struct DeclaredField {
    types: Vec<String>,
    enum_values: Option<Vec<Value>>,
    const_value: Option<Value>,
    description: Option<String>,
    format: Option<String>,
    min_length: Option<u64>,
    max_length: Option<u64>,
    minimum: Option<serde_json::Number>,
    maximum: Option<serde_json::Number>,
    extensions: Map<String, Value>,
}

fn declared_field(definition: &Value) -> DeclaredField {
    DeclaredField {
        types: declared_types(definition),
        enum_values: declared_enum_values(definition),
        const_value: definition.get_keyword(SchemaKeyword::Const).cloned(),
        description: declared_string(definition, SchemaKeyword::Description),
        format: declared_string(definition, SchemaKeyword::Format),
        min_length: declared_length(definition, SchemaKeyword::MinLength),
        max_length: declared_length(definition, SchemaKeyword::MaxLength),
        minimum: declared_number(definition, SchemaKeyword::Minimum),
        maximum: declared_number(definition, SchemaKeyword::Maximum),
        extensions: vendor_extensions(definition),
    }
}

impl DeclaredField {
    fn into_entry(self, name: String, pointer: String, required: bool) -> FieldEntry {
        FieldEntry {
            name,
            pointer,
            required,
            types: self.types,
            enum_values: self.enum_values,
            const_value: self.const_value,
            description: self.description,
            format: self.format,
            min_length: self.min_length,
            max_length: self.max_length,
            minimum: self.minimum,
            maximum: self.maximum,
            extensions: self.extensions,
        }
    }
}

fn collect_properties(
    schema: &Value,
    prefix: &str,
    out: &mut BTreeMap<String, CollectedField>,
    required_names: &mut BTreeSet<String>,
) {
    // Recorded for the second pass in `fields()`: a branch may state
    // `required` before (or without) redeclaring the property.
    required_names.extend(required_keys(schema).into_iter().map(str::to_string));

    let Some(properties) = schema.get_keyword(SchemaKeyword::Properties).and_then(Value::as_object)
    else {
        return;
    };

    let properties_pointer = child(prefix, SchemaKeyword::Properties.as_str());

    for (name, definition) in properties {
        let is_required = required_names.contains(name);
        out.entry(name.clone())
            .and_modify(|existing| merge_definition(existing, definition))
            .or_insert_with(|| {
                let declared = declared_field(definition);
                CollectedField {
                    has_type_constraint: !declared.types.is_empty(),
                    const_conflict: false,
                    entry: declared.into_entry(
                        name.clone(),
                        child(&properties_pointer, name),
                        is_required,
                    ),
                }
            });
    }
}

/// Merges a later `allOf` refinement of an already-declared property
/// under intersection semantics: declared types and enum values
/// intersect (never union -- `allOf` narrows; `"integer"` is a subset
/// of `"number"`), conflicting `const` declarations collapse the
/// value set to empty, numeric bounds tighten (`minimum` keeps the
/// larger, `maximum` the smaller), length bounds tighten
/// (`minLength` max, `maxLength` min), annotations overwrite, and
/// vendor extensions merge per key.
fn merge_definition(existing: &mut CollectedField, definition: &Value) {
    let declared = declared_field(definition);
    let entry = &mut existing.entry;
    if !declared.types.is_empty() {
        if !existing.has_type_constraint {
            entry.types = declared.types;
            existing.has_type_constraint = true;
        } else {
            intersect_types(&mut entry.types, &declared.types);
        }
    }
    if let Some(values) = declared.enum_values {
        match &mut entry.enum_values {
            Some(existing_values) => {
                existing_values.retain(|value| {
                    values.iter().any(|candidate| json_schema_eq(value, candidate))
                });
            }
            None => entry.enum_values = Some(values),
        }
    }
    if !existing.const_conflict
        && let Some(value) = &declared.const_value
    {
        match &entry.const_value {
            None => entry.const_value = Some(value.clone()),
            // Conflicting `const`s across unconditional branches make
            // the intersection unsatisfiable: represent that as an
            // empty value set rather than silently keeping one side.
            Some(current) if !json_schema_eq(current, value) => {
                existing.const_conflict = true;
                entry.const_value = None;
                entry.enum_values = Some(Vec::new());
            }
            Some(_) => {}
        }
    }
    if let Some(minimum) = declared.minimum {
        entry.minimum = Some(match &entry.minimum {
            Some(current) => tighter_bound(current, &minimum, true),
            None => minimum,
        });
    }
    if let Some(maximum) = declared.maximum {
        entry.maximum = Some(match &entry.maximum {
            Some(current) => tighter_bound(current, &maximum, false),
            None => maximum,
        });
    }
    if let Some(description) = declared.description {
        entry.description = Some(description);
    }
    if let Some(format) = declared.format {
        entry.format = Some(format);
    }
    if let Some(min_length) = declared.min_length {
        entry.min_length =
            Some(entry.min_length.map_or(min_length, |current| current.max(min_length)));
    }
    if let Some(max_length) = declared.max_length {
        entry.max_length =
            Some(entry.max_length.map_or(max_length, |current| current.min(max_length)));
    }
    entry.extensions.extend(declared.extensions);
}

/// Type-set intersection under Draft 2020-12 subset semantics:
/// `"integer"` is a subset of `"number"`, so `["number"] ∩ ["integer"]`
/// is `["integer"]` in either order. Unknown type names survive only on
/// an exact match on both sides, so they stay verbatim in
/// [`FieldEntry::types`].
fn intersect_types(existing: &mut Vec<String>, refined: &[String]) {
    let existing_has_number =
        existing.iter().any(|ty| JsonSchemaType::parse(ty) == Some(JsonSchemaType::Number));
    let refined_has_integer =
        refined.iter().any(|ty| JsonSchemaType::parse(ty) == Some(JsonSchemaType::Integer));

    // Exact string matches keep unknown type names verbatim; parsed types
    // additionally keep a narrower type (`"integer"`) against a wider one
    // (`"number"`) via the shared subset relation.
    existing.retain(|ty| {
        let current = JsonSchemaType::parse(ty);
        refined.iter().any(|candidate| {
            ty == candidate
                || matches!(
                    (current, JsonSchemaType::parse(candidate)),
                    (Some(current), Some(other)) if current.is_subset_of(other)
                )
        })
    });
    if existing_has_number
        && refined_has_integer
        && !existing.iter().any(|ty| ty == JsonSchemaType::Integer.as_str())
    {
        existing.push(JsonSchemaType::Integer.as_str().to_string());
    }
}

fn declared_number(definition: &Value, keyword: SchemaKeyword) -> Option<serde_json::Number> {
    definition.get_keyword(keyword).and_then(Value::as_number).cloned()
}

/// The tighter of two numeric bounds (`minimum` keeps the larger,
/// `maximum` keeps the smaller) under `f64` comparison.
fn tighter_bound(
    current: &serde_json::Number,
    candidate: &serde_json::Number,
    keep_larger: bool,
) -> serde_json::Number {
    match (current.as_f64(), candidate.as_f64()) {
        (Some(a), Some(b)) => {
            if (keep_larger && b > a) || (!keep_larger && b < a) {
                candidate.clone()
            } else {
                current.clone()
            }
        }
        _ => current.clone(),
    }
}

fn declared_length(definition: &Value, keyword: SchemaKeyword) -> Option<u64> {
    definition.get_keyword(keyword).and_then(Value::as_u64)
}

/// Draft 2020-12 equality: `1` and `1.0` are equal, `-0.0 == 0`, and
/// containers compare element-wise under the same numeric rule.
pub(crate) fn json_schema_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => json_numbers_eq(a, b),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| json_schema_eq(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.get(key).is_some_and(|other| json_schema_eq(value, other))
                })
        }
        _ => left == right,
    }
}

fn number_as_i128(number: &serde_json::Number) -> Option<i128> {
    number.as_i64().map(i128::from).or_else(|| number.as_u64().map(i128::from))
}

fn int_eq_f64(int: i128, float: f64) -> bool {
    if !float.is_finite() || float.fract() != 0.0 {
        return false;
    }
    // Every finite integral f64 in [-2^63, 2^64) converts losslessly to i128.
    const MIN_I64_F64: f64 = -9_223_372_036_854_775_808.0; // -2^63 (exact)
    const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0; // 2^64 (exact)
    if !(MIN_I64_F64..TWO_POW_64).contains(&float) {
        return false;
    }
    int == float as i128
}

fn json_numbers_eq(left: &serde_json::Number, right: &serde_json::Number) -> bool {
    match (number_as_i128(left), number_as_i128(right)) {
        (Some(a), Some(b)) => a == b,
        (Some(a), None) => right.as_f64().is_some_and(|f| int_eq_f64(a, f)),
        (None, Some(b)) => left.as_f64().is_some_and(|f| int_eq_f64(b, f)),
        (None, None) => match (left.as_f64(), right.as_f64()) {
            (Some(a), Some(b)) => a == b,
            _ => left == right,
        },
    }
}

fn declared_enum_values(definition: &Value) -> Option<Vec<Value>> {
    definition
        .get_keyword(SchemaKeyword::Enum)
        .and_then(Value::as_array)
        .map(|values| values.to_vec())
}

fn declared_string(definition: &Value, keyword: SchemaKeyword) -> Option<String> {
    definition.get_keyword(keyword).and_then(Value::as_str).map(str::to_string)
}

/// `type` is a string or an array of strings; both are reported as written.
fn declared_types(definition: &Value) -> Vec<String> {
    match definition.get_keyword(SchemaKeyword::Type) {
        Some(Value::String(single)) => vec![single.clone()],
        Some(array) => array_strings(array).collect(),
        None => Vec::new(),
    }
}

fn vendor_extensions(definition: &Value) -> Map<String, Value> {
    definition
        .as_object()
        .map(|object| {
            object
                .iter()
                .filter(|(key, _)| is_vendor_extension(key))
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
    /// intersection semantics, and length-bound metadata.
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
        fn allof_type_and_enum_refinements_intersect() {
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": ["string", "null"], "enum": ["x", "y"] } } },
                    { "properties": { "a": { "type": "string", "enum": ["y", "z"] } } }
                ]
            }))
            .fields();

            assert_eq!(fields[0].types, ["string"], "intersection must drop null");
            assert_eq!(
                fields[0].enum_values,
                Some(vec![serde_json::json!("y")]),
                "enum intersection keeps only shared values"
            );
        }

        #[test]
        fn numeric_bounds_merge_and_tighten() {
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "number", "minimum": 1.5, "maximum": 10 } } },
                    { "properties": { "a": { "minimum": 3, "maximum": 8 } } }
                ]
            }))
            .fields();

            assert_eq!(fields[0].minimum, Some(serde_json::Number::from(3)));
            assert_eq!(fields[0].maximum, Some(serde_json::Number::from(8)));
        }

        #[test]
        fn conflicting_consts_intersect_to_empty() {
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "const": "x" } } },
                    { "properties": { "a": { "const": "y" } } }
                ]
            }))
            .fields();

            assert_eq!(fields[0].const_value, None);
            assert_eq!(fields[0].enum_values, Some(Vec::new()));
        }

        #[test]
        fn three_branch_disjoint_types_stay_empty() {
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "string" } } },
                    { "properties": { "a": { "type": "integer" } } },
                    { "properties": { "a": { "type": "boolean" } } }
                ]
            }))
            .fields();

            assert_eq!(
                fields[0].types,
                Vec::<String>::new(),
                "empty intersection must not resurrect on a third branch"
            );
        }

        #[test]
        fn three_branch_conflicting_consts_stay_conflicted() {
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "const": "x" } } },
                    { "properties": { "a": { "const": "y" } } },
                    { "properties": { "a": { "const": "z" } } }
                ]
            }))
            .fields();

            assert_eq!(fields[0].const_value, None);
            assert_eq!(fields[0].enum_values, Some(Vec::new()));
        }

        #[test]
        fn number_integer_intersection_both_orders() {
            let number_first = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "number" } } },
                    { "properties": { "a": { "type": "integer" } } }
                ]
            }))
            .fields();
            assert_eq!(number_first[0].types, ["integer"]);

            let integer_first = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "integer" } } },
                    { "properties": { "a": { "type": "number" } } }
                ]
            }))
            .fields();
            assert_eq!(integer_first[0].types, ["integer"]);
        }

        /// Unknown type names are not in the `JsonSchemaType` taxonomy, so
        /// the typed intersection must keep them only on an exact match
        /// and otherwise leave them verbatim in `types`.
        #[test]
        fn unknown_type_names_intersect_only_on_exact_match() {
            let matching = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "custom" } } },
                    { "properties": { "a": { "type": "custom" } } }
                ]
            }))
            .fields();
            assert_eq!(matching[0].types, ["custom"]);

            let disjoint = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "custom" } } },
                    { "properties": { "a": { "type": "string" } } }
                ]
            }))
            .fields();
            assert_eq!(disjoint[0].types, Vec::<String>::new());
        }

        #[test]
        fn numeric_equality_is_exact_across_int_and_float() {
            // 1 == 1.0 stays equal (enum intersection keeps it)...
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "enum": [1] } } },
                    { "properties": { "a": { "enum": [1.0] } } }
                ]
            }))
            .fields();
            assert_eq!(fields[0].enum_values, Some(vec![serde_json::json!(1)]));

            // ...but integers beyond 2^53 do not collapse into floats.
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "enum": [9007199254740993_i64] } } },
                    { "properties": { "a": { "enum": [9007199254740992.0] } } }
                ]
            }))
            .fields();
            assert_eq!(fields[0].enum_values, Some(Vec::new()));

            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "enum": [18446744073709551615_u64] } } },
                    { "properties": { "a": { "enum": [18446744073709551616.0] } } }
                ]
            }))
            .fields();
            assert_eq!(fields[0].enum_values, Some(Vec::new()));
        }

        #[test]
        fn length_bounds_merge_and_tighten() {
            let fields = schema(json!({
                "allOf": [
                    { "properties": { "a": { "type": "string", "minLength": 2, "maxLength": 10 } } },
                    { "properties": { "a": { "minLength": 5, "maxLength": 8 } } }
                ]
            }))
            .fields();

            assert_eq!(fields[0].min_length, Some(5));
            assert_eq!(fields[0].max_length, Some(8));
        }
    }
}
