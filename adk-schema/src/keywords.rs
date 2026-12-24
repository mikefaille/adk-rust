//! Draft 2020-12 keyword and primitive-type names.
//!
//! The single internal taxonomy for the wire strings an instance carries.
//! Nothing here is public API: public representations (for example
//! [`FieldEntry`](crate::FieldEntry) `types`) keep their existing shapes, and
//! unknown type strings are preserved verbatim by callers.

use serde_json::{Map, Value};

/// A JSON Schema primitive type name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum JsonSchemaType {
    Null,
    Boolean,
    String,
    Array,
    Object,
    Number,
    Integer,
}

const _: () = assert!((JsonSchemaType::Integer as u8) < (u8::BITS as u8));

impl JsonSchemaType {
    /// Parses a primitive type name; `None` for a name outside the seven
    /// Draft 2020-12 types, which callers preserve verbatim.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "null" => Some(Self::Null),
            "boolean" => Some(Self::Boolean),
            "string" => Some(Self::String),
            "array" => Some(Self::Array),
            "object" => Some(Self::Object),
            "number" => Some(Self::Number),
            "integer" => Some(Self::Integer),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Boolean => "boolean",
            Self::String => "string",
            Self::Array => "array",
            Self::Object => "object",
            Self::Number => "number",
            Self::Integer => "integer",
        }
    }

    /// Whether `value` is an instance of this primitive type.
    ///
    /// `Integer` also accepts a finite `f64` with no fractional part, so
    /// `1.0` written by a float-emitting producer still satisfies it.
    pub(crate) fn matches(self, value: &Value) -> bool {
        match self {
            Self::Null => value.is_null(),
            Self::Boolean => value.is_boolean(),
            Self::String => value.is_string(),
            Self::Array => value.is_array(),
            Self::Object => value.is_object(),
            Self::Number => value.is_number(),
            Self::Integer => {
                value.as_i64().is_some()
                    || value.as_u64().is_some()
                    || value.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
        }
    }

    /// Whether every instance of `self` is also an instance of `other`.
    #[allow(dead_code)]
    pub(crate) fn is_subset_of(self, other: Self) -> bool {
        self == other || (self == Self::Integer && other == Self::Number)
    }

    pub(crate) const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }
}

/// 1-byte bitset over the 7 Draft 2020-12 primitive types.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(transparent)]
pub(crate) struct JsonTypeMask(u8);

impl JsonTypeMask {
    pub(crate) const EMPTY: Self = Self(0);

    pub(crate) const fn contains(self, ty: JsonSchemaType) -> bool {
        (self.0 & ty.bit()) != 0
    }

    pub(crate) const fn insert(&mut self, ty: JsonSchemaType) {
        self.0 |= ty.bit();
    }

    pub(crate) fn from_strs<'a>(iter: impl IntoIterator<Item = &'a str>) -> Self {
        let mut mask = Self::EMPTY;
        for name in iter {
            if let Some(ty) = JsonSchemaType::parse(name) {
                mask.insert(ty);
            }
        }
        mask
    }

    /// Whether a refinement set admits `current` (either directly or via
    /// `integer ⊆ number`).
    pub(crate) const fn allows_narrower(self, current: JsonSchemaType) -> bool {
        self.contains(current)
            || (matches!(current, JsonSchemaType::Integer) && self.contains(JsonSchemaType::Number))
    }
}

/// A Draft 2020-12 keyword used across `adk-schema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SchemaKeyword {
    // Core / references.
    Schema,
    Id,
    Ref,
    Defs,
    Anchor,
    DynamicAnchor,
    DynamicRef,
    // Annotations.
    Comment,
    Title,
    Description,
    Default,
    Deprecated,
    ReadOnly,
    WriteOnly,
    Examples,
    // Applicators.
    AllOf,
    AnyOf,
    OneOf,
    Not,
    If,
    Then,
    Else,
    Properties,
    PatternProperties,
    AdditionalProperties,
    DependentSchemas,
    Items,
    PrefixItems,
    Contains,
    UnevaluatedItems,
    UnevaluatedProperties,
    PropertyNames,
    ContentSchema,
    // Validation / metadata.
    Required,
    DependentRequired,
    Const,
    Enum,
    Type,
    Format,
    MinLength,
    MaxLength,
    Minimum,
    Maximum,
}

impl SchemaKeyword {
    /// Keywords whose value is a map of named subschemas.
    pub(crate) const SCHEMA_MAPS: &[Self] =
        &[Self::Defs, Self::Properties, Self::PatternProperties, Self::DependentSchemas];

    /// Keywords whose value is an array of subschemas.
    pub(crate) const SCHEMA_ARRAYS: &[Self] =
        &[Self::PrefixItems, Self::AllOf, Self::AnyOf, Self::OneOf];

