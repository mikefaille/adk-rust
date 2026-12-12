use crate::document::SchemaDocument;
use crate::fields::json_schema_eq;
use crate::pointer::child;
use crate::role::SchemaRole;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// What a schema still requires, given a partial instance.
///
/// Validation answers whether a *complete* instance satisfies a schema. An agent
/// filling a tool call over several turns needs the other question: given what
/// is collected so far, what is still outstanding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Outstanding {
    /// Required keys absent from the instance.
    pub missing: BTreeSet<String>,
    /// Keys whose value would decide a conditional requirement that cannot yet
    /// be evaluated.
    ///
    /// A conditional whose condition is unknown is not waived. Naming the key
    /// that decides it is what lets a caller ask the question that resolves it.
    pub undecided: BTreeSet<String>,
    /// RFC 6901 pointers to `if` clauses that could not be evaluated due to
    /// unsupported keywords (for example an object-level `minProperties`
    /// predicate naming no property key).
    pub unsupported_conditions: BTreeSet<String>,
    /// All required keys currently active for the collected instance
    /// (base plus triggered dependents plus active `then`/`else`).
    pub active_required: BTreeSet<String>,
    /// Per-rule outcomes in deterministic traversal order.
    pub rules: Vec<RuleOutcome>,
}

impl Outstanding {
    /// Whether at least one `if` rule was encountered during evaluation.
    pub fn has_conditional_rules(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Whether at least one `if` rule evaluated to
    /// [`ConditionOutcome::Matched`].
    pub fn any_conditional_matched(&self) -> bool {
        self.rules.iter().any(|rule| rule.outcome == ConditionOutcome::Matched)
    }

    /// Whether the instance satisfies every requirement the schema can decide.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
            && self.undecided.is_empty()
            && self.unsupported_conditions.is_empty()
    }
}

/// How absent keys are interpreted when evaluating conditional clauses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum EvaluationMode {
    /// Open-world partial collection: an absent key named by a positive `if`
    /// predicate (`required` or `properties`) yields
    /// [`ConditionOutcome::Undecided`] so the caller knows which deciding
    /// field to collect next.
    ///
    /// Polarity-aware negation: inside `not` (odd negation depth) an
    /// absent `required` key is falsified rather than undecided, so an
    /// optional exclusion key does not deadlock completeness when
    /// legitimately omitted; absent `properties` keys stay undecided
    /// at every polarity, and `oneOf` children evaluate at invariant
    /// polarity.
    #[default]
    Partial,
    /// Closed-world Draft 2020-12 semantics for a complete/submitted
    /// instance: an absent key fails `required` and vacuously satisfies
    /// `properties` without `required`. [`ConditionOutcome::Undecided`]
    /// occurs only when an unsupported keyword prevents evaluation.
    Complete,
}

/// Three-valued evaluation outcome of a single conditional `if` clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConditionOutcome {
    /// The `if` clause holds; `then` obligations apply.
    Matched,
    /// The `if` clause is falsified; `else` obligations apply.
    Unmatched,
    /// The `if` clause cannot be decided (absent gate key in `Partial`
    /// mode, or an unsupported JSON Schema keyword).
    Undecided,
}

/// Evaluation outcome for one reachable `if`/`then`/`else` node.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RuleOutcome {
    /// RFC 6901 JSON pointer to the schema node carrying `if`.
    pub pointer: String,
    /// Outcome of evaluating the node's `if` clause.
    pub outcome: ConditionOutcome,
}

/// Internal three-valued condition result.
///
/// `has_unsupported_keyword` distinguishes an undecided condition caused
/// solely by absent keys (which clears once those keys are collected)
/// from one caused by an unsupported keyword (which must survive the
/// already-collected filter and populate `unsupported_conditions`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Condition {
    Matched,
    Unmatched,
    Undecided {
        absent: BTreeSet<String>,
        unsupported: BTreeSet<String>,
        has_unsupported_keyword: bool,
    },
}

impl Condition {
    fn undecided(
        absent: BTreeSet<String>,
        unsupported: BTreeSet<String>,
        has_unsupported_keyword: bool,
    ) -> Self {
        Self::Undecided { absent, unsupported, has_unsupported_keyword }
    }

    fn unsupported_keyword() -> Self {
        Self::undecided(BTreeSet::new(), BTreeSet::new(), true)
    }
}

/// Polarity of the current clause position for absent-key handling in
/// `Partial` mode: positive positions treat an absent `required` key
/// as undecided, negative positions (under an odd number of `not`s)
/// treat it as falsified, and invariant positions (inside `oneOf`,
/// where a second match flips the outcome) stay undecided either way.
/// Absent `properties` keys are undecided at every polarity in
/// `Partial` mode, so negation alone never waives obligations behind
/// keys that have not been collected yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Polarity {
    Positive,
    Negative,
    Invariant,
}

impl Polarity {
    fn flip(self) -> Self {
        match self {
            Self::Positive => Self::Negative,
            Self::Negative => Self::Positive,
            Self::Invariant => Self::Invariant,
        }
    }
}

/// Kleene conjunction: a single `Unmatched` falsifies the whole;
/// otherwise any `Undecided` stays undecided with unioned gate sets.
fn combine_all(conditions: impl IntoIterator<Item = Condition>) -> Condition {
    let mut absent = BTreeSet::new();
    let mut unsupported = BTreeSet::new();
    let mut has_unsupported_keyword = false;
    let mut saw_undecided = false;
    for condition in conditions {
        match condition {
            Condition::Matched => {}
            Condition::Unmatched => return Condition::Unmatched,
            Condition::Undecided {
                absent: child_absent,
                unsupported: child_unsupported,
                has_unsupported_keyword: child_unsupported_keyword,
            } => {
                saw_undecided = true;
                absent.extend(child_absent);
                unsupported.extend(child_unsupported);
                has_unsupported_keyword |= child_unsupported_keyword;
            }
        }
    }
    if saw_undecided {
        Condition::Undecided { absent, unsupported, has_unsupported_keyword }
    } else {
        Condition::Matched
    }
}

