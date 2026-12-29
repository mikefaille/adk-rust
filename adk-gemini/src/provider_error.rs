//! Closed classification of Google API HTTP and WebSocket error payloads.
//!
//! Provider error bodies can echo API keys, project numbers, correlation IDs,
//! or request text (CWE-532). This module maps envelopes onto closed enums and
//! never retains arbitrary strings from the provider payload.

use serde_json::Value;

/// Closed subset of Google AIP-193 RPC status names emitted in logs and errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleRpcStatus {
    /// Caller lacks permission or a project policy/spend cap denied access.
    PermissionDenied,
    /// Credentials are missing, invalid, or revoked.
    Unauthenticated,
    /// Quota or rate limit exhausted.
    ResourceExhausted,
    /// Request payload failed validation.
    InvalidArgument,
    /// Referenced resource does not exist or expired.
    NotFound,
    /// Request violates resource or billing precondition.
    FailedPrecondition,
    /// Service is temporarily unavailable.
    Unavailable,
    /// Upstream deadline elapsed.
    DeadlineExceeded,
    /// Internal service error.
    Internal,
}

impl GoogleRpcStatus {
    /// Returns the canonical `SCREAMING_SNAKE_CASE` RPC status name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PermissionDenied => "PERMISSION_DENIED",
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::ResourceExhausted => "RESOURCE_EXHAUSTED",
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::NotFound => "NOT_FOUND",
            Self::FailedPrecondition => "FAILED_PRECONDITION",
            Self::Unavailable => "UNAVAILABLE",
            Self::DeadlineExceeded => "DEADLINE_EXCEEDED",
            Self::Internal => "INTERNAL",
        }
    }

    /// Parses a raw status string case-insensitively against the closed set.
    pub fn parse(raw: &str) -> Option<Self> {
        const TABLE: &[(&str, GoogleRpcStatus)] = &[
            ("PERMISSION_DENIED", GoogleRpcStatus::PermissionDenied),
            ("UNAUTHENTICATED", GoogleRpcStatus::Unauthenticated),
            ("RESOURCE_EXHAUSTED", GoogleRpcStatus::ResourceExhausted),
            ("INVALID_ARGUMENT", GoogleRpcStatus::InvalidArgument),
            ("NOT_FOUND", GoogleRpcStatus::NotFound),
            ("FAILED_PRECONDITION", GoogleRpcStatus::FailedPrecondition),
            ("UNAVAILABLE", GoogleRpcStatus::Unavailable),
            ("DEADLINE_EXCEEDED", GoogleRpcStatus::DeadlineExceeded),
            ("INTERNAL", GoogleRpcStatus::Internal),
        ];
        let trimmed = raw.trim();
        TABLE.iter().find(|(name, _)| trimmed.eq_ignore_ascii_case(name)).map(|(_, status)| *status)
    }
}

/// Closed allowlist of Google `ErrorInfo.reason` codes safe to emit in logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleErrorReason {
    /// Monthly/project spend cap entered enforced state.
    SpendCapBreached,
    /// Project billing is disabled or not enabled.
    BillingDisabled,
    /// API key is invalid or revoked.
    ApiKeyInvalid,
    /// API key is restricted from calling this service.
    ApiKeyServiceBlocked,
    /// API key HTTP referrer restriction denied the request.
    ApiKeyHttpReferrerBlocked,
    /// API key IP restriction denied the request.
    ApiKeyIpAddressBlocked,
    /// Rate limit exceeded.
    RateLimitExceeded,
    /// Quota exceeded.
    QuotaExceeded,
}

