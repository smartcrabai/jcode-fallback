//! Backend-independent failure classification.

/// Bytes before a status code that may carry a marker making it an HTTP status.
const STATUS_MARKER_WINDOW: usize = 24;

/// Markers that turn a bare number into an HTTP status code.
const STATUS_MARKERS: &[&str] = &["http", "status", "code", "error", "returned", "upstream"];

/// Status codes another model cannot fix, so they never become a
/// [`RetryClass::ClientError`]: `429` is a wait, `401` / `403` / `407` are
/// credential and permission failures, and `408` is a path timeout classified
/// as a network error.
const NON_CLIENT_4XX: &[&str] = &["401", "403", "407", "408", "429"];

/// Wordings that make a failure permanent: neither waiting nor another model
/// changes the outcome, so text containing one is never classified as
/// retryable.
const PERMANENT_MARKERS: &[&str] = &[
    "invalid_request",
    "invalid request",
    "invalid_api_key",
    "invalid api key",
    "authentication",
    "unauthorized",
    "forbidden",
    "permission denied",
    "not found",
    "insufficient",
];

/// Provider stop messages for exhausted context/output budgets are not
/// transient rate limits, even when the backend reports `LimitReached`.
const NON_RETRYABLE_LIMIT_MARKERS: &[&str] = &[
    "context limit",
    "context length",
    "context window",
    "too long",
    "max_tokens",
    "max_output_tokens",
    "max_completion_tokens",
    "max output tokens",
    "maximum output tokens",
    "output token limit",
    "output tokens exhausted",
    "provider stopped with length",
    "output may be incomplete",
];

/// Wordings that name the *model* as the defect rather than the request: the
/// provider has no such model, so every later turn must avoid it too.
///
/// Matched against [`provider_head`] only, never the appended child stderr.
/// Generic `unsupported model` is excluded because it can also spell a
/// refused parameter (`unsupported model parameter: 'temperature'`). The
/// `OpenAI` provider's more specific `unsupported OpenAI model` wording is
/// unambiguous and may be classified as a missing model.
const MODEL_MISSING_MARKERS: &[&str] = &[
    "model_not_supported",
    "model not supported",
    "model is not supported",
    "unsupported openai model",
    // jcode routes a spent subscription to a different provider, which then
    // answers for the requested model in the original provider's name.
    "unsupported_api_for_model",
    "not accessible via",
    "model_not_found",
    "model not found",
    "not_found_error",
    "requested entity was not found",
    "unknown model",
    "model does not exist",
    "no such model",
    "not a valid model",
];

/// Provider-side failure wordings (HTTP 5xx and its prose equivalents).
const SERVER_MARKERS: &[&str] = &[
    "overloaded",
    "internal server error",
    "bad gateway",
    "service unavailable",
    "gateway timeout",
];

/// Transport failure wordings. Deliberately phrase-level: a bare `timeout` or
/// `terminated` also occurs in permanent diagnostics.
const NETWORK_MARKERS: &[&str] = &[
    "connection refused",
    "connection reset",
    "connection closed",
    "connection aborted",
    "connection terminated",
    "econnrefused",
    "econnreset",
    "etimedout",
    "socket hang up",
    "broken pipe",
    "network error",
    "fetch failed",
    "error sending request",
    "name resolution",
    "dns error",
    "stream terminated",
    "timed out",
];

/// Why a failed turn is worth retrying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    /// Provider rate / usage limit (HTTP 429 and the limit wordings).
    RateLimit,
    /// Provider-side failure (HTTP 5xx, "overloaded", "service unavailable").
    ServerError,
    /// Request-side refusal (HTTP 4xx other than 429, 401, 403, 407 and 408;
    /// see [`classify_retryable`]): only another model can help, and it is the
    /// one class that never cools down the model it leaves behind, because a
    /// refused request says nothing about the model's health.
    ClientError,
    /// The provider answered, but does not have this model at all
    /// (`model_not_supported`, `404 model_not_found`). Switch-only like
    /// [`RetryClass::ClientError`] — yet here the model *is* the defect, so it
    /// cools down and later turns stop re-selecting it.
    ModelMissing,
    /// Transport failure (connection reset, timeout, terminated stream), and
    /// HTTP 408: the path failed rather than the request being refused. Like
    /// every class but [`RetryClass::ClientError`], an abandoned model cools
    /// down.
    Network,
    /// The backend could not dispatch the model reference at all, so only
    /// another model can help.
    ModelUnusable,
    /// A transient subprocess launch failure before any child could run.
    LaunchUnavailable,
}