/// Kleene disjunction: a single `Matched` satisfies the whole;
/// otherwise any `Undecided` stays undecided.
fn combine_any(conditions: impl IntoIterator<Item = Condition>) -> Condition {
    let mut absent = BTreeSet::new();
    let mut unsupported = BTreeSet::new();
    let mut has_unsupported_keyword = false;
    let mut saw_undecided = false;
    for condition in conditions {
        match condition {
            Condition::Matched => return Condition::Matched,
            Condition::Unmatched => {}
            Condition::Undecided {
                absent: child_absent,
                unsupported: child_unsupported,
                has_unsupported_keyword: child_unsupported_keyword,
            } => {
                saw_undecided = true;
                absent.extend(child_absent);
                unsupported.extend(child_unsupported);
                has_unsupported_keyword |= child_unsupported_keyword;
            }
        }
    }
    if saw_undecided {
        Condition::Undecided { absent, unsupported, has_unsupported_keyword }
    } else {
        Condition::Unmatched
    }
}

/// Kleene exclusive disjunction: exactly one `Matched` with no
/// `Undecided` satisfies; two or more matched falsifies immediately.
fn combine_one(conditions: impl IntoIterator<Item = Condition>) -> Condition {
    let mut matched_count = 0usize;
    let mut absent = BTreeSet::new();
    let mut unsupported = BTreeSet::new();
    let mut has_unsupported_keyword = false;
    let mut saw_undecided = false;
    for condition in conditions {
        match condition {
            Condition::Matched => {
                matched_count += 1;
                if matched_count >= 2 {
                    return Condition::Unmatched;
                }
            }
            Condition::Unmatched => {}
            Condition::Undecided {
                absent: child_absent,
                unsupported: child_unsupported,
                has_unsupported_keyword: child_unsupported_keyword,
            } => {
                saw_undecided = true;
                absent.extend(child_absent);
                unsupported.extend(child_unsupported);
                has_unsupported_keyword |= child_unsupported_keyword;
            }
        }
    }
    if saw_undecided {
        Condition::Undecided { absent, unsupported, has_unsupported_keyword }
    } else if matched_count == 1 {
        Condition::Matched
    } else {
        Condition::Unmatched
    }
}

/// Kleene negation: matched and unmatched swap; undecided is unchanged
/// (an unsupported predicate stays undecided under negation).
fn invert(condition: Condition) -> Condition {
    match condition {
        Condition::Matched => Condition::Unmatched,
        Condition::Unmatched => Condition::Matched,
        undecided @ Condition::Undecided { .. } => undecided,
    }
}

/// Annotation keywords that never constrain an instance.
fn is_annotation(keyword: &str) -> bool {
    matches!(
        keyword,
        "$comment"
            | "title"
            | "description"
            | "default"
            | "deprecated"
            | "readOnly"
            | "writeOnly"
            | "examples"
            | "$defs"
    ) || keyword.starts_with("x-")
}

fn required_keys(schema: &Value) -> Vec<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn required_set(schema: Option<&Value>) -> BTreeSet<String> {
    schema.map(required_keys).unwrap_or_default().into_iter().map(str::to_string).collect()
}

/// Whether a subschema array is well-formed for combinator evaluation.
fn combinator_branches(value: Option<&Value>) -> Result<Vec<&Value>, Condition> {
    match value {
        // Draft 2020-12 requires minItems: 1 on combinator arrays; an
        // empty array is malformed, not vacuous truth.
        Some(Value::Array(branches)) if !branches.is_empty() => Ok(branches.iter().collect()),
        _ => Err(Condition::unsupported_keyword()),
    }
}

/// Evaluates one conditional clause against the collected instance
/// under Kleene three-valued logic.
fn evaluate_clause(
    clause: &Value,
    collected: &Map<String, Value>,
    mode: EvaluationMode,
    polarity: Polarity,
) -> Condition {
    match clause {
        Value::Bool(true) => Condition::Matched,
        Value::Bool(false) => Condition::Unmatched,
        Value::Object(object) => {
            let mut outcomes: Vec<Condition> = Vec::new();
            for (keyword, operand) in object {
                if is_annotation(keyword) {
                    outcomes.push(Condition::Matched);
                    continue;
                }
                match keyword.as_str() {
                    "required" => {
                        let Some(keys) = operand.as_array() else {
                            outcomes.push(Condition::unsupported_keyword());
                            continue;
                        };
                        for key in keys.iter().filter_map(Value::as_str) {
                            if collected.contains_key(key) {
                                outcomes.push(Condition::Matched);
                            } else if mode == EvaluationMode::Complete
                                || polarity == Polarity::Negative
                            {
                                outcomes.push(Condition::Unmatched);
                            } else {
                                outcomes.push(Condition::Undecided {
                                    absent: BTreeSet::from([key.to_string()]),
                                    unsupported: BTreeSet::new(),
                                    has_unsupported_keyword: false,
                                });
                            }
                        }
                        if keys.iter().any(|key| !key.is_string()) {
                            outcomes.push(Condition::unsupported_keyword());
                        }
                    }
                    "properties" => {
                        let Some(properties) = operand.as_object() else {
                            outcomes.push(Condition::unsupported_keyword());
                            continue;
                        };
                        for (key, subschema) in properties {
                            match collected.get(key) {
                                Some(actual) => {
                                    outcomes.push(evaluate_value_constraint(subschema, actual, key))
                                }
                                None if mode == EvaluationMode::Complete => {
                                    outcomes.push(Condition::Matched);
                                }
                                None => outcomes.push(Condition::Undecided {
                                    absent: BTreeSet::from([key.clone()]),
                                    unsupported: BTreeSet::new(),
                                    has_unsupported_keyword: false,
                                }),
                            }
                        }
                    }
                    "allOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => outcomes.push(combine_all(
                            branches
                                .into_iter()
                                .map(|branch| evaluate_clause(branch, collected, mode, polarity)),
                        )),
                        Err(unsupported) => outcomes.push(unsupported),
                    },
                    "anyOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => outcomes.push(combine_any(
                            branches
                                .into_iter()
                                .map(|branch| evaluate_clause(branch, collected, mode, polarity)),
                        )),
                        Err(unsupported) => outcomes.push(unsupported),
                    },
                    "oneOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => {
                            outcomes.push(combine_one(branches.into_iter().map(|branch| {
                                evaluate_clause(branch, collected, mode, Polarity::Invariant)
                            })))
                        }
                        Err(unsupported) => outcomes.push(unsupported),
                    },
                    "not" => outcomes.push(invert(evaluate_clause(
                        operand,
                        collected,
                        mode,
                        polarity.flip(),
                    ))),
                    _ => outcomes.push(Condition::unsupported_keyword()),
                }
            }
            combine_all(outcomes)
        }
        _ => Condition::unsupported_keyword(),
    }
}