    /// Keywords whose value is a single subschema.
    pub(crate) const SINGLE_SCHEMAS: &[Self] = &[
        Self::Items,
        Self::Contains,
        Self::AdditionalProperties,
        Self::UnevaluatedItems,
        Self::UnevaluatedProperties,
        Self::PropertyNames,
        Self::Not,
        Self::If,
        Self::Then,
        Self::Else,
        Self::ContentSchema,
    ];

    /// Parses a keyword; `None` for a name outside the taxonomy, including
    /// vendor extensions — callers fail closed on `None` where a keyword
    /// position is expected.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "$schema" => Some(Self::Schema),
            "$id" => Some(Self::Id),
            "$ref" => Some(Self::Ref),
            "$defs" => Some(Self::Defs),
            "$anchor" => Some(Self::Anchor),
            "$dynamicAnchor" => Some(Self::DynamicAnchor),
            "$dynamicRef" => Some(Self::DynamicRef),
            "$comment" => Some(Self::Comment),
            "title" => Some(Self::Title),
            "description" => Some(Self::Description),
            "default" => Some(Self::Default),
            "deprecated" => Some(Self::Deprecated),
            "readOnly" => Some(Self::ReadOnly),
            "writeOnly" => Some(Self::WriteOnly),
            "examples" => Some(Self::Examples),
            "allOf" => Some(Self::AllOf),
            "anyOf" => Some(Self::AnyOf),
            "oneOf" => Some(Self::OneOf),
            "not" => Some(Self::Not),
            "if" => Some(Self::If),
            "then" => Some(Self::Then),
            "else" => Some(Self::Else),
            "properties" => Some(Self::Properties),
            "patternProperties" => Some(Self::PatternProperties),
            "additionalProperties" => Some(Self::AdditionalProperties),
            "dependentSchemas" => Some(Self::DependentSchemas),
            "items" => Some(Self::Items),
            "prefixItems" => Some(Self::PrefixItems),
            "contains" => Some(Self::Contains),
            "unevaluatedItems" => Some(Self::UnevaluatedItems),
            "unevaluatedProperties" => Some(Self::UnevaluatedProperties),
            "propertyNames" => Some(Self::PropertyNames),
            "contentSchema" => Some(Self::ContentSchema),
            "required" => Some(Self::Required),
            "dependentRequired" => Some(Self::DependentRequired),
            "const" => Some(Self::Const),
            "enum" => Some(Self::Enum),
            "type" => Some(Self::Type),
            "format" => Some(Self::Format),
            "minLength" => Some(Self::MinLength),
            "maxLength" => Some(Self::MaxLength),
            "minimum" => Some(Self::Minimum),
            "maximum" => Some(Self::Maximum),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Schema => "$schema",
            Self::Id => "$id",
            Self::Ref => "$ref",
            Self::Defs => "$defs",
            Self::Anchor => "$anchor",
            Self::DynamicAnchor => "$dynamicAnchor",
            Self::DynamicRef => "$dynamicRef",
            Self::Comment => "$comment",
            Self::Title => "title",
            Self::Description => "description",
            Self::Default => "default",
            Self::Deprecated => "deprecated",
            Self::ReadOnly => "readOnly",
            Self::WriteOnly => "writeOnly",
            Self::Examples => "examples",
            Self::AllOf => "allOf",
            Self::AnyOf => "anyOf",
            Self::OneOf => "oneOf",
            Self::Not => "not",
            Self::If => "if",
            Self::Then => "then",
            Self::Else => "else",
            Self::Properties => "properties",
            Self::PatternProperties => "patternProperties",
            Self::AdditionalProperties => "additionalProperties",
            Self::DependentSchemas => "dependentSchemas",
            Self::Items => "items",
            Self::PrefixItems => "prefixItems",
            Self::Contains => "contains",
            Self::UnevaluatedItems => "unevaluatedItems",
            Self::UnevaluatedProperties => "unevaluatedProperties",
            Self::PropertyNames => "propertyNames",
            Self::ContentSchema => "contentSchema",
            Self::Required => "required",
            Self::DependentRequired => "dependentRequired",
            Self::Const => "const",
            Self::Enum => "enum",
            Self::Type => "type",
            Self::Format => "format",
            Self::MinLength => "minLength",
            Self::MaxLength => "maxLength",
            Self::Minimum => "minimum",
            Self::Maximum => "maximum",
        }
    }

    /// The eight standard Draft 2020-12 annotation keywords.
    ///
    /// `$defs` is deliberately excluded: callers that treat it as
    /// non-assertive (`outstanding`) check it separately, so `diff` does
    /// not report a `$defs` change as an annotation change.
    pub(crate) fn is_annotation(self) -> bool {
        matches!(
            self,
            Self::Comment
                | Self::Title
                | Self::Description
                | Self::Default
                | Self::Deprecated
                | Self::ReadOnly
                | Self::WriteOnly
                | Self::Examples
        )
    }

    /// Whether this keyword's value is a map of named subschemas.
    pub(crate) fn is_schema_map(self) -> bool {
        Self::SCHEMA_MAPS.contains(&self)
    }

    /// Whether this keyword's value is an array of subschemas.
    pub(crate) fn is_schema_array(self) -> bool {
        Self::SCHEMA_ARRAYS.contains(&self)
    }

    /// Whether this keyword's array value denotes a set, where order
    /// carries no meaning.
    pub(crate) fn is_unordered_set(self) -> bool {
        matches!(self, Self::Required | Self::Enum | Self::Type)
    }
}

