use crate::document::SchemaDocument;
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
}

impl Outstanding {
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
    /// Inside `not`, absent keys are evaluated under closed-world Draft
    /// 2020-12 semantics so an optional exclusion key does not deadlock
    /// completeness when legitimately omitted.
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

/// Evaluation trace for one reachable `if`/`then`/`else` node.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConditionalRuleEvaluation {
    /// RFC 6901 JSON pointer to the schema node carrying `if`.
    pub pointer: String,
    /// Outcome of evaluating the node's `if` clause.
    pub outcome: ConditionOutcome,
    /// Required keys directly declared on the `then` branch.
    pub then_required: BTreeSet<String>,
    /// Required keys directly declared on the `else` branch.
    pub else_required: BTreeSet<String>,
    /// Required keys contributed by the active branch (`then` if matched,
    /// `else` if unmatched, empty if undecided), including nested
    /// applicators inside that branch.
    pub applied_required: BTreeSet<String>,
    /// Keys absent from the collected instance that prevented deciding
    /// `if` (`Partial` mode).
    pub absent_gates: BTreeSet<String>,
    /// Keys present in the collected instance (or referenced by `if`)
    /// whose predicate could not be evaluated by the built-in evaluator.
    pub unsupported_gates: BTreeSet<String>,
}

/// Static schema-level inventory of unconditional vs. conditional
/// requirements, computed without an instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObligationSummary {
    /// Keys required unconditionally (root `required` plus unconditional
    /// `allOf` branches).
    pub base_required: BTreeSet<String>,
    /// Union of all keys required in any conditional branch (`then`,
    /// `else`, `dependentRequired`, `dependentSchemas`).
    pub conditional_required: BTreeSet<String>,
    /// Keys that appear in `conditional_required` but not in
    /// `base_required`.
    pub conditional_only_required: BTreeSet<String>,
    /// Total number of `if` nodes reachable in the schema.
    pub conditional_rule_count: usize,
}

/// Full obligation evaluation report for a schema against a collected
/// instance. Stores only schema keys and JSON pointers -- never values
/// from the collected instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObligationReport {
    /// Unconditionally required keys.
    pub base_required: BTreeSet<String>,
    /// All required keys currently active for the collected instance
    /// (base plus triggered dependents plus active `then`/`else`).
    pub active_required: BTreeSet<String>,
    /// Active required keys present in the collected instance.
    pub satisfied: BTreeSet<String>,
    /// Active required keys absent from the collected instance.
    pub missing: BTreeSet<String>,
    /// Keys whose value would decide an undecided conditional, plus keys
    /// sitting under an unsupported predicate.
    pub undecided: BTreeSet<String>,
    /// RFC 6901 pointers to `if` clauses that contained an unsupported
    /// keyword.
    pub unsupported_conditions: BTreeSet<String>,
    /// Per-rule evaluation details in deterministic traversal order.
    pub rules: Vec<ConditionalRuleEvaluation>,
}

impl ObligationReport {
    /// Whether every active requirement is satisfied and no condition
    /// is undecided or unsupported.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
            && self.undecided.is_empty()
            && self.unsupported_conditions.is_empty()
    }

    /// Whether at least one `if` rule was encountered during evaluation.
    pub fn has_conditional_rules(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Whether at least one `if` rule evaluated to
    /// [`ConditionOutcome::Matched`].
    pub fn any_conditional_matched(&self) -> bool {
        self.rules.iter().any(|rule| rule.outcome == ConditionOutcome::Matched)
    }

    /// Projects this report into the compact [`Outstanding`] view.
    pub fn into_outstanding(self) -> Outstanding {
        Outstanding {
            missing: self.missing,
            undecided: self.undecided,
            unsupported_conditions: self.unsupported_conditions,
        }
    }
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
        Some(Value::Array(branches)) => Ok(branches.iter().collect()),
        _ => Err(Condition::unsupported_keyword()),
    }
}