/// Evaluates one property value constraint against a present value.
fn evaluate_value_constraint(subschema: &Value, actual: &Value, key: &str) -> Condition {
    match subschema {
        Value::Bool(true) => Condition::Matched,
        Value::Bool(false) => Condition::Unmatched,
        Value::Object(object) => {
            let unsupported_key = || Condition::Undecided {
                absent: BTreeSet::new(),
                unsupported: BTreeSet::from([key.to_string()]),
                has_unsupported_keyword: true,
            };
            let mut outcomes: Vec<Condition> = Vec::new();
            for (keyword, operand) in object {
                if is_annotation(keyword) {
                    outcomes.push(Condition::Matched);
                    continue;
                }
                match keyword.as_str() {
                    "const" => outcomes.push(if json_schema_eq(actual, operand) {
                        Condition::Matched
                    } else {
                        Condition::Unmatched
                    }),
                    "enum" => match operand.as_array() {
                        Some(options) => outcomes.push(
                            if options.iter().any(|option| json_schema_eq(actual, option)) {
                                Condition::Matched
                            } else {
                                Condition::Unmatched
                            },
                        ),
                        None => outcomes.push(unsupported_key()),
                    },
                    "type" => {
                        let declared: Option<Vec<&str>> = match operand {
                            Value::String(single) => Some(vec![single.as_str()]),
                            Value::Array(many)
                                if !many.is_empty() && many.iter().all(Value::is_string) =>
                            {
                                Some(many.iter().filter_map(Value::as_str).collect())
                            }
                            _ => None,
                        };
                        match declared {
                            Some(types) if types.iter().all(|ty| is_known_type(ty)) => {
                                outcomes.push(
                                    if types.iter().any(|ty| json_type_matches(actual, ty)) {
                                        Condition::Matched
                                    } else {
                                        Condition::Unmatched
                                    },
                                );
                            }
                            _ => outcomes.push(unsupported_key()),
                        }
                    }
                    "allOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => outcomes.push(combine_all(
                            branches
                                .into_iter()
                                .map(|branch| evaluate_value_constraint(branch, actual, key)),
                        )),
                        Err(_) => outcomes.push(unsupported_key()),
                    },
                    "anyOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => outcomes.push(combine_any(
                            branches
                                .into_iter()
                                .map(|branch| evaluate_value_constraint(branch, actual, key)),
                        )),
                        Err(_) => outcomes.push(unsupported_key()),
                    },
                    "oneOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => outcomes.push(combine_one(
                            branches
                                .into_iter()
                                .map(|branch| evaluate_value_constraint(branch, actual, key)),
                        )),
                        Err(_) => outcomes.push(unsupported_key()),
                    },
                    "not" => outcomes.push(invert(evaluate_value_constraint(operand, actual, key))),
                    _ => outcomes.push(unsupported_key()),
                }
            }
            combine_all(outcomes)
        }
        _ => Condition::Undecided {
            absent: BTreeSet::new(),
            unsupported: BTreeSet::from([key.to_string()]),
            has_unsupported_keyword: true,
        },
    }
}

fn is_known_type(ty: &str) -> bool {
    matches!(ty, "null" | "boolean" | "string" | "array" | "object" | "number" | "integer")
}