impl GoogleErrorReason {
    /// Returns the canonical `SCREAMING_SNAKE_CASE` error reason code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpendCapBreached => "SPEND_CAP_BREACHED",
            Self::BillingDisabled => "BILLING_DISABLED",
            Self::ApiKeyInvalid => "API_KEY_INVALID",
            Self::ApiKeyServiceBlocked => "API_KEY_SERVICE_BLOCKED",
            Self::ApiKeyHttpReferrerBlocked => "API_KEY_HTTP_REFERRER_BLOCKED",
            Self::ApiKeyIpAddressBlocked => "API_KEY_IP_ADDRESS_BLOCKED",
            Self::RateLimitExceeded => "RATE_LIMIT_EXCEEDED",
            Self::QuotaExceeded => "QUOTA_EXCEEDED",
        }
    }

    /// Parses a raw `ErrorInfo.reason` string case-insensitively against the closed set.
    pub fn parse(raw: &str) -> Option<Self> {
        const TABLE: &[(&str, GoogleErrorReason)] = &[
            ("SPEND_CAP_BREACHED", GoogleErrorReason::SpendCapBreached),
            ("BILLING_DISABLED", GoogleErrorReason::BillingDisabled),
            ("API_KEY_INVALID", GoogleErrorReason::ApiKeyInvalid),
            ("API_KEY_SERVICE_BLOCKED", GoogleErrorReason::ApiKeyServiceBlocked),
            ("API_KEY_HTTP_REFERRER_BLOCKED", GoogleErrorReason::ApiKeyHttpReferrerBlocked),
            ("API_KEY_IP_ADDRESS_BLOCKED", GoogleErrorReason::ApiKeyIpAddressBlocked),
            ("RATE_LIMIT_EXCEEDED", GoogleErrorReason::RateLimitExceeded),
            ("QUOTA_EXCEEDED", GoogleErrorReason::QuotaExceeded),
        ];
        let trimmed = raw.trim();
        TABLE.iter().find(|(name, _)| trimmed.eq_ignore_ascii_case(name)).map(|(_, reason)| *reason)
    }

    /// Deterministic precedence rank when multiple allowlisted reasons appear.
    ///
    /// Lower values win: spend-cap and billing refusals outrank credential/key
    /// restrictions, which outrank rate-limit and quota exhaustion.
    const fn precedence(self) -> u8 {
        match self {
            Self::SpendCapBreached => 0,
            Self::BillingDisabled => 1,
            Self::ApiKeyInvalid => 2,
            Self::ApiKeyServiceBlocked => 3,
            Self::ApiKeyHttpReferrerBlocked => 4,
            Self::ApiKeyIpAddressBlocked => 5,
            Self::RateLimitExceeded => 6,
            Self::QuotaExceeded => 7,
        }
    }

    /// Returns whichever reason has higher deterministic refusal precedence.
    pub const fn higher_precedence(self, other: Self) -> Self {
        if self.precedence() <= other.precedence() { self } else { other }
    }

    /// Selects the highest-precedence allowlisted `reason` across all `details` entries.
    pub fn select_from_details(details: &[Value]) -> Option<Self> {
        details
            .iter()
            .filter_map(|item| item.get("reason").and_then(Value::as_str).and_then(Self::parse))
            .min_by_key(|reason| reason.precedence())
    }
}

/// Deterministic upstream refusal class for a Google API request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRefusalKind {
    /// Upstream spend cap blocked the project/service.
    SpendCapBreached,
    /// Upstream billing is disabled for the project.
    BillingDisabled,
    /// Upstream rejected credentials or permissions (non-spend-cap/non-billing).
    AuthRejected,
}

impl ProviderRefusalKind {
    /// Returns the stable `snake_case` refusal code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpendCapBreached => "spend_cap_breached",
            Self::BillingDisabled => "billing_disabled",
            Self::AuthRejected => "auth_rejected",
        }
    }
}

/// Sanitized classification extracted from a Google HTTP or WebSocket error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassifiedGoogleError {
    /// HTTP status code when known.
    pub http_status: Option<u16>,
    /// Closed RPC status token when matched.
    pub rpc_status: Option<GoogleRpcStatus>,
    /// Closed `ErrorInfo.reason` (or message-derived spend/billing reason) when matched.
    pub reason: Option<GoogleErrorReason>,
    /// Deterministic refusal classification when applicable.
    pub refusal: Option<ProviderRefusalKind>,
}

fn unwrap_google_error_object(value: &Value) -> Option<&Value> {
    let root = match value {
        Value::Array(items) if items.len() == 1 => &items[0],
        Value::Object(_) => value,
        _ => return None,
    };
    root.get("error")
}

fn detect_message_reason(message: Option<&str>) -> Option<GoogleErrorReason> {
    let lower = message?.to_ascii_lowercase();
    if lower.contains("spend cap") || lower.contains("spending cap") {
        Some(GoogleErrorReason::SpendCapBreached)
    } else if lower.contains("billing")
        && (lower.contains("disabled") || lower.contains("not enabled"))
    {
        Some(GoogleErrorReason::BillingDisabled)
    } else {
        None
    }
}