impl RetryClass {
    /// Sentence-leading label for progress notices.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            RetryClass::RateLimit => "Rate limit",
            RetryClass::ServerError => "Server error",
            RetryClass::ClientError => "Client error",
            RetryClass::ModelMissing => "Missing model",
            RetryClass::Network => "Network error",
            RetryClass::ModelUnusable => "Unusable model",
            RetryClass::LaunchUnavailable => "Backend did not start",
        }
    }

    /// Whether leaving a model behind for this class makes the model itself
    /// suspect, so the caller should start a cooldown for it in a
    /// [`CooldownTable`](crate::CooldownTable).
    ///
    /// `false` for [`RetryClass::ClientError`] (a refused request says nothing
    /// about the model) and [`RetryClass::LaunchUnavailable`] (the model was
    /// never reached).
    #[must_use]
    pub fn cools_down(self) -> bool {
        !matches!(
            self,
            RetryClass::ClientError | RetryClass::LaunchUnavailable
        )
    }
}

/// Whether `lower` carries a provider context/output exhaustion stop.
///
/// Checked against [`provider_head`] for backend-reported limits so an
/// unrelated child stderr line cannot suppress a genuine rate-limit retry.
fn is_non_retryable_limit(lower: &str) -> bool {
    NON_RETRYABLE_LIMIT_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Whether `lower` (already lowercased) carries a permanent-failure wording.
fn is_permanent(lower: &str) -> bool {
    NON_RETRYABLE_LIMIT_MARKERS
        .iter()
        .chain(PERMANENT_MARKERS)
        .any(|marker| lower.contains(marker))
}

/// Whether `lower` (already lowercased) reports that the provider does not
/// have this model, rather than refusing this request. The reference itself is
/// the defect: neither waiting nor re-sending helps, and no later turn should
/// pick the model again.
///
/// Takes the [`provider_head`] of the failure text, not the whole of it.
fn is_model_missing(head: &str) -> bool {
    MODEL_MISSING_MARKERS
        .iter()
        .any(|marker| head.contains(marker))
}

/// The provider's own error text: everything before the child-process stderr
/// tail the jcode backend appends (`\njcode stderr:\n…`).
///
/// Up to 64 lines of arbitrary child logging travel in that tail, including
/// lines about other models and other turns, so it must never decide *which
/// model* a failure is about. The status-code rules guard the same hazard by
/// checking 4xx last; a wording cannot be ordered out of reach that way, so it
/// is scoped instead.
#[must_use]
pub fn provider_head(lower: &str) -> &str {
    lower
        .find(" stderr:\n")
        .map_or(lower, |at| &lower[..lower[..at].rfind('\n').unwrap_or(0)])
}

/// The provider limit wordings: [`is_rate_limited`] — so SDK callers retry
/// exactly what command callers retry — plus subscription-window phrasings.
fn is_limit_wording(lower: &str) -> bool {
    is_rate_limited(lower) || lower.contains("usage limit") || lower.contains("session limit")
}

/// Return true if `stderr` indicates a rate-limit error.
#[must_use]
pub fn is_rate_limited(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("rate limit")
        || lower
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|word| word == "429")
        || lower.contains("too many requests")
        || lower.contains("ratelimit")
}

/// Whether a backend must report `text` as a retryable limit rather than a
/// plain error.
///
/// The single definition behind the jcode SDK's limit classification: the
/// limit wordings, plus the `overloaded` capacity refusal provider runtimes
/// report in place of a 5xx. A permanent failure never qualifies, however
/// limit-like the rest of the text reads.
#[must_use]
pub fn is_limit_message(text: &str) -> bool {
    let lower = text.to_lowercase();
    !is_permanent(&lower) && (is_limit_wording(&lower) || lower.contains("overloaded"))
}