fn json_type_matches(actual: &Value, ty: &str) -> bool {
    match ty {
        "null" => actual.is_null(),
        "boolean" => actual.is_boolean(),
        "string" => actual.is_string(),
        "array" => actual.is_array(),
        "object" => actual.is_object(),
        "number" => actual.is_number(),
        "integer" => {
            actual.as_i64().is_some()
                || actual.as_u64().is_some()
                || actual.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        _ => false,
    }
}

/// Accumulator for the obligation walk.
#[derive(Default)]
struct ObligationWalk {
    active_required: BTreeSet<String>,
    undecided: BTreeSet<String>,
    unsupported_conditions: BTreeSet<String>,
    rules: Vec<RuleOutcome>,
}

impl<R: SchemaRole> SchemaDocument<R> {
    /// Reports what this schema still requires, given the fields collected so
    /// far.
    ///
    /// Needs no compiled validator, so it is available without the
    /// `runtime-validation` feature.
    ///
    /// # What it reads
    ///
    /// Draft 2020-12 applicators that can carry a `required`, traversed
    /// recursively so nesting does not hide an obligation: `required`,
    /// `dependentRequired`, `dependentSchemas`, `allOf`, and `if`/`then`/`else`
    /// — the last both at the top level and inside any branch. Conditional
    /// clauses evaluate under Kleene three-valued logic over `required`,
    /// `properties` value constraints, `allOf`/`anyOf`/`oneOf`, and
    /// polarity-aware `not` (absent `required` keys under odd negation
    /// depth are falsified so an omitted exclusion key does not
    /// deadlock; absent `properties` keys stay undecided at every
    /// polarity). Anything else is reported undecided rather than
    /// guessed.
    ///
    /// The bias throughout is to over-report rather than waive: a field asked
    /// for twice is a wording cost, a field never asked for is a broken
    /// contract.
    ///
    /// # Examples
    ///
    /// ```
    /// # use adk_schema::{IngestionPolicy, InputSchema, SchemaError};
    /// let schema = InputSchema::from_value(
    ///     serde_json::json!({
    ///         "properties": { "name": {}, "phone": {} },
    ///         "required": ["name", "phone"]
    ///     }),
    ///     &IngestionPolicy::default(),
    /// )?;
    ///
    /// let collected = serde_json::json!({ "name": "Ada" });
    /// let outstanding = schema.outstanding(collected.as_object().unwrap());
    ///
    /// assert!(outstanding.missing.contains("phone"));
    /// assert!(!outstanding.is_complete());
    /// # Ok::<(), SchemaError>(())
    /// ```
    pub fn outstanding(&self, collected: &Map<String, Value>) -> Outstanding {
        self.outstanding_with(collected, EvaluationMode::Partial)
    }

    /// Evaluates every obligation of this schema against `collected`
    /// under `mode`. Stores only schema keys and pointers -- never
    /// values from `collected`.
    pub fn outstanding_with(
        &self,
        collected: &Map<String, Value>,
        mode: EvaluationMode,
    ) -> Outstanding {
        let mut walk = ObligationWalk::default();
        collect_active(self.as_value(), "", collected, mode, &mut walk);

        let missing: BTreeSet<String> = walk
            .active_required
            .iter()
            .filter(|key| !collected.contains_key(key.as_str()))
            .cloned()
            .collect();

        Outstanding {
            missing,
            undecided: walk.undecided,
            unsupported_conditions: walk.unsupported_conditions,
            active_required: walk.active_required,
            rules: walk.rules,
        }
    }

    /// Keys required only under a condition (conditional branches and
    /// triggered dependents), excluding unconditional requirements.
    /// Static: computed without an instance. Keys under `not` are
    /// never counted -- negation forbids or waives, it never requires.
    pub fn conditional_only_required(&self) -> BTreeSet<String> {
        let base_required = base_required_closure(self.as_value());
        let mut conditional = BTreeSet::new();
        scan_conditional(self.as_value(), &mut conditional);
        conditional.difference(&base_required).cloned().collect()
    }
}

/// Root `required` plus required naming from unconditional `allOf`
/// branches, recursively. A branch carrying `if`/`then`/`else` is
/// conditional and contributes nothing here.
fn base_required_closure(node: &Value) -> BTreeSet<String> {
    let mut required = required_set(Some(node));
    // Unconditional `required` on an `allOf` item counts even when the
    // same item also carries an `if`: this closure only reads
    // `required`/`allOf`, never `then`/`else`, so no conditional
    // obligation can leak into the base set through it.
    for branch in node.get("allOf").and_then(Value::as_array).into_iter().flatten() {
        required.extend(base_required_closure(branch));
    }
    required
}

/// Walks `node`, activating every obligation it carries for
/// `collected`: direct `required`, triggered dependents, unconditional
/// `allOf`, and the active branch of each `if` encountered.
fn collect_active(
    node: &Value,
    pointer: &str,
    collected: &Map<String, Value>,
    mode: EvaluationMode,
    walk: &mut ObligationWalk,
) {
    // Applicator `$ref` is not resolved here: record it as an
    // unsupported condition so completeness fails closed instead of
    // silently waiving whatever the reference required.
    if node.get("$ref").is_some() {
        walk.unsupported_conditions.insert(child(pointer, "$ref"));
    }
    walk.active_required.extend(required_set(Some(node)));

    if let Some(dependent) = node.get("dependentRequired").and_then(Value::as_object) {
        for (trigger, required) in dependent {
            if !collected.contains_key(trigger) {
                continue;
            }
            if let Some(keys) = required.as_array() {
                walk.active_required
                    .extend(keys.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }

    if let Some(dependent) = node.get("dependentSchemas").and_then(Value::as_object) {
        for (trigger, subschema) in dependent {
            if collected.contains_key(trigger) {
                let pointer = child(&child(pointer, "dependentSchemas"), trigger);
                collect_active(subschema, &pointer, collected, mode, walk);
            }
        }
    }

    if let Some(if_clause) = node.get("if") {
        let condition = evaluate_clause(if_clause, collected, mode, Polarity::Positive);
        let (outcome, absent_gates, unsupported_gates, has_unsupported_keyword) = match &condition {
            Condition::Matched => {
                (ConditionOutcome::Matched, BTreeSet::new(), BTreeSet::new(), false)
            }
            Condition::Unmatched => {
                (ConditionOutcome::Unmatched, BTreeSet::new(), BTreeSet::new(), false)
            }
            Condition::Undecided { absent, unsupported, has_unsupported_keyword } => (
                ConditionOutcome::Undecided,
                absent.clone(),
                unsupported.clone(),
                *has_unsupported_keyword,
            ),
        };
        walk.rules.push(RuleOutcome { pointer: pointer.to_string(), outcome });
        match outcome {
            ConditionOutcome::Matched => {
                if let Some(then) = node.get("then") {
                    collect_active(then, &child(pointer, "then"), collected, mode, walk);
                }
            }
            ConditionOutcome::Unmatched => {
                if let Some(otherwise) = node.get("else") {
                    collect_active(otherwise, &child(pointer, "else"), collected, mode, walk);
                }
            }
            ConditionOutcome::Undecided => {
                // An `if` with neither `then` nor `else` has no
                // validation effect (Draft 2020-12 §10.2.2.1): record
                // the outcome but never block completeness on it.
                let has_branch = node.get("then").is_some() || node.get("else").is_some();
                if has_branch {
                    walk.undecided.extend(absent_gates);
                    walk.undecided.extend(unsupported_gates);
                    if has_unsupported_keyword {
                        walk.unsupported_conditions.insert(child(pointer, "if"));
                    }
                }
            }
        }
    }

    for (index, branch) in
        node.get("allOf").and_then(Value::as_array).into_iter().flatten().enumerate()
    {
        collect_active(branch, &format!("{}/allOf/{index}", pointer), collected, mode, walk);
    }
}

/// Static scan unioning every key required under a conditional
/// context. `not` subtrees are never descended into: negation forbids
/// or waives, it never requires.
fn scan_conditional(node: &Value, conditional: &mut BTreeSet<String>) {
    if node.get("if").is_some() {
        for keyword in ["then", "else"] {
            if let Some(branch) = node.get(keyword) {
                conditional.extend(collect_required_recursive(branch));
            }
        }
    }
    if let Some(dependent) = node.get("dependentRequired").and_then(Value::as_object) {
        for required in dependent.values() {
            if let Some(keys) = required.as_array() {
                conditional.extend(keys.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    // Choice branches are not descended into: collect_active never
    // traverses them either, so their obligations are not static.
    for branch in node.get("allOf").and_then(Value::as_array).into_iter().flatten() {
        scan_conditional(branch, conditional);
    }
    // Unpaired `then`/`else` (no sibling `if`) have no effect.
    if node.get("if").is_some() {
        for keyword in ["then", "else"] {
            if let Some(branch) = node.get(keyword) {
                scan_conditional(branch, conditional);
            }
        }
    }
    if let Some(dependent) = node.get("dependentSchemas").and_then(Value::as_object) {
        for subschema in dependent.values() {
            conditional.extend(collect_required_recursive(subschema));
            scan_conditional(subschema, conditional);
        }
    }
}

/// Every `required` key reachable under `node` through applicators
/// that unconditionally carry obligations (`allOf`, `then`/`else`,
/// dependents). Choice (`anyOf`/`oneOf`) and negation (`not`) subtrees
/// contribute nothing: neither requires its branch keys outright.
fn collect_required_recursive(node: &Value) -> BTreeSet<String> {
    let mut required = required_set(Some(node));
    if let Some(dependent) = node.get("dependentRequired").and_then(Value::as_object) {
        for keys in dependent.values() {
            if let Some(keys) = keys.as_array() {
                required.extend(keys.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    for branch in node.get("allOf").and_then(Value::as_array).into_iter().flatten() {
        required.extend(collect_required_recursive(branch));
    }
    // Unpaired `then`/`else` (no sibling `if`) have no effect.
    if node.get("if").is_some() {
        for keyword in ["then", "else"] {
            if let Some(branch) = node.get(keyword) {
                required.extend(collect_required_recursive(branch));
            }
        }
    }
    if let Some(dependent) = node.get("dependentSchemas").and_then(Value::as_object) {
        for subschema in dependent.values() {
            required.extend(collect_required_recursive(subschema));
        }
    }
    required
}

#[cfg(test)]
mod tests {
    use crate::{IngestionPolicy, InputSchema};
    use serde_json::{Value, json};

    fn schema(value: Value) -> InputSchema {
        InputSchema::from_value(value, &IngestionPolicy::default()).expect("fixture ingests")
    }

    fn collected(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().expect("fixture is an object").clone()
    }

    mod outstanding {
        use super::*;

        #[test]
        fn reports_a_required_key_that_is_absent() {
            let result = schema(json!({ "required": ["name", "phone"] }))
                .outstanding(&collected(json!({ "name": "Ada" })));

            assert_eq!(result.missing, ["phone".to_string()].into());
        }

        #[test]
        fn reports_nothing_once_every_required_key_is_present() {
            let result = schema(json!({ "required": ["name"] }))
                .outstanding(&collected(json!({ "name": "Ada" })));

            assert!(result.is_complete(), "{result:?}");
        }

        #[test]
        fn applies_dependent_requirements_only_once_the_trigger_is_present() {
            let doc = schema(json!({ "dependentRequired": { "card": ["billing_address"] } }));

            let untriggered = doc.outstanding(&collected(json!({})));

            assert!(untriggered.is_complete(), "{untriggered:?}");
        }

        #[test]
        fn reports_a_dependent_requirement_once_its_trigger_arrives() {
            let result = schema(json!({ "dependentRequired": { "card": ["billing_address"] } }))
                .outstanding(&collected(json!({ "card": "4242" })));

            assert_eq!(result.missing, ["billing_address".to_string()].into());
        }
    }

    /// Applicators that carry obligations without an `allOf` wrapper, or below
    /// one. Each of these silently reported "nothing outstanding" before.
    mod nested_applicators {
        use super::*;

        /// `if`/`then` is a top-level applicator in Draft 2020-12. It does not
        /// need an `allOf` around it, and a scan that only reads `allOf` loses
        /// the obligation entirely.
        #[test]
        fn top_level_if_then_is_honoured() {
            let result = schema(json!({
                "if": {
                    "properties": { "kind": { "const": "order" } },
                    "required": ["kind"]
                },
                "then": { "required": ["caller_name"] }
            }))
            .outstanding(&collected(json!({ "kind": "order" })));

            assert_eq!(result.missing, ["caller_name".to_string()].into());
        }

        #[test]
        fn top_level_if_else_is_honoured() {
            let result = schema(json!({
                "if": {
                    "properties": { "kind": { "const": "order" } },
                    "required": ["kind"]
                },
                "then": { "required": ["caller_name"] },
                "else": { "required": ["callback_number"] }
            }))
            .outstanding(&collected(json!({ "kind": "information" })));

            assert_eq!(result.missing, ["callback_number".to_string()].into());
        }

        /// Obligations nest: an `allOf` branch may hold another `allOf`.
        #[test]
        fn nested_all_of_is_honoured() {
            let result = schema(json!({ "allOf": [{ "allOf": [{ "required": ["deep"] }] }] }))
                .outstanding(&collected(json!({})));

            assert_eq!(result.missing, ["deep".to_string()].into());
        }

        /// A `then` may itself carry a conditional.
        #[test]
        fn a_conditional_inside_a_then_is_honoured() {
            let result = schema(json!({
                "allOf": [{
                    "if": { "properties": { "a": { "const": 1 } }, "required": ["a"] },
                    "then": {
                        "if": { "properties": { "b": { "const": 2 } }, "required": ["b"] },
                        "then": { "required": ["c"] }
                    }
                }]
            }))
            .outstanding(&collected(json!({ "a": 1, "b": 2 })));

            assert_eq!(result.missing, ["c".to_string()].into());
        }

        /// A triggered `dependentSchemas` entry applies its whole subschema,
        /// not just a `required` list.
        #[test]
        fn triggered_dependent_schemas_applies_its_subschema() {
            let result = schema(json!({
                "dependentSchemas": { "card": { "required": ["billing_address"] } }
            }))
            .outstanding(&collected(json!({ "card": "4242" })));

            assert_eq!(result.missing, ["billing_address".to_string()].into());
        }

        #[test]
        fn untriggered_dependent_schemas_owes_nothing() {
            let result = schema(json!({
                "dependentSchemas": { "card": { "required": ["billing_address"] } }
            }))
            .outstanding(&collected(json!({})));

            assert!(result.is_complete(), "{result:?}");
        }
    }

    mod unconditional_all_of {
        use super::*;

        /// A branch with no `if` is a plain intersection, so its `required` is
        /// owed outright rather than gated on anything.
        #[test]
        fn unconditional_all_of_required_is_outstanding() {
            let result = schema(json!({ "allOf": [{ "required": ["caller_name"] }] }))
                .outstanding(&collected(json!({})));

            assert_eq!(result.missing, ["caller_name".to_string()].into());
        }

        #[test]
        fn unconditional_all_of_required_clears_once_collected() {
            let result = schema(json!({ "allOf": [{ "required": ["caller_name"] }] }))
                .outstanding(&collected(json!({ "caller_name": "Ada" })));

            assert!(result.is_complete(), "{result:?}");
        }
    }

    /// The `allOf`/`if`/`then` shape a conditional obligation projects to.
    mod conditional {
        use super::*;

        fn order_contract() -> InputSchema {
            schema(json!({
                "required": ["issue_description"],
                "allOf": [{
                    "if": {
                        "properties": { "request_kind": { "const": "order" } },
                        "required": ["request_kind"]
                    },
                    "then": { "required": ["caller_name", "fulfillment_method"] }
                }]
            }))
        }

        /// A condition whose deciding key is absent leaves its obligations
        /// pending, and names the key that would settle them.
        #[test]
        fn an_undecided_condition_reports_its_gate() {
            let result = order_contract()
                .outstanding(&collected(json!({ "issue_description": "asked about the lasagna" })));

            assert_eq!(result.undecided, ["request_kind".to_string()].into());
        }

        /// An undecided condition must not be treated as satisfied.
        #[test]
        fn an_undecided_condition_is_not_complete() {
            let result = order_contract()
                .outstanding(&collected(json!({ "issue_description": "asked about the lasagna" })));

            assert!(!result.is_complete(), "{result:?}");
        }

        #[test]
        fn a_matched_condition_reports_the_obligations_it_triggers() {
            let result = order_contract().outstanding(&collected(json!({
                "issue_description": "one lasagna",
                "request_kind": "order"
            })));

            assert_eq!(
                result.missing,
                ["caller_name".to_string(), "fulfillment_method".to_string()].into(),
            );
        }

        #[test]
        fn an_unmatched_condition_discharges_its_obligations() {
            let result = order_contract().outstanding(&collected(json!({
                "issue_description": "what are your hours",
                "request_kind": "information"
            })));

            assert!(result.is_complete(), "{result:?}");
        }

        /// A condition decided *false* still carries its `else` obligation.
        #[test]
        fn unmatched_condition_collects_else_required() {
            let result = schema(json!({
                "allOf": [{
                    "if": {
                        "properties": { "request_kind": { "const": "order" } },
                        "required": ["request_kind"]
                    },
                    "then": { "required": ["fulfillment_method"] },
                    "else": { "required": ["callback_number"] }
                }]
            }))
            .outstanding(&collected(json!({ "request_kind": "information" })));

            assert_eq!(result.missing, ["callback_number".to_string()].into());
        }

        /// The fail-open this guards: the deciding field is *present* but its
        /// predicate is unsupported, so the condition is still undecided. An
        /// "already collected" filter must not treat presence as resolution and
        /// discard the obligation behind it.
        #[test]
        fn unsupported_condition_with_present_gate_remains_undecided() {
            let result = schema(json!({
                "allOf": [{
                    "if": { "properties": { "total": { "minimum": 100 } } },
                    "then": { "required": ["approval"] }
                }]
            }))
            .outstanding(&collected(json!({ "total": 150 })));

            assert!(
                !result.is_complete(),
                "an unsupported condition was discharged by its gate being present: {result:?}",
            );
            assert_eq!(result.undecided, ["total".to_string()].into());
        }

        /// An `if` shape this code does not model must not silently waive the
        /// obligations behind it.
        #[test]
        fn an_unrecognised_condition_is_undecided_rather_than_waived() {
            let result = schema(json!({
                "allOf": [{
                    "if": { "properties": { "total": { "minimum": 100 } } },
                    "then": { "required": ["approval"] }
                }]
            }))
            .outstanding(&collected(json!({})));

            assert_eq!(result.undecided, ["total".to_string()].into());
        }
    }
    /// Tri-state combinator evaluation: `not`/`anyOf`/`oneOf` under
    /// Kleene logic, unsupported-keyword fail-closed behavior, and
    /// mode-dependent absent-gate handling.
    mod combinators {
        use super::*;
        use crate::{ConditionOutcome, EvaluationMode, RuleOutcome};
        use serde_json::json;

        fn waiver_schema() -> InputSchema {
            schema(json!({
                "if": {
                    "properties": { "request_kind": { "const": "order" } },
                    "required": ["request_kind"],
                    "not": {
                        "anyOf": [
                            { "properties": { "handoff": { "const": true } }, "required": ["handoff"] }
                        ]
                    }
                },
                "then": { "required": ["caller_name"] }
            }))
        }

        fn outcome_of(doc: &InputSchema, value: serde_json::Value) -> crate::Outstanding {
            doc.outstanding_with(&collected(value), EvaluationMode::Partial)
        }

        #[test]
        fn waiver_absent_key_applies_then_obligations() {
            let doc = waiver_schema();
            let result = outcome_of(&doc, json!({ "request_kind": "order" }));

            assert_eq!(result.missing, ["caller_name".to_string()].into());
            assert!(result.undecided.is_empty(), "{result:?}");
            assert_eq!(
                result.rules,
                [RuleOutcome { pointer: String::new(), outcome: ConditionOutcome::Matched }]
            );
            assert_eq!(result.active_required, ["caller_name".to_string()].into());
            assert!(!result.is_complete());
        }

        #[test]
        fn waiver_satisfied_by_collected_then_key() {
            let doc = waiver_schema();
            let result = outcome_of(&doc, json!({ "request_kind": "order", "caller_name": "Ada" }));

            assert!(result.is_complete(), "{result:?}");
        }

        #[test]
        fn waiver_present_key_waives_then_obligations() {
            let doc = waiver_schema();
            let result = outcome_of(&doc, json!({ "request_kind": "order", "handoff": true }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Unmatched);
            assert!(result.is_complete(), "{result:?}");
        }

        #[test]
        fn not_around_unsupported_predicate_stays_undecided() {
            let doc = schema(json!({
                "if": {
                    "properties": { "request_kind": { "const": "order" } },
                    "required": ["request_kind"],
                    "not": {
                        "properties": { "total": { "minimum": 100 } },
                        "required": ["total"]
                    }
                },
                "then": { "required": ["caller_name"] }
            }));
            let result = outcome_of(&doc, json!({ "request_kind": "order", "total": 150 }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(result.undecided.contains("total"), "{result:?}");
            assert_eq!(result.unsupported_conditions, ["/if".to_string()].into());
            assert!(!result.is_complete());
        }

        #[test]
        fn object_level_unsupported_keyword_blocks_completeness() {
            let doc = schema(json!({
                "if": { "minProperties": 1 },
                "then": { "required": ["x"] }
            }));
            let result = outcome_of(&doc, json!({}));

            assert!(!result.is_complete(), "{result:?}");
            assert_eq!(result.unsupported_conditions, ["/if".to_string()].into());
        }

        #[test]
        fn any_of_matched_branch_wins_over_undecided_sibling() {
            let doc = schema(json!({
                "if": { "anyOf": [
                    { "properties": { "a": { "const": 1 } }, "required": ["a"] },
                    { "properties": { "b": { "const": 2 } }, "required": ["b"] }
                ] },
                "then": { "required": ["c"] }
            }));
            let result = outcome_of(&doc, json!({ "a": 1 }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Matched);
            assert_eq!(result.missing, ["c".to_string()].into());
        }

        #[test]
        fn one_of_two_matches_is_unmatched_and_applies_else() {
            let doc = schema(json!({
                "if": { "oneOf": [
                    { "properties": { "a": { "const": 1 } }, "required": ["a"] },
                    { "properties": { "b": { "const": 2 } }, "required": ["b"] }
                ] },
                "then": { "required": ["c"] },
                "else": { "required": ["d"] }
            }));
            let result = outcome_of(&doc, json!({ "a": 1, "b": 2 }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Unmatched);
            assert_eq!(result.missing, ["d".to_string()].into());
        }

        #[test]
        fn one_of_matched_plus_undecided_stays_undecided() {
            let doc = schema(json!({
                "if": { "oneOf": [
                    { "properties": { "a": { "const": 1 } }, "required": ["a"] },
                    { "properties": { "b": { "const": 2 } }, "required": ["b"] }
                ] },
                "then": { "required": ["c"] }
            }));
            let result = outcome_of(&doc, json!({ "a": 1 }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(result.undecided.contains("b"), "{result:?}");
            assert!(!result.is_complete());
        }

        #[test]
        fn boolean_false_if_applies_else() {
            let doc = schema(json!({
                "if": false,
                "then": { "required": ["x"] },
                "else": { "required": ["y"] }
            }));
            let result = outcome_of(&doc, json!({}));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Unmatched);
            assert_eq!(result.missing, ["y".to_string()].into());
        }

        #[test]
        fn sibling_keywords_in_value_constraint_do_not_stop_at_const() {
            let doc = schema(json!({
                "if": { "properties": { "kind": { "const": "order", "minLength": 99 } } },
                "then": { "required": ["x"] }
            }));
            let result = outcome_of(&doc, json!({ "kind": "order" }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(result.undecided.contains("kind"), "{result:?}");
            assert!(!result.is_complete());
        }

        #[test]
        fn absent_gate_undecided_in_partial_matched_vacuous_in_complete() {
            // Gate key absent entirely: Partial cannot decide; Complete
            // fails the `required` arm closed-world, so the waiver
            // schema's `if` is Unmatched (no else branch): complete.
            let doc = waiver_schema();
            let partial = doc.outstanding_with(&collected(json!({})), EvaluationMode::Partial);
            assert_eq!(partial.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(partial.undecided.contains("request_kind"), "{partial:?}");

            let complete = doc.outstanding_with(&collected(json!({})), EvaluationMode::Complete);
            assert_eq!(complete.rules[0].outcome, ConditionOutcome::Unmatched);
            assert!(complete.undecided.is_empty(), "{complete:?}");

            // Properties without `required`: absent property is vacuous
            // in Complete (Matched, then applies) but undecided in Partial.
            let props_only = schema(json!({
                "if": { "properties": { "kind": { "const": "order" } } },
                "then": { "required": ["x"] }
            }));
            let partial =
                props_only.outstanding_with(&collected(json!({})), EvaluationMode::Partial);
            assert_eq!(partial.rules[0].outcome, ConditionOutcome::Undecided);
            let complete =
                props_only.outstanding_with(&collected(json!({})), EvaluationMode::Complete);
            assert_eq!(complete.rules[0].outcome, ConditionOutcome::Matched);
            assert_eq!(complete.missing, ["x".to_string()].into());
        }

        #[test]
        fn not_over_properties_without_required_stays_undecided() {
            // Absent key under `not` must not waive the `then` branch
            // before the deciding key is even collected.
            let doc = schema(json!({
                "if": { "not": { "properties": { "request_kind": { "const": "information" } } } },
                "then": { "required": ["caller_name"] }
            }));
            let result = doc.outstanding_with(&collected(json!({})), EvaluationMode::Partial);

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(result.undecided.contains("request_kind"), "{result:?}");
            assert!(!result.is_complete());
        }

        #[test]
        fn double_negation_matches_positive_semantics() {
            let doc = schema(json!({
                "if": {
                    "not": {
                        "not": {
                            "properties": { "request_kind": { "const": "order" } },
                            "required": ["request_kind"]
                        }
                    }
                },
                "then": { "required": ["caller_name"] }
            }));
            let absent = doc.outstanding_with(&collected(json!({})), EvaluationMode::Partial);
            assert_eq!(absent.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(absent.undecided.contains("request_kind"), "{absent:?}");

            let matched = doc.outstanding_with(
                &collected(json!({ "request_kind": "order" })),
                EvaluationMode::Partial,
            );
            assert_eq!(matched.rules[0].outcome, ConditionOutcome::Matched);
            assert_eq!(matched.missing, ["caller_name".to_string()].into());
        }

        #[test]
        fn applicator_ref_fails_closed() {
            let doc = schema(json!({
                "$defs": { "Sub": { "required": ["x"] } },
                "allOf": [{ "$ref": "#/$defs/Sub" }]
            }));
            let result = doc.outstanding(&collected(json!({})));

            assert!(!result.is_complete(), "{result:?}");
            assert!(result.unsupported_conditions.contains("/allOf/0/$ref"), "{result:?}");
        }

        #[test]
        fn defs_alongside_properties_is_non_assertive() {
            let doc = schema(json!({
                "if": {
                    "$defs": { "unused": {} },
                    "properties": { "kind": { "const": "order" } },
                    "required": ["kind"]
                },
                "then": { "required": ["x"] }
            }));
            let result = outcome_of(&doc, json!({ "kind": "order" }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Matched);
            assert_eq!(result.missing, ["x".to_string()].into());
        }

        #[test]
        fn empty_combinator_arrays_are_unsupported() {
            for keyword in ["anyOf", "allOf", "oneOf"] {
                let doc = schema(json!({
                    "if": { keyword: [] },
                    "then": { "required": ["x"] }
                }));
                let result = doc.outstanding(&collected(json!({})));
                assert_eq!(
                    result.rules[0].outcome,
                    ConditionOutcome::Undecided,
                    "{keyword}: [] must not select a branch"
                );
                assert!(
                    result.unsupported_conditions.contains("/if"),
                    "{keyword}: [] must fail closed: {result:?}"
                );
            }
        }

        #[test]
        fn empty_type_array_is_undecided() {
            let doc = schema(json!({
                "if": { "properties": { "kind": { "type": [] } } },
                "then": { "required": ["x"] }
            }));
            let result = outcome_of(&doc, json!({ "kind": "order" }));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(result.undecided.contains("kind"), "{result:?}");
        }

        #[test]
        fn branchless_if_never_blocks_completion() {
            let doc = schema(json!({ "if": { "minProperties": 1 } }));
            let result = outcome_of(&doc, json!({}));

            assert_eq!(result.rules[0].outcome, ConditionOutcome::Undecided);
            assert!(result.is_complete(), "branchless if must not block: {result:?}");
            assert!(result.unsupported_conditions.is_empty(), "{result:?}");
        }

        #[test]
        fn allof_required_beside_if_stays_base() {
            let doc = schema(json!({
                "allOf": [{
                    "required": ["id"],
                    "if": true,
                    "then": { "required": ["id"] }
                }]
            }));

            assert!(!doc.conditional_only_required().contains("id"));
        }

        #[test]
        fn choice_branches_are_not_statically_required() {
            let doc = schema(json!({
                "anyOf": [
                    { "if": true, "then": { "required": ["x"] } },
                    {}
                ]
            }));

            assert!(doc.conditional_only_required().is_empty());
        }

        #[test]
        fn unpaired_then_without_if_is_ignored() {
            let doc = schema(json!({
                "dependentSchemas": { "card": { "then": { "required": ["billing"] } } }
            }));

            assert!(doc.conditional_only_required().is_empty());
        }

        #[test]
        fn conditional_only_required_excludes_unconditional_and_negated() {
            let doc = schema(json!({
                "required": ["issue"],
                "dependentRequired": { "card": ["billing"] },
                "allOf": [{
                    "if": { "required": ["kind"] },
                    "then": {
                        "required": ["caller_name"],
                        "not": { "required": ["secret"] }
                    },
                    "else": { "required": ["callback_number"] }
                }]
            }));
            let only = doc.conditional_only_required();

            assert!(only.contains("caller_name"), "{only:?}");
            assert!(only.contains("callback_number"), "{only:?}");
            assert!(only.contains("billing"), "{only:?}");
            assert!(!only.contains("issue"), "base required leaked: {only:?}");
            assert!(!only.contains("secret"), "negated key collected as required: {only:?}");
        }
    }
}