fn allows_billing_refusal_context(
    http_status: Option<u16>,
    rpc_status: Option<GoogleRpcStatus>,
) -> bool {
    matches!(
        (http_status, rpc_status),
        (_, Some(GoogleRpcStatus::PermissionDenied))
            | (Some(403), None)
            | (Some(403) | None, Some(GoogleRpcStatus::FailedPrecondition))
    )
}

fn parse_http_status_code(value: &Value) -> Option<u16> {
    value
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .or_else(|| {
            value
                .as_str()
                .map(str::trim)
                .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u16>().ok())
        })
        .filter(|&n| (100..=599).contains(&n))
}

impl ClassifiedGoogleError {
    /// Parses a JSON error body (single object or 1-element Google array envelope).
    pub fn parse_envelope(http_status: Option<u16>, body: &str) -> Self {
        let Ok(value) = serde_json::from_str::<Value>(body) else {
            return Self::classify_parts(http_status, None, None, None);
        };
        let Some(err) = unwrap_google_error_object(&value) else {
            return Self::classify_parts(http_status, None, None, None);
        };
        let effective_http_status =
            http_status.or_else(|| err.get("code").and_then(parse_http_status_code));
        let raw_status = err
            .get("status")
            .and_then(Value::as_str)
            .and_then(GoogleRpcStatus::parse)
            .or_else(|| err.get("code").and_then(Value::as_str).and_then(GoogleRpcStatus::parse))
            .map(GoogleRpcStatus::as_str);
        let detail_reason = err
            .get("details")
            .and_then(Value::as_array)
            .and_then(|details| GoogleErrorReason::select_from_details(details));
        let raw_message = err.get("message").and_then(Value::as_str);
        Self::classify_parts(
            effective_http_status,
            raw_status,
            detail_reason.map(GoogleErrorReason::as_str),
            raw_message,
        )
    }

    /// Classifies a WebSocket or structured error frame from its `code` and `message`.
    pub fn classify_code_and_message(code: &str, message: &str) -> Self {
        Self::classify_parts(None, Some(code), Some(code), Some(message))
    }

    /// Classifies already-extracted error parts without retaining untrusted text.
    pub fn classify_parts(
        http_status: Option<u16>,
        raw_status: Option<&str>,
        raw_reason: Option<&str>,
        raw_message: Option<&str>,
    ) -> Self {
        let rpc_status = raw_status.and_then(GoogleRpcStatus::parse);
        let structured_reason = raw_reason.and_then(GoogleErrorReason::parse);
        // Gate only message-derived spend/billing inference on a positive
        // denial/precondition context; explicit allowlisted reasons stand alone.
        let billing_context = allows_billing_refusal_context(http_status, rpc_status);
        let reason = structured_reason.or_else(|| {
            let detected = detect_message_reason(raw_message)?;
            billing_context.then_some(detected)
        });
        let refusal = match reason {
            Some(GoogleErrorReason::SpendCapBreached) => {
                Some(ProviderRefusalKind::SpendCapBreached)
            }
            Some(GoogleErrorReason::BillingDisabled) => Some(ProviderRefusalKind::BillingDisabled),
            Some(
                GoogleErrorReason::ApiKeyInvalid
                | GoogleErrorReason::ApiKeyServiceBlocked
                | GoogleErrorReason::ApiKeyHttpReferrerBlocked
                | GoogleErrorReason::ApiKeyIpAddressBlocked,
            ) => Some(ProviderRefusalKind::AuthRejected),
            _ if matches!(http_status, Some(401 | 403))
                || matches!(
                    rpc_status,
                    Some(GoogleRpcStatus::Unauthenticated | GoogleRpcStatus::PermissionDenied)
                ) =>
            {
                Some(ProviderRefusalKind::AuthRejected)
            }
            _ => None,
        };
        Self { http_status, rpc_status, reason, refusal }
    }

    /// Formats only closed allowlisted fields safe for error strings and logs.
    pub fn sanitized_label(&self) -> String {
        match (self.rpc_status, self.reason) {
            (Some(status), Some(reason)) => {
                format!("status={}, reason={}", status.as_str(), reason.as_str())
            }
            (Some(status), None) => format!("status={}", status.as_str()),
            (None, Some(reason)) => format!("reason={}", reason.as_str()),
            (None, None) => match self.http_status {
                Some(code) => format!("http_status={code}"),
                None => "unknown".to_owned(),
            },
        }
    }
}