/// Classify an error message, returning `None` for permanent failures
/// (authentication, invalid request, context/output exhaustion) which name no
/// HTTP status code and must never be retried.
///
/// Unifies [`is_rate_limited`] and the jcode SDK's limit wordings
/// ([`is_limit_message`]), and extends them with the 5xx, network and 4xx
/// conditions that are also retried.
/// The per-status rules, authoritative for this module:
///
/// - `429` is [`RetryClass::RateLimit`]: a wait, not a refusal.
/// - `401`, `403` and `407` never become retryable — no other model can supply
///   credentials the run does not have, so they fall through to the permanent
///   wordings, which is where credential and permission failures belong.
/// - `408` is [`RetryClass::Network`]: a request timeout is the path failing
///   rather than the request being refused.
/// - every other 4xx is [`RetryClass::ClientError`]; see
///   [`next_action`](crate::next_action) for what that class does.
/// - a failure whose provider text names the model itself as absent
///   (`400 model_not_supported`, `404 model_not_found`) is
///   [`RetryClass::ModelMissing`] rather than a client error. It is checked
///   after the limit, 408, 5xx and network rules — which keep winning — and
///   before the bare 4xx fallthrough, so it never turns a throttled or
///   unreachable provider into a dead model. It does override the permanent
///   wordings, which is how `invalid_request_error: model not found` reaches
///   the next chain entry instead of failing the step.
///
/// The order matters, and the bare 4xx check is deliberately **last**. The
/// text classified here is not a clean provider status line: the jcode backend
/// appends a tail of the process's stderr to it, so a Node stack frame
/// (`at fetch (node:internal/errors:496:11)`) or a `retry-after-ms: 400` hint
/// travels with the real error. Checking 4xx early let such a number hijack
/// `429 Too Many Requests` into a client error, which never waits and never
/// re-sends. The unambiguous wordings therefore win first, and only text that
/// names nothing else falls through to the client-error class.
///
/// A named 4xx status still wins over permanent request wordings: `400
/// invalid_request: context length exceeded` is the provider refusing *this*
/// model's request, which the next entry of the fallback chain may well
/// accept. A permanent wording without a status code (`unknown option
/// '--effort'`) stays `None`, unless it also names the model as absent.
#[must_use]
pub fn classify_retryable(text: &str) -> Option<RetryClass> {
    classify_retryable_lower(&text.to_lowercase())
}

#[must_use]
pub fn is_auth_failure(text: &str) -> bool {
    let lower = text.to_lowercase();
    ["401", "403", "407"]
        .iter()
        .any(|code| has_status_code(&lower, code))
        || [
            "invalid_api_key",
            "invalid api key",
            "authentication",
            "unauthorized",
            "forbidden",
            "permission denied",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Classify `lower`, which must already be lowercased.
fn classify_retryable_lower(lower: &str) -> Option<RetryClass> {
    let client_status = first_client_status_code(lower);
    let head = provider_head(lower);
    let model_missing = is_model_missing(head);
    if is_permanent(lower) && client_status.is_none() && !model_missing {
        return None;
    }
    if is_limit_wording(lower) {
        return Some(RetryClass::RateLimit);
    }
    if has_status_code(lower, "408") {
        return Some(RetryClass::Network);
    }
    if SERVER_MARKERS.iter().any(|marker| lower.contains(marker))
        || first_server_status_code(lower).is_some()
    {
        return Some(RetryClass::ServerError);
    }
    if NETWORK_MARKERS.iter().any(|marker| lower.contains(marker)) {
        return Some(RetryClass::Network);
    }
    if model_missing {
        return Some(RetryClass::ModelMissing);
    }
    client_status.map(|_| RetryClass::ClientError)
}

/// Classify a backend-reported limit without retrying exhausted context/output
/// stops as rate limits.
#[must_use]
pub fn classify_limited_message(text: &str) -> Option<RetryClass> {
    let lower = text.to_lowercase();
    if is_non_retryable_limit(provider_head(&lower)) {
        return None;
    }
    Some(classify_retryable_lower(&lower).unwrap_or(RetryClass::RateLimit))
}

/// Return the first standalone HTTP status code named in `lower` that starts
/// with `leading` and is not in `excluded`.
fn first_status_code<'t>(lower: &'t str, leading: char, excluded: &[&str]) -> Option<&'t str> {
    lower.char_indices().find_map(|(at, ch)| {
        if ch != leading {
            return None;
        }
        let code = lower.get(at..at + 3)?;
        (!excluded.contains(&code)
            && code.as_bytes()[1..].iter().all(u8::is_ascii_digit)
            && has_status_code(lower, code))
        .then_some(code)
    })
}

