//! `Retry-After` hints and jittered exponential backoff.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Ceiling of the computed exponential backoff, before jitter.
const BACKOFF_CEILING_MS: u64 = 8_000;

/// Upper bound applied to a server-provided `Retry-After` hint.
const RETRY_AFTER_CLAMP: Duration = Duration::from_mins(1);

/// Characters scanned after a `Retry-After` marker while looking for its value.
const HINT_SCAN_CHARS: usize = 24;

/// The server's own retry hint, clamped to [`RETRY_AFTER_CLAMP`].
///
/// Recognizes the `retry-after-ms` (milliseconds) and `Retry-After` (seconds)
/// header wordings providers echo into their error text. A zero hint is
/// ignored: re-sending immediately would burn the whole budget in milliseconds.
#[must_use]
pub fn parse_retry_after(text: &str) -> Option<Duration> {
    let lower = text.to_lowercase();
    for marker in ["retry-after-ms", "retry_after_ms"] {
        if let Some(ms) = number_after(&lower, marker).filter(|ms| *ms > 0) {
            return Some(Duration::from_millis(ms).min(RETRY_AFTER_CLAMP));
        }
    }
    for marker in ["retry-after", "retry_after", "retry after"] {
        if let Some(secs) = number_after(&lower, marker).filter(|secs| *secs > 0) {
            return Some(Duration::from_secs(secs).min(RETRY_AFTER_CLAMP));
        }
    }
    None
}

/// The first integer following `marker`, if it starts within
/// [`HINT_SCAN_CHARS`] and is separated from the marker only by punctuation.
fn number_after(lower: &str, marker: &str) -> Option<u64> {
    let at = lower.find(marker)?;
    let mut digits = String::new();
    for ch in lower[at + marker.len()..].chars().take(HINT_SCAN_CHARS) {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if digits.is_empty() {
            if !matches!(ch, ' ' | ':' | '=' | '"' | '\'' | ',' | '\t') {
                return None;
            }
        } else {
            break;
        }
    }
    digits.parse().ok()
}

/// Exponential backoff with jitter: `min(base * 2^(attempt-1), 8s)` scaled by
/// `jitter_permille` (750..=1000, i.e. 0.75..1.00).
#[must_use]
pub fn backoff_delay(base_delay_ms: u64, attempt: usize, jitter_permille: u32) -> Duration {
    let exp = u32::try_from(attempt).unwrap_or(u32::MAX).saturating_sub(1);
    let factor = 1u64.checked_shl(exp).unwrap_or(u64::MAX);
    let capped = base_delay_ms.saturating_mul(factor).min(BACKOFF_CEILING_MS);
    Duration::from_millis(capped.saturating_mul(u64::from(jitter_permille)) / 1_000)
}

/// Jitter in permille (750..=1000), taken from the clock's sub-second noise so
/// concurrent runs do not retry in lockstep.
pub(crate) fn jitter_permille() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    750 + nanos % 251
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backoff_doubles_up_to_the_eight_second_ceiling() {
        assert_eq!(backoff_delay(500, 1, 1_000), Duration::from_millis(500));
        assert_eq!(backoff_delay(500, 2, 1_000), Duration::from_secs(1));
        assert_eq!(backoff_delay(500, 5, 1_000), Duration::from_secs(8));
        assert_eq!(backoff_delay(500, 40, 1_000), Duration::from_secs(8));
        // Jitter only ever shortens the delay.
        assert_eq!(backoff_delay(500, 2, 750), Duration::from_millis(750));
    }

    #[test]
    fn jitter_stays_within_its_permille_range() {
        for _ in 0..100 {
            assert!((750..=1_000).contains(&jitter_permille()));
        }
    }

    #[test]
    fn retry_after_hint_is_parsed_and_clamped_to_a_minute() {
        assert_eq!(
            parse_retry_after("429; retry-after: 12"),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            parse_retry_after(r#"{"retry-after-ms":"1500"}"#),
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(
            parse_retry_after("Retry-After: 3600"),
            Some(Duration::from_mins(1))
        );
        assert_eq!(
            parse_retry_after("retry-after-ms: 3600000"),
            Some(Duration::from_mins(1))
        );
        assert_eq!(parse_retry_after("rate limit exceeded"), None);
        // A zero hint is no hint: an immediate re-send would burn the budget.
        assert_eq!(parse_retry_after("retry-after: 0"), None);
    }
}