/// Extracts `(code, message)` from a Google object or 1-element array error envelope.
///
/// Intended only for caller-facing non-secret validation errors (such as HTTP 400);
/// callers remain responsible for redacting secrets and bounding length.
pub fn extract_error_code_and_message(
    http_status: u16,
    body: &str,
) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return (None, None);
    };
    let Some(err) = unwrap_google_error_object(&value) else {
        return (None, None);
    };
    let raw_code = err.get("code").and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .or_else(|| v.as_u64().map(|n| n.to_string()))
            .or_else(|| v.as_i64().map(|n| n.to_string()))
    });
    let rpc_status = err.get("status").and_then(Value::as_str).and_then(GoogleRpcStatus::parse);
    let http_str = http_status.to_string();
    let code = match (raw_code.as_deref(), rpc_status) {
        (Some(c), Some(status)) if c == http_str => Some(status.as_str().to_owned()),
        (Some(_), _) => raw_code,
        (None, Some(status)) => Some(status.as_str().to_owned()),
        (None, None) => None,
    };
    let message = err.get("message").and_then(Value::as_str).map(str::to_owned);
    (code, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_array_wrapped_spend_cap_without_retaining_untrusted_text() {
        let body = r#"[{"error":{"code":403,"message":"Spend cap breached for project: projects/360365119564 for service: generativelanguage.googleapis.com. Correlation id: -179666217749682416","status":"PERMISSION_DENIED"}}]"#;
        let classified = ClassifiedGoogleError::parse_envelope(Some(403), body);
        assert_eq!(classified.http_status, Some(403));
        assert_eq!(classified.rpc_status, Some(GoogleRpcStatus::PermissionDenied));
        assert_eq!(classified.reason, Some(GoogleErrorReason::SpendCapBreached));
        assert_eq!(classified.refusal, Some(ProviderRefusalKind::SpendCapBreached));
        let label = classified.sanitized_label();
        assert_eq!(label, "status=PERMISSION_DENIED, reason=SPEND_CAP_BREACHED");
        assert!(!label.contains("360365119564"));
        assert!(!label.contains("179666217749682416"));
    }

    #[test]
    fn drops_unknown_uppercase_tokens_and_secrets() {
        let body = r#"{"error":{"code":403,"status":"CUSTOM_SECRET_TOKEN","details":[{"reason":"AIZA_NOT_ALLOWLISTED"}],"message":"bad key AIzaSyLeak123456"}}"#;
        let classified = ClassifiedGoogleError::parse_envelope(Some(403), body);
        assert_eq!(classified.rpc_status, None);
        assert_eq!(classified.reason, None);
        assert_eq!(classified.refusal, Some(ProviderRefusalKind::AuthRejected));
        assert_eq!(classified.sanitized_label(), "http_status=403");
    }

    #[test]
    fn classifies_billing_disabled_and_ignores_spend_cap_on_http_400() {
        let billing = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Billing is disabled on project 123"}}"#;
        let classified = ClassifiedGoogleError::parse_envelope(Some(403), billing);
        assert_eq!(classified.reason, Some(GoogleErrorReason::BillingDisabled));
        assert_eq!(classified.refusal, Some(ProviderRefusalKind::BillingDisabled));

        let bad_req = r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Spend cap parameter unsupported"}}"#;
        let c400 = ClassifiedGoogleError::parse_envelope(Some(400), bad_req);
        assert_eq!(c400.reason, None);
        assert_eq!(c400.refusal, None);
        assert_eq!(
            extract_error_code_and_message(400, bad_req),
            (
                Some("INVALID_ARGUMENT".to_owned()),
                Some("Spend cap parameter unsupported".to_owned())
            )
        );
    }

    #[test]
    fn classifies_ws_code_and_message() {
        let ws_cap = ClassifiedGoogleError::classify_code_and_message(
            "PERMISSION_DENIED",
            "Spend cap breached for project: projects/360365119564",
        );
        assert_eq!(ws_cap.refusal, Some(ProviderRefusalKind::SpendCapBreached));
        assert_eq!(ws_cap.sanitized_label(), "status=PERMISSION_DENIED, reason=SPEND_CAP_BREACHED");

        let ws_auth = ClassifiedGoogleError::classify_code_and_message(
            "unauthenticated",
            "token AIzaSySecretValue expired",
        );
        assert_eq!(ws_auth.refusal, Some(ProviderRefusalKind::AuthRejected));
        assert_eq!(ws_auth.sanitized_label(), "status=UNAUTHENTICATED");

        let ws_invalid = ClassifiedGoogleError::classify_code_and_message(
            "INVALID_ARGUMENT",
            "Spend cap parameter not supported",
        );
        assert_eq!(ws_invalid.reason, None);
        assert_eq!(ws_invalid.refusal, None);
        assert_eq!(ws_invalid.sanitized_label(), "status=INVALID_ARGUMENT");

        let ws_unrecognized = ClassifiedGoogleError::classify_code_and_message(
            "invalid_request",
            "Spend cap parameter not supported",
        );
        assert_eq!(ws_unrecognized.rpc_status, None);
        assert_eq!(ws_unrecognized.reason, None);
        assert_eq!(ws_unrecognized.refusal, None);
        assert_eq!(ws_unrecognized.sanitized_label(), "unknown");
    }

    #[test]
    fn scans_all_detail_entries_and_classifies_http_400_api_key_invalid() {
        let multi_details = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"UNKNOWN_METADATA_REASON"},{"reason":"SPEND_CAP_BREACHED"}]}}"#;
        let cap = ClassifiedGoogleError::parse_envelope(Some(403), multi_details);
        assert_eq!(cap.reason, Some(GoogleErrorReason::SpendCapBreached));
        assert_eq!(cap.refusal, Some(ProviderRefusalKind::SpendCapBreached));

        let bad_key_400 = r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}],"message":"API key not valid: AIzaSyLeak123456"}}"#;
        let invalid_key = ClassifiedGoogleError::parse_envelope(Some(400), bad_key_400);
        assert_eq!(invalid_key.rpc_status, Some(GoogleRpcStatus::InvalidArgument));
        assert_eq!(invalid_key.reason, Some(GoogleErrorReason::ApiKeyInvalid));
        assert_eq!(invalid_key.refusal, Some(ProviderRefusalKind::AuthRejected));
        assert_eq!(
            invalid_key.sanitized_label(),
            "status=INVALID_ARGUMENT, reason=API_KEY_INVALID"
        );
    }

    #[test]
    fn detail_reason_precedence_is_order_independent_and_independent_of_message_context() {
        let quota_first = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"QUOTA_EXCEEDED"},{"reason":"SPEND_CAP_BREACHED"}]}}"#;
        let cap_first = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"SPEND_CAP_BREACHED"},{"reason":"QUOTA_EXCEEDED"}]}}"#;
        for body in [quota_first, cap_first] {
            let classified = ClassifiedGoogleError::parse_envelope(Some(403), body);
            assert_eq!(classified.reason, Some(GoogleErrorReason::SpendCapBreached));
            assert_eq!(classified.refusal, Some(ProviderRefusalKind::SpendCapBreached));
        }

        let key_vs_billing_1 = r#"{"error":{"code":403,"details":[{"reason":"API_KEY_INVALID"},{"reason":"BILLING_DISABLED"}]}}"#;
        let key_vs_billing_2 = r#"{"error":{"code":403,"details":[{"reason":"BILLING_DISABLED"},{"reason":"API_KEY_INVALID"}]}}"#;
        for body in [key_vs_billing_1, key_vs_billing_2] {
            let classified = ClassifiedGoogleError::parse_envelope(Some(403), body);
            assert_eq!(classified.reason, Some(GoogleErrorReason::BillingDisabled));
            assert_eq!(classified.refusal, Some(ProviderRefusalKind::BillingDisabled));
        }

        let cap_vs_billing_1 = r#"{"error":{"code":403,"details":[{"reason":"BILLING_DISABLED"},{"reason":"SPEND_CAP_BREACHED"}]}}"#;
        let cap_vs_billing_2 = r#"{"error":{"code":403,"details":[{"reason":"SPEND_CAP_BREACHED"},{"reason":"BILLING_DISABLED"}]}}"#;
        for body in [cap_vs_billing_1, cap_vs_billing_2] {
            let classified = ClassifiedGoogleError::parse_envelope(Some(403), body);
            assert_eq!(classified.reason, Some(GoogleErrorReason::SpendCapBreached));
            assert_eq!(classified.refusal, Some(ProviderRefusalKind::SpendCapBreached));
        }

        let quota_vs_key_1 = r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","details":[{"reason":"QUOTA_EXCEEDED"},{"reason":"API_KEY_INVALID"}]}}"#;
        let quota_vs_key_2 = r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"},{"reason":"QUOTA_EXCEEDED"}]}}"#;
        for body in [quota_vs_key_1, quota_vs_key_2] {
            let classified = ClassifiedGoogleError::parse_envelope(Some(400), body);
            assert_eq!(classified.reason, Some(GoogleErrorReason::ApiKeyInvalid));
            assert_eq!(classified.refusal, Some(ProviderRefusalKind::AuthRejected));
        }

        // Explicit allowlisted details[].reason still classifies without a denial/precondition status.
        let explicit_without_context = r#"{"error":{"code":"invalid_request","details":[{"reason":"SPEND_CAP_BREACHED"}],"message":"projects/123"}}"#;
        let explicit = ClassifiedGoogleError::parse_envelope(None, explicit_without_context);
        assert_eq!(explicit.rpc_status, None);
        assert_eq!(explicit.reason, Some(GoogleErrorReason::SpendCapBreached));
        assert_eq!(explicit.refusal, Some(ProviderRefusalKind::SpendCapBreached));

        assert_eq!(
            GoogleErrorReason::QuotaExceeded.higher_precedence(GoogleErrorReason::SpendCapBreached),
            GoogleErrorReason::SpendCapBreached
        );
        assert_eq!(
            GoogleErrorReason::SpendCapBreached.higher_precedence(GoogleErrorReason::QuotaExceeded),
            GoogleErrorReason::SpendCapBreached
        );
    }

    #[test]
    fn unrecognized_status_does_not_mask_allowlisted_code_and_infers_envelope_http_status() {
        let masked = r#"{"error":{"status":"CUSTOM","code":"PERMISSION_DENIED","message":"denied secret123"}}"#;
        let classified = ClassifiedGoogleError::parse_envelope(None, masked);
        assert_eq!(classified.http_status, None);
        assert_eq!(classified.rpc_status, Some(GoogleRpcStatus::PermissionDenied));
        assert_eq!(classified.refusal, Some(ProviderRefusalKind::AuthRejected));
        assert_eq!(classified.sanitized_label(), "status=PERMISSION_DENIED");

        let int_403 =
            r#"{"error":{"code":403,"message":"Spend cap breached for project: projects/123"}}"#;
        let c_int = ClassifiedGoogleError::parse_envelope(None, int_403);
        assert_eq!(c_int.http_status, Some(403));
        assert_eq!(c_int.reason, Some(GoogleErrorReason::SpendCapBreached));
        assert_eq!(c_int.refusal, Some(ProviderRefusalKind::SpendCapBreached));

        let str_403 = r#"{"error":{"code":" 403 ","message":"denied"}}"#;
        let c_str = ClassifiedGoogleError::parse_envelope(None, str_403);
        assert_eq!(c_str.http_status, Some(403));
        assert_eq!(c_str.refusal, Some(ProviderRefusalKind::AuthRejected));

        for bad_code in [r#""+403""#, r#""0403""#, "403.0", "true"] {
            let body = format!(r#"{{"error":{{"code":{bad_code},"message":"custom"}}}}"#);
            let c = ClassifiedGoogleError::parse_envelope(None, &body);
            assert_eq!(c.http_status, None, "unexpected http_status for code={bad_code}");
            assert_eq!(c.refusal, None, "unexpected refusal for code={bad_code}");
        }

        // Caller-supplied HTTP status takes precedence over envelope err.code.
        let override_body = r#"{"error":{"code":403,"status":"INVALID_ARGUMENT","message":"bad"}}"#;
        let c_400 = ClassifiedGoogleError::parse_envelope(Some(400), override_body);
        assert_eq!(c_400.http_status, Some(400));
        assert_eq!(c_400.rpc_status, Some(GoogleRpcStatus::InvalidArgument));
        assert_eq!(c_400.refusal, None);
    }
}