/// Whether `key` is a vendor-extension keyword (`x-…`), which carries no
/// validation force of its own.
pub(crate) fn is_vendor_extension(key: &str) -> bool {
    key.starts_with("x-")
}

/// Lookup of a typed keyword in a JSON value or object map.
pub(crate) trait KeywordLookup {
    fn get_keyword(&self, keyword: SchemaKeyword) -> Option<&Value>;
}

impl KeywordLookup for Value {
    fn get_keyword(&self, keyword: SchemaKeyword) -> Option<&Value> {
        self.get(keyword.as_str())
    }
}

impl KeywordLookup for Map<String, Value> {
    fn get_keyword(&self, keyword: SchemaKeyword) -> Option<&Value> {
        self.get(keyword.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::{JsonSchemaType, KeywordLookup, SchemaKeyword, is_vendor_extension};
    use serde_json::json;

    // Manually maintained variant lists for the round-trip tests. The
    // exhaustive `parse`/`as_str` matches above are compile-forced when a
    // variant is added; keep these lists in sync with them.
    const ALL_KEYWORDS: &[SchemaKeyword] = &[
        SchemaKeyword::Schema,
        SchemaKeyword::Id,
        SchemaKeyword::Ref,
        SchemaKeyword::Defs,
        SchemaKeyword::Anchor,
        SchemaKeyword::DynamicAnchor,
        SchemaKeyword::DynamicRef,
        SchemaKeyword::Comment,
        SchemaKeyword::Title,
        SchemaKeyword::Description,
        SchemaKeyword::Default,
        SchemaKeyword::Deprecated,
        SchemaKeyword::ReadOnly,
        SchemaKeyword::WriteOnly,
        SchemaKeyword::Examples,
        SchemaKeyword::AllOf,
        SchemaKeyword::AnyOf,
        SchemaKeyword::OneOf,
        SchemaKeyword::Not,
        SchemaKeyword::If,
        SchemaKeyword::Then,
        SchemaKeyword::Else,
        SchemaKeyword::Properties,
        SchemaKeyword::PatternProperties,
        SchemaKeyword::AdditionalProperties,
        SchemaKeyword::DependentSchemas,
        SchemaKeyword::Items,
        SchemaKeyword::PrefixItems,
        SchemaKeyword::Contains,
        SchemaKeyword::UnevaluatedItems,
        SchemaKeyword::UnevaluatedProperties,
        SchemaKeyword::PropertyNames,
        SchemaKeyword::ContentSchema,
        SchemaKeyword::Required,
        SchemaKeyword::DependentRequired,
        SchemaKeyword::Const,
        SchemaKeyword::Enum,
        SchemaKeyword::Type,
        SchemaKeyword::Format,
        SchemaKeyword::MinLength,
        SchemaKeyword::MaxLength,
        SchemaKeyword::Minimum,
        SchemaKeyword::Maximum,
    ];

    const ALL_TYPES: &[JsonSchemaType] = &[
        JsonSchemaType::Null,
        JsonSchemaType::Boolean,
        JsonSchemaType::String,
        JsonSchemaType::Array,
        JsonSchemaType::Object,
        JsonSchemaType::Number,
        JsonSchemaType::Integer,
    ];

    #[test]
    fn schema_keyword_round_trips() {
        for keyword in ALL_KEYWORDS {
            assert_eq!(SchemaKeyword::parse(keyword.as_str()), Some(*keyword), "{keyword:?}");
        }
    }

    #[test]
    fn json_schema_type_round_trips() {
        for ty in ALL_TYPES {
            assert_eq!(JsonSchemaType::parse(ty.as_str()), Some(*ty), "{ty:?}");
        }
    }

    #[test]
    fn integer_is_a_subset_of_number() {
        assert!(JsonSchemaType::Integer.is_subset_of(JsonSchemaType::Number));
        assert!(!JsonSchemaType::Number.is_subset_of(JsonSchemaType::Integer));
        assert!(JsonSchemaType::String.is_subset_of(JsonSchemaType::String));
    }

    #[test]
    fn annotation_set_is_the_eight_standard_keywords() {
        let annotations: Vec<SchemaKeyword> =
            ALL_KEYWORDS.iter().copied().filter(|kw| kw.is_annotation()).collect();

        assert_eq!(
            annotations,
            [
                SchemaKeyword::Comment,
                SchemaKeyword::Title,
                SchemaKeyword::Description,
                SchemaKeyword::Default,
                SchemaKeyword::Deprecated,
                SchemaKeyword::ReadOnly,
                SchemaKeyword::WriteOnly,
                SchemaKeyword::Examples,
            ]
        );
        assert!(!SchemaKeyword::Defs.is_annotation());
    }

    #[test]
    fn unknown_names_do_not_parse() {
        assert_eq!(SchemaKeyword::parse("minProperties"), None);
        assert_eq!(SchemaKeyword::parse("x-custom"), None);
        assert_eq!(SchemaKeyword::parse(""), None);
        assert_eq!(JsonSchemaType::parse("date"), None);
        assert_eq!(JsonSchemaType::parse(""), None);
    }

    #[test]
    fn vendor_extensions_are_x_prefixed() {
        assert!(is_vendor_extension("x-"));
        assert!(is_vendor_extension("x-caller-confirmation"));
        assert!(!is_vendor_extension("title"));
        assert!(!is_vendor_extension("$defs"));
        assert!(!is_vendor_extension(""));
    }

    #[test]
    fn primitive_types_match_their_instances() {
        use JsonSchemaType as Ty;

        assert!(Ty::Null.matches(&json!(null)));
        assert!(Ty::Boolean.matches(&json!(true)));
        assert!(Ty::String.matches(&json!("x")));
        assert!(Ty::Array.matches(&json!([1])));
        assert!(Ty::Object.matches(&json!({ "a": 1 })));
        assert!(Ty::Number.matches(&json!(1)));
        assert!(Ty::Number.matches(&json!(1.5)));
        // `1.0` carries no fractional part, so it is an integer instance
        // even though a producer emitted it as a float.
        assert!(Ty::Integer.matches(&json!(1)));
        assert!(Ty::Integer.matches(&json!(1.0)));
        assert!(Ty::Integer.matches(&json!(u64::MAX)));
        assert!(!Ty::Integer.matches(&json!(1.5)));
        assert!(!Ty::Integer.matches(&json!("1")));
        assert!(!Ty::String.matches(&json!(1)));
        assert!(!Ty::Null.matches(&json!(false)));
    }

    #[test]
    fn keyword_classifiers_pin_the_taxonomy() {
        assert_eq!(
            SchemaKeyword::SCHEMA_MAPS,
            [
                SchemaKeyword::Defs,
                SchemaKeyword::Properties,
                SchemaKeyword::PatternProperties,
                SchemaKeyword::DependentSchemas,
            ]
            .as_slice()
        );
        assert_eq!(
            SchemaKeyword::SCHEMA_ARRAYS,
            [
                SchemaKeyword::PrefixItems,
                SchemaKeyword::AllOf,
                SchemaKeyword::AnyOf,
                SchemaKeyword::OneOf,
            ]
            .as_slice()
        );
        assert_eq!(
            SchemaKeyword::SINGLE_SCHEMAS,
            [
                SchemaKeyword::Items,
                SchemaKeyword::Contains,
                SchemaKeyword::AdditionalProperties,
                SchemaKeyword::UnevaluatedItems,
                SchemaKeyword::UnevaluatedProperties,
                SchemaKeyword::PropertyNames,
                SchemaKeyword::Not,
                SchemaKeyword::If,
                SchemaKeyword::Then,
                SchemaKeyword::Else,
                SchemaKeyword::ContentSchema,
            ]
            .as_slice()
        );

        assert!(SchemaKeyword::Properties.is_schema_map());
        assert!(!SchemaKeyword::Items.is_schema_map());
        assert!(SchemaKeyword::AllOf.is_schema_array());
        assert!(!SchemaKeyword::Properties.is_schema_array());
        assert!(SchemaKeyword::Required.is_unordered_set());
        assert!(SchemaKeyword::Enum.is_unordered_set());
        assert!(SchemaKeyword::Type.is_unordered_set());
        assert!(!SchemaKeyword::AllOf.is_unordered_set());
    }

    #[test]
    fn keyword_lookup_reads_values_and_maps() {
        let object = json!({ "type": "string" });

        assert_eq!(object.get_keyword(SchemaKeyword::Type), Some(&json!("string")));
        assert_eq!(object.get_keyword(SchemaKeyword::Title), None);
        let map = object.as_object().expect("object fixture");
        assert_eq!(map.get_keyword(SchemaKeyword::Type), Some(&json!("string")));
        assert_eq!(json!(1).get_keyword(SchemaKeyword::Type), None);
    }
}