/// Return the first standalone HTTP 5xx status code named in `lower`.
fn first_server_status_code(lower: &str) -> Option<&str> {
    first_status_code(lower, '5', &[])
}

/// Return the first standalone 4xx status code in `lower` outside
/// [`NON_CLIENT_4XX`].
fn first_client_status_code(lower: &str) -> Option<&str> {
    first_status_code(lower, '4', NON_CLIENT_4XX)
}

/// Whether `code` occurs as a standalone number preceded, within
/// [`STATUS_MARKER_WINDOW`] bytes, by a marker that makes it an HTTP status.
/// Keeps `max_tokens: 5000` and `context length 500000` out of the retryable
/// classes.
///
/// Two shapes are rejected even when a marker precedes them, because the
/// jcode backend appends process stderr to the failure text and both occur
/// there next to the word `error`:
///
/// - a source position, `code` followed by `:` and another digit —
///   `at fetch (node:internal/errors:496:11)` names line 496, column 11;
/// - a URL port, `code` preceded by `:` and followed by `/` —
///   `https://api.example.com:443/v1/messages`.
///
/// `status 404: not found` and `HTTP/1.1 400 bad request` keep matching: a
/// colon followed by a space is punctuation, not a column number.
fn has_status_code(lower: &str, code: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(code) {
        let at = from + rel;
        let end = at + code.len();
        let before = (at > 0).then(|| bytes[at - 1]);
        let after = bytes.get(end).copied();
        let source_position =
            after == Some(b':') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
        let url_port = before == Some(b':') && after == Some(b'/');
        let standalone = before.is_none_or(|b| !b.is_ascii_alphanumeric())
            && after.is_none_or(|b| !b.is_ascii_alphanumeric());
        if standalone && !source_position && !url_port && !is_delay_value(&lower[..at]) {
            let mut start = at.saturating_sub(STATUS_MARKER_WINDOW);
            while !lower.is_char_boundary(start) {
                start += 1;
            }
            if STATUS_MARKERS
                .iter()
                .any(|marker| lower[start..at].contains(marker))
            {
                return true;
            }
        }
        from = end;
    }
    false
}

/// Whether the text before a number names it as a wait duration (a
/// `Retry-After` value or "reset in N"), which is never an HTTP status.
fn is_delay_value(prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches([' ', ':', '=', '"']);
    [
        "retry-after",
        "retry_after",
        "retry after",
        "retry-after-ms",
        "retry_after_ms",
        "reset in",
    ]
    .iter()
    .any(|marker| prefix.ends_with(marker))
}

/// Whether an error message itself names a rate limit: the limit wordings,
/// or `429` in a status position. Error data and reset durations are not
/// consulted, so an unrelated number cannot authorize a model switch.
#[must_use]
pub fn names_rate_limit(message: &str) -> bool {
    let lower = message.to_lowercase();
    !is_permanent(&lower)
        && ([
            "rate limit",
            "ratelimit",
            "too many requests",
            "usage limit",
            "session limit",
        ]
        .iter()
        .any(|wording| lower.contains(wording))
            || lower.starts_with("429")
            || has_status_code(&lower, "429"))
}