/// Evaluates one conditional clause against the collected instance
/// under Kleene three-valued logic.
fn evaluate_clause(
    clause: &Value,
    collected: &Map<String, Value>,
    mode: EvaluationMode,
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
                            } else if mode == EvaluationMode::Complete {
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
                                .map(|branch| evaluate_clause(branch, collected, mode)),
                        )),
                        Err(unsupported) => outcomes.push(unsupported),
                    },
                    "anyOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => outcomes.push(combine_any(
                            branches
                                .into_iter()
                                .map(|branch| evaluate_clause(branch, collected, mode)),
                        )),
                        Err(unsupported) => outcomes.push(unsupported),
                    },
                    "oneOf" => match combinator_branches(Some(operand)) {
                        Ok(branches) => outcomes.push(combine_one(
                            branches
                                .into_iter()
                                .map(|branch| evaluate_clause(branch, collected, mode)),
                        )),
                        Err(unsupported) => outcomes.push(unsupported),
                    },
                    "not" => outcomes.push(invert(evaluate_clause(
                        operand,
                        collected,
                        EvaluationMode::Complete,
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
                            Value::Array(many) => {
                                Some(many.iter().filter_map(Value::as_str).collect())
                            }
                            _ => None,
                        };
                        match declared {
                            Some(types)
                                if types.iter().all(|ty| operand_is_type_string(operand, ty)) =>
                            {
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

fn operand_is_type_string(operand: &Value, _ty: &str) -> bool {
    match operand {
        Value::String(_) => true,
        Value::Array(many) => many.iter().all(Value::is_string),
        _ => false,
    }
}

/// Draft 2020-12 equality: `1` and `1.0` are equal, `-0.0 == 0`, and
/// containers compare element-wise under the same numeric rule.
fn json_schema_eq(left: &Value, right: &Value) -> bool {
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

fn json_numbers_eq(left: &serde_json::Number, right: &serde_json::Number) -> bool {
    if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (left.as_u64(), right.as_u64()) {
        return a == b;
    }
    match (left.as_f64(), right.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => left == right,
    }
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
    rules: Vec<ConditionalRuleEvaluation>,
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
    /// `properties` value constraints, `allOf`/`anyOf`/`oneOf`, and `not`
    /// (evaluated closed-world so an absent waiver key does not deadlock
    /// completeness). Anything else is reported undecided rather than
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
        self.evaluate_obligations(collected, EvaluationMode::Partial).into_outstanding()
    }

    /// Evaluates every obligation of this schema against `collected`
    /// under `mode`, returning the full report including per-rule
    /// traces. Stores only schema keys and pointers -- never values
    /// from `collected`.
    pub fn evaluate_obligations(
        &self,
        collected: &Map<String, Value>,
        mode: EvaluationMode,
    ) -> ObligationReport {
        let base_required = base_required_closure(self.as_value());
        let mut walk = ObligationWalk::default();
        collect_active(self.as_value(), "", collected, mode, &mut walk);

        let satisfied: BTreeSet<String> = walk
            .active_required
            .intersection(&collected.keys().cloned().collect())
            .cloned()
            .collect();
        let missing: BTreeSet<String> = walk
            .active_required
            .difference(&collected.keys().cloned().collect())
            .cloned()
            .collect();

        ObligationReport {
            base_required,
            active_required: walk.active_required,
            satisfied,
            missing,
            undecided: walk.undecided,
            unsupported_conditions: walk.unsupported_conditions,
            rules: walk.rules,
        }
    }

    /// Static inventory of unconditional vs. conditional requirements,
    /// computed without an instance.
    pub fn obligation_summary(&self) -> ObligationSummary {
        let base_required = base_required_closure(self.as_value());
        let mut conditional = BTreeSet::new();
        let mut conditional_rule_count = 0usize;
        scan_conditional(self.as_value(), &mut conditional, &mut conditional_rule_count);
        let conditional_only_required: BTreeSet<String> =
            conditional.difference(&base_required).cloned().collect();
        ObligationSummary {
            base_required,
            conditional_required: conditional,
            conditional_only_required,
            conditional_rule_count,
        }
    }
}

/// Root `required` plus required naming from unconditional `allOf`
/// branches, recursively. A branch carrying `if`/`then`/`else` is
/// conditional and contributes nothing here.
fn base_required_closure(node: &Value) -> BTreeSet<String> {
    let mut required = required_set(Some(node));
    for branch in node.get("allOf").and_then(Value::as_array).into_iter().flatten() {
        if crate::fields::is_conditional_branch(branch) {
            continue;
        }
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
        let condition = evaluate_clause(if_clause, collected, mode);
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
        let applied_required = match outcome {
            ConditionOutcome::Matched => branch_required(node.get("then"), collected, mode),
            ConditionOutcome::Unmatched => branch_required(node.get("else"), collected, mode),
            ConditionOutcome::Undecided => BTreeSet::new(),
        };
        walk.rules.push(ConditionalRuleEvaluation {
            pointer: pointer.to_string(),
            outcome,
            then_required: required_set(node.get("then")),
            else_required: required_set(node.get("else")),
            applied_required,
            absent_gates: absent_gates.clone(),
            unsupported_gates: unsupported_gates.clone(),
        });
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
                walk.undecided.extend(absent_gates);
                walk.undecided.extend(unsupported_gates);
                if has_unsupported_keyword {
                    walk.unsupported_conditions.insert(pointer.to_string());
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

/// Required keys activated by a conditional branch under `collected`,
/// including nested applicators. Pure helper mirroring `collect_active`
/// without recording rules.
fn branch_required(
    branch: Option<&Value>,
    collected: &Map<String, Value>,
    mode: EvaluationMode,
) -> BTreeSet<String> {
    let Some(branch) = branch else {
        return BTreeSet::new();
    };
    let mut required = required_set(Some(branch));

    if let Some(dependent) = branch.get("dependentRequired").and_then(Value::as_object) {
        for (trigger, keys) in dependent {
            if collected.contains_key(trigger)
                && let Some(keys) = keys.as_array()
            {
                required.extend(keys.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    if let Some(dependent) = branch.get("dependentSchemas").and_then(Value::as_object) {
        for (trigger, subschema) in dependent {
            if collected.contains_key(trigger) {
                required.extend(branch_required(Some(subschema), collected, mode));
            }
        }
    }
    if let Some(if_clause) = branch.get("if") {
        match evaluate_clause(if_clause, collected, mode) {
            Condition::Matched => {
                required.extend(branch_required(branch.get("then"), collected, mode))
            }
            Condition::Unmatched => {
                required.extend(branch_required(branch.get("else"), collected, mode))
            }
            Condition::Undecided { .. } => {}
        }
    }
    for nested in branch.get("allOf").and_then(Value::as_array).into_iter().flatten() {
        required.extend(branch_required(Some(nested), collected, mode));
    }
    required
}

/// Static scan for the obligation summary: counts `if` nodes and unions
/// every key required under a conditional context.
fn scan_conditional(node: &Value, conditional: &mut BTreeSet<String>, rule_count: &mut usize) {
    if node.get("if").is_some() {
        *rule_count += 1;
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
    for keyword in ["allOf", "anyOf", "oneOf"] {
        for branch in node.get(keyword).and_then(Value::as_array).into_iter().flatten() {
            scan_conditional(branch, conditional, rule_count);
        }
    }
    if let Some(branch) = node.get("not") {
        scan_conditional(branch, conditional, rule_count);
    }
    for keyword in ["then", "else"] {
        if let Some(branch) = node.get(keyword) {
            scan_conditional(branch, conditional, rule_count);
        }
    }
    if let Some(dependent) = node.get("dependentSchemas").and_then(Value::as_object) {
        for subschema in dependent.values() {
            conditional.extend(collect_required_recursive(subschema));
            scan_conditional(subschema, conditional, rule_count);
        }
    }
}

/// Every `required` key reachable under `node` through applicators.
fn collect_required_recursive(node: &Value) -> BTreeSet<String> {
    let mut required = required_set(Some(node));
    if let Some(dependent) = node.get("dependentRequired").and_then(Value::as_object) {
        for keys in dependent.values() {
            if let Some(keys) = keys.as_array() {
                required.extend(keys.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    for keyword in ["allOf", "anyOf", "oneOf"] {
        for branch in node.get(keyword).and_then(Value::as_array).into_iter().flatten() {
            required.extend(collect_required_recursive(branch));
        }
    }
    if let Some(branch) = node.get("not") {
        required.extend(collect_required_recursive(branch));
    }
    for keyword in ["then", "else"] {
        if let Some(branch) = node.get(keyword) {
            required.extend(collect_required_recursive(branch));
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
    /// Tri-state combinator evaluation: `not`/`anyOf`/`oneOf`
    /// under Kleene logic, unsupported-keyword fail-closed behavior, and
    /// the full obligation report.
    mod combinators {
        use super::*;
        use crate::EvaluationMode;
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

        fn report(doc: &InputSchema, value: serde_json::Value) -> crate::ObligationReport {
            doc.evaluate_obligations(&collected(value), EvaluationMode::Partial)
        }

        #[test]
        fn waiver_absent_key_applies_then_obligations() {
            let doc = waiver_schema();
            let report = report(&doc, json!({ "request_kind": "order" }));

            assert_eq!(report.missing, ["caller_name".to_string()].into());
            assert!(report.undecided.is_empty(), "{report:?}");
            assert_eq!(report.rules.len(), 1);
            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Matched);
            assert_eq!(report.rules[0].applied_required, ["caller_name".to_string()].into());
            assert!(!report.is_complete());
        }

        #[test]
        fn waiver_satisfied_by_collected_then_key() {
            let doc = waiver_schema();
            let report = report(&doc, json!({ "request_kind": "order", "caller_name": "Ada" }));

            assert!(report.is_complete(), "{report:?}");
        }

        #[test]
        fn waiver_present_key_waives_then_obligations() {
            let doc = waiver_schema();
            let report = report(&doc, json!({ "request_kind": "order", "handoff": true }));

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Unmatched);
            assert!(report.is_complete(), "{report:?}");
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
            let report = report(&doc, json!({ "request_kind": "order", "total": 150 }));

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Undecided);
            assert!(report.undecided.contains("total"), "{report:?}");
            assert!(
                report.unsupported_conditions.contains(""),
                "root if pointer recorded: {report:?}"
            );
            assert!(!report.is_complete());
        }

        #[test]
        fn object_level_unsupported_keyword_blocks_completeness() {
            let doc = schema(json!({
                "if": { "minProperties": 1 },
                "then": { "required": ["x"] }
            }));
            let report = report(&doc, json!({}));

            assert!(!report.is_complete(), "{report:?}");
            assert_eq!(report.unsupported_conditions, [String::new()].into());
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
            let report = report(&doc, json!({ "a": 1 }));

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Matched);
            assert_eq!(report.missing, ["c".to_string()].into());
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
            let report = report(&doc, json!({ "a": 1, "b": 2 }));

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Unmatched);
            assert_eq!(report.missing, ["d".to_string()].into());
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
            let report = report(&doc, json!({ "a": 1 }));

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Undecided);
            assert!(report.undecided.contains("b"), "{report:?}");
            assert!(!report.is_complete());
        }

        #[test]
        fn boolean_false_if_applies_else() {
            let doc = schema(json!({
                "if": false,
                "then": { "required": ["x"] },
                "else": { "required": ["y"] }
            }));
            let report = report(&doc, json!({}));

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Unmatched);
            assert_eq!(report.missing, ["y".to_string()].into());
        }

        #[test]
        fn sibling_keywords_in_value_constraint_do_not_stop_at_const() {
            let doc = schema(json!({
                "if": { "properties": { "kind": { "const": "order", "minLength": 99 } } },
                "then": { "required": ["x"] }
            }));
            let report = report(&doc, json!({ "kind": "order" }));

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Undecided);
            assert!(report.rules[0].unsupported_gates.contains("kind"), "{report:?}");
            assert!(!report.is_complete());
        }

        #[test]
        fn complete_mode_absent_gate_fails_required() {
            let doc = waiver_schema();
            let report = doc.evaluate_obligations(
                &collected(json!({ "request_kind": "information" })),
                EvaluationMode::Complete,
            );

            assert_eq!(report.rules[0].outcome, crate::ConditionOutcome::Unmatched);
            assert!(report.rules[0].absent_gates.is_empty(), "{report:?}");
        }

        #[test]
        fn obligation_summary_separates_base_and_conditional() {
            let doc = schema(json!({
                "required": ["issue"],
                "dependentRequired": { "card": ["billing"] },
                "allOf": [{
                    "if": { "required": ["kind"] },
                    "then": { "required": ["caller_name"] },
                    "else": { "required": ["callback_number"] }
                }]
            }));
            let summary = doc.obligation_summary();

            assert_eq!(summary.base_required, ["issue".to_string()].into());
            assert!(summary.conditional_only_required.contains("caller_name"), "{summary:?}");
            assert!(summary.conditional_only_required.contains("callback_number"), "{summary:?}");
            assert!(summary.conditional_only_required.contains("billing"), "{summary:?}");
            assert_eq!(summary.conditional_rule_count, 1);
        }
    }
}