/// Notice detail for a model switch: the HTTP status code that produced
/// `class` (the `429` of `Warning: Fallback: a -> b (429, attempt 2/5)`), or
/// the class label when the text names none. The code must agree with the
/// class, because the text may name several: a [`RetryClass::ClientError`]
/// reports its own 4xx even when an `(upstream 503)` aside follows.
#[must_use]
pub fn failure_detail(class: RetryClass, text: &str) -> String {
    let lower = text.to_lowercase();
    let code = match class {
        RetryClass::RateLimit => has_status_code(&lower, "429").then_some("429"),
        RetryClass::ServerError => first_server_status_code(&lower),
        RetryClass::ClientError | RetryClass::ModelMissing => first_client_status_code(&lower),
        RetryClass::Network => has_status_code(&lower, "408").then_some("408"),
        RetryClass::ModelUnusable | RetryClass::LaunchUnavailable => None,
    };
    code.map_or_else(|| class.label().to_lowercase(), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_classes_cover_limits_server_errors_and_network_failures() {
        for (message, expected) in [
            ("API Error: 429 rate limit exceeded", RetryClass::RateLimit),
            ("Too Many Requests", RetryClass::RateLimit),
            ("5-hour session limit reached", RetryClass::RateLimit),
            ("you hit your usage limit", RetryClass::RateLimit),
            ("HTTP 500 while calling the API", RetryClass::ServerError),
            ("upstream returned 502", RetryClass::ServerError),
            ("status 503", RetryClass::ServerError),
            ("Error: 504 gateway timeout", RetryClass::ServerError),
            (
                "Provider returned: overloaded_error",
                RetryClass::ServerError,
            ),
            ("service unavailable", RetryClass::ServerError),
            ("connection refused", RetryClass::Network),
            ("socket hang up", RetryClass::Network),
            ("fetch failed", RetryClass::Network),
            ("stream terminated", RetryClass::Network),
            ("request timed out", RetryClass::Network),
            (
                "Error: command error: Internal: Failed to send request to OpenAI API: error sending request for url (https://chatgpt.com/backend-api/codex/responses): client error (SendRequest): http2 error: stream error received: unspecific protocol error detected",
                RetryClass::Network,
            ),
        ] {
            assert_eq!(classify_retryable(message), Some(expected), "for {message}");
        }
    }

    #[test]
    fn server_status_detail_includes_any_retryable_5xx_code() {
        assert_eq!(
            failure_detail(RetryClass::ServerError, "HTTP status 501"),
            "501"
        );
    }

    #[test]
    fn retryable_classes_cover_client_errors_except_rate_limits() {
        for (message, expected) in [
            ("API Error: HTTP 400 bad request", RetryClass::ClientError),
            ("status 404 model_not_found", RetryClass::ModelMissing),
            ("upstream returned 413", RetryClass::ClientError),
            // A named 4xx beats the permanent wordings: another model may
            // accept the request the provider just refused.
            (
                "API Error: 400 invalid_request: context length exceeded",
                RetryClass::ClientError,
            ),
            // 429 stays a rate limit, whatever else the text says.
            ("HTTP status 429", RetryClass::RateLimit),
            ("API Error: 429 rate limit exceeded", RetryClass::RateLimit),
        ] {
            assert_eq!(classify_retryable(message), Some(expected), "for {message}");
        }
    }

    #[test]
    fn credential_and_permission_statuses_are_never_retryable() {
        for message in [
            // Given a credential or permission failure, no other model can
            // supply what the run is missing. None of these carries a
            // permanent wording, so only the excluded-code list keeps them
            // out of the client-error class.
            "HTTP status 401",
            "upstream returned 403",
            "status 407",
        ] {
            assert_eq!(classify_retryable(message), None, "for {message}");
        }
    }

    #[test]
    fn request_timeout_status_is_a_network_failure() {
        // Given a 408, the path timed out rather than the request being
        // refused, so it joins the transport failures rather than the 4xx.
        assert_eq!(
            classify_retryable("API Error: HTTP 408 request timeout"),
            Some(RetryClass::Network)
        );
    }

    #[test]
    fn appended_stderr_numbers_do_not_hijack_the_named_status() {
        // The jcode backend appends a stderr tail to the failure text, so a
        // Node stack frame and a `retry-after-ms` hint travel with the real
        // status. Neither may demote the failure to a client error, which
        // would stop the run waiting out a 429 or a 5xx.
        for (message, expected) in [
            (
                "API Error: 429 Too Many Requests\njcode stderr:\nat fetch (node:internal/errors:496:11)",
                RetryClass::RateLimit,
            ),
            (
                "Error: 500 internal server error, retry-after-ms: 400",
                RetryClass::ServerError,
            ),
        ] {
            assert_eq!(classify_retryable(message), Some(expected), "for {message}");
        }
    }

    #[test]
    fn source_positions_and_url_ports_are_not_status_codes() {
        // Both shapes sit within a marker window of the word `error`, so only
        // their punctuation tells them apart from a real status.
        assert!(!has_status_code(
            "fetch failed: https://api.example.com:443/v1/messages",
            "443"
        ));
        assert!(!has_status_code(
            "uncaught error at /app/errors.js:404:17",
            "404"
        ));
        assert_eq!(
            classify_retryable("fetch failed: https://api.example.com:443/v1/messages"),
            Some(RetryClass::Network)
        );

        // The wordings a provider really uses keep classifying as before.
        for message in ["status 404: not found", "HTTP/1.1 400 bad request"] {
            assert_eq!(
                classify_retryable(message),
                Some(RetryClass::ClientError),
                "for {message}"
            );
        }
    }

    #[test]
    fn client_status_detail_names_the_refused_code() {
        assert_eq!(
            failure_detail(RetryClass::ClientError, "API Error: HTTP 400 bad request"),
            "400"
        );
        assert_eq!(
            failure_detail(RetryClass::ModelMissing, "status 404 model_not_found"),
            "404"
        );
        // The notice must name the code that produced the class, not a 5xx
        // the provider mentioned in passing.
        assert_eq!(
            failure_detail(
                RetryClass::ClientError,
                "API Error: 400 bad request (upstream 503)"
            ),
            "400"
        );
    }

    #[test]
    fn request_timeout_detail_names_the_status_not_the_class() {
        assert_eq!(
            failure_detail(RetryClass::Network, "API Error: HTTP 408 request timeout"),
            "408"
        );
        // A transport failure that names no status still falls back to the
        // class label.
        assert_eq!(
            failure_detail(RetryClass::Network, "socket hang up"),
            "network error"
        );
    }

    #[test]
    fn client_error_classification_needs_a_real_status_code() {
        for message in [
            // Permanent wordings without a status code stay permanent.
            "invalid request: the model does not support tools",
            "error: unknown option '--effort'",
            // Numbers that only look like status codes are not statuses.
            "max_tokens: 5000 is above the model maximum",
            "context length 500000 exceeded",
            "model claude-opus-4-6 refused the 400 token continuation",
        ] {
            assert_eq!(classify_retryable(message), None, "for {message}");
        }
    }

    #[test]
    fn context_and_output_exhaustion_limits_are_not_retried_as_rate_limits() {
        for message in [
            "Context limit exceeded after 3 compaction retries",
            "The provider stopped with max_tokens after automatic continuation attempts were exhausted. Output may be incomplete.",
            "The provider stopped with length after automatic continuation attempts were exhausted. Output may be incomplete.",
            "max_output_tokens exhausted",
        ] {
            assert!(!is_limit_message(message), "expected non-limit: {message}");
            assert_eq!(classify_retryable(message), None, "for {message}");
            assert_eq!(classify_limited_message(message), None, "for {message}");
        }

        assert_eq!(
            classify_limited_message("HTTP 429 Too Many Requests"),
            Some(RetryClass::RateLimit)
        );
    }

    #[test]
    fn provider_missing_model_errors_use_v088_formats() {
        for message in [
            "anthropic api error (404 not found): {\"type\":\"error\",\"error\":{\"type\":\"not_found_error\",\"message\":\"claude fable 5 is not available. please use opus 4.8.\"}}",
            "OpenAI-compatible chat request failed\n  model: openai/gpt-missing\n  status: 404 Not Found\n  response: {\"error\":{\"code\":\"model_not_found\",\"message\":\"The requested model was not found\"}}",
            "Gemini request generateContent failed (HTTP 404 Not Found): {\"error\":{\"status\":\"NOT_FOUND\",\"message\":\"Requested entity was not found.\"}}",
        ] {
            assert_eq!(
                classify_retryable(message),
                Some(RetryClass::ModelMissing),
                "for {message}"
            );
        }
    }

    #[test]
    fn retry_classification_rejects_permanent_failures() {
        for message in [
            "authentication_error: invalid API key",
            "invalid_request_error: unsupported parameter 'reasoning'",
            "context length exceeded: 500000 tokens > limit",
            "max_tokens must be <= 5000",
            "Context limit exceeded after 3 compaction retries",
            "The provider stopped with length after automatic continuation attempts were exhausted. Output may be incomplete.",
            "insufficient credit balance",
            // A permanent failure whose text also carries a status code and a
            // transport-looking word must stay permanent.
            "invalid_request_error: max_tokens 500 exceeds the limit",
            "authentication timed out while refreshing the OAuth token",
            "invalid request: error sending request",
            "tool call terminated: invalid arguments",
        ] {
            assert_eq!(classify_retryable(message), None, "for {message}");
        }
    }

    #[test]
    fn limit_messages_are_one_shared_predicate_for_sdk_backends() {
        for message in [
            "API Error: 429 Rate Limit exceeded",
            "usage limit reached",
            "Too Many Requests",
            "5-hour session limit reached",
            // The transient capacity refusal, retryable on both backends.
            "Provider returned: overloaded_error",
        ] {
            assert!(is_limit_message(message), "expected limit: {message}");
        }
        for message in [
            "invalid_request_error: model not found",
            "authentication_error: invalid API key",
            "prompt is too long: 250000 tokens > 200000 maximum",
            "error: unknown option '--effort'",
            "HTTP 503 service unavailable",
        ] {
            assert!(!is_limit_message(message), "expected non-limit: {message}");
        }
    }

    #[test]
    fn real_world_429_shapes_are_rate_limits() {
        // Shapes observed in provider and harness output; each must classify
        // as a rate limit, while delay numerals in the same text must not.
        for text in [
            "HTTP 429 Too Many Requests",
            "error code: 429",
            "status=429",
            r#"{"code":429, "message":"slow down"}"#,
            "API Error: 429 rate limit exceeded",
            "upstream returned 429",
            "error: 429",
        ] {
            assert!(
                names_rate_limit(text) || classify_retryable(text) == Some(RetryClass::RateLimit),
                "for {text}"
            );
        }
    }

    #[test]
    fn a_reset_duration_is_not_a_status_code() {
        assert!(!is_auth_failure("HTTP status 429; retry-after: 401"));
        assert!(names_rate_limit("HTTP status 429; retry-after: 401"));
        assert!(!names_rate_limit(
            "error: unavailable, reset in 429 seconds"
        ));
    }

    #[test]
    fn model_missing_wordings_classify_where_no_other_rule_names_the_failure() {
        // The real Copilot refusal that motivated the class: a 400 whose body
        // names the model, not the request.
        assert_eq!(
            classify_retryable(
                "Copilot API error (HTTP 400 Bad Request): {\"error\":{\"message\":\"The requested \
                 model is not supported.\",\"code\":\"model_not_supported\",\"param\":\"model\",\
                 \"type\":\"invalid_request_error\"}}"
            ),
            Some(RetryClass::ModelMissing)
        );
        // A spelling naming no status code still classifies, where the
        // permanent wordings would otherwise swallow it.
        assert_eq!(
            classify_retryable("unknown model: gpt-5.6-luna"),
            Some(RetryClass::ModelMissing)
        );
        assert_eq!(
            classify_retryable(
                "invalid_request: Unsupported OpenAI model 'does-not-exist-9'. Use /model to choose from the models available to your account."
            ),
            Some(RetryClass::ModelMissing)
        );
        // A missing model also beats the permanent wordings it travels with:
        // the request is fine, the reference is not.
        assert_eq!(
            classify_retryable("invalid_request_error: model not found"),
            Some(RetryClass::ModelMissing)
        );
        // A refused request stays a client error: the model itself is fine.
        assert_eq!(
            classify_retryable("API Error: HTTP 400 bad request"),
            Some(RetryClass::ClientError)
        );
        // And a bare `not found` is not a statement about the model.
        assert_eq!(
            classify_retryable("status 404: not found"),
            Some(RetryClass::ClientError)
        );
    }

    #[test]
    fn model_missing_never_outranks_a_limit_a_5xx_or_the_stderr_tail() {
        // A marker riding in the appended stderr tail is a log line about some
        // other model or turn: it must not turn a wait, an outage or a
        // transport blip into a dead model. Same hazard the status-code rules
        // guard by checking 4xx last.
        for (message, expected) in [
            (
                "HTTP 429 Too Many Requests\njcode stderr:\n[warn] copilot: model_not_supported \
                 for gpt-5-mini, falling back",
                RetryClass::RateLimit,
            ),
            (
                "Error: 503 service unavailable\nclaude stderr:\nwarn: unknown model alias ignored",
                RetryClass::ServerError,
            ),
            (
                "fetch failed\njcode stderr:\n[jcode] unknown model alias in config, ignoring",
                RetryClass::Network,
            ),
            (
                "HTTP 400 bad request\njcode stderr:\nunknown model in $JCODE_HOME/config.toml",
                RetryClass::ClientError,
            ),
            // A refused *parameter* names a model without the model being
            // absent, so it stays the class that leaves no cooldown.
            (
                "API Error: 400 invalid_request_error: unsupported model parameter: 'temperature'",
                RetryClass::ClientError,
            ),
        ] {
            assert_eq!(classify_retryable(message), Some(expected), "for {message}");
        }
    }

    #[test]
    fn a_rerouted_subscription_refusal_is_a_missing_model() {
        // jcode silently forwards a spent `openai` subscription to Copilot,
        // which answers `unsupported_api_for_model` for the *requested* model.
        // Cruise cannot wait out a quota it cannot see, so the refusal must
        // send the chain onward like any other missing model.
        for (message, expected) in [
            (
                concat!(
                    "Internal: Copilot API error (HTTP 400 Bad Request): ",
                    "{\"error\":{\"message\":\"model \\\"gpt-6.2-sol\\\" ",
                    "is not accessible via the /chat/completions endpoint\",",
                    "\"code\":\"unsupported_api_for_model\"}}"
                ),
                Some(RetryClass::ModelMissing),
            ),
            (
                "HTTP 429 Too Many Requests: upstream quota",
                Some(RetryClass::RateLimit),
            ),
        ] {
            assert_eq!(classify_retryable(message), expected, "for {message}");
        }
    }

    #[test]
    fn command_rate_limit_wordings() {
        for message in [
            "Error: rate limit exceeded",
            "HTTP 429 Too Many Requests",
            "too many requests",
            "RateLimit exceeded",
        ] {
            assert!(is_rate_limited(message), "for {message}");
        }
        for message in [
            "Normal error message",
            "",
            "compilation error",
            "GitHub CI failed for expected HEAD 0123456789abcdef429abcdef0123456789abcd",
        ] {
            assert!(!is_rate_limited(message), "for {message}");
        }
    }

    #[test]
    fn authentication_wordings_are_auth_failures() {
        for message in [
            "HTTP status 401",
            "upstream returned 403",
            "status 407",
            "authentication_error: invalid API key",
            "Unauthorized",
            "permission denied",
        ] {
            assert!(is_auth_failure(message), "for {message}");
            assert_eq!(classify_retryable(message), None, "for {message}");
        }
    }

    #[test]
    fn only_client_errors_and_launch_failures_leave_the_model_warm() {
        for (class, cools) in [
            (RetryClass::RateLimit, true),
            (RetryClass::ServerError, true),
            (RetryClass::ClientError, false),
            (RetryClass::ModelMissing, true),
            (RetryClass::Network, true),
            (RetryClass::ModelUnusable, true),
            (RetryClass::LaunchUnavailable, false),
        ] {
            assert_eq!(class.cools_down(), cools, "for {class:?}");
        }
    }
}
