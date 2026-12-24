//! What to do after a retryable failure.

use std::time::Duration;

use crate::RetryClass;
use crate::backoff::{backoff_delay, jitter_permille, parse_retry_after};

/// A failed turn and the retry state around it.
#[derive(Debug, Clone, Copy)]
pub struct FailedAttempt<'a> {
    /// Why the turn failed. A failure that does not classify is permanent and
    /// never reaches [`next_action`].
    pub class: RetryClass,
    /// The failure text, searched for a `Retry-After` hint.
    pub message: &'a str,
    /// Same-model retries already spent on the current model.
    pub attempts: usize,
    /// Same-model retries allowed per model. `0` disables retrying, and with
    /// it switching, except away from a [`RetryClass::ModelUnusable`].
    pub max_retries: usize,
    /// Whether this turn must not move to another model: fallback is disabled,
    /// or user-visible output already streamed.
    pub switching_blocked: bool,
    /// Base of the exponential backoff.
    pub base_delay_ms: u64,
    /// Longest delay worth waiting. A longer one, including a server hint,
    /// gives up instead.
    pub max_delay_ms: u64,
}

/// The caller's next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextAction<T> {
    /// Re-run immediately on the selected candidate, with a fresh budget.
    Switch(T),
    /// Re-run on the same model after this delay, counting one more attempt.
    Backoff(Duration),
    /// Surface the failure.
    GiveUp,
}

/// Decide what to do after a failed turn.
///
/// `select` picks the next usable candidate, typically through
/// [`CooldownTable::next_candidate`](crate::CooldownTable::next_candidate). It
/// is called only when switching is allowed.
///
/// In order:
///
/// 1. [`RetryClass::ModelUnusable`] switches at once or gives up: nothing was
///    sent, so neither the budget nor `switching_blocked` applies.
/// 2. With a budget and switching not blocked, an available candidate wins
///    over waiting.
/// 3. [`RetryClass::ClientError`], [`RetryClass::ModelMissing`] and
///    [`RetryClass::LaunchUnavailable`] never back off on the same model.
/// 4. Other classes back off while budget remains and the delay (the server's
///    hint, else the jittered exponential) is at most `max_delay_ms`.
///
/// This function records no cooldown. When [`RetryClass::cools_down`], the
/// caller should start one for the model left behind on [`NextAction::Switch`],
/// and for the current model on [`NextAction::GiveUp`] — except that giving up
/// on a [`RetryClass::ModelUnusable`] records none. A
/// [`NextAction::Backoff`] records none either.
pub fn next_action<T>(
    failed: &FailedAttempt<'_>,
    select: impl FnOnce() -> Option<T>,
) -> NextAction<T> {
    let unusable = failed.class == RetryClass::ModelUnusable;
    if (unusable || (failed.max_retries > 0 && !failed.switching_blocked))
        && let Some(candidate) = select()
    {
        return NextAction::Switch(candidate);
    }
    if !matches!(
        failed.class,
        RetryClass::ModelUnusable
            | RetryClass::ClientError
            | RetryClass::ModelMissing
            | RetryClass::LaunchUnavailable
    ) && failed.attempts < failed.max_retries
    {
        let delay = parse_retry_after(failed.message).unwrap_or_else(|| {
            backoff_delay(failed.base_delay_ms, failed.attempts + 1, jitter_permille())
        });
        if delay <= Duration::from_millis(failed.max_delay_ms) {
            return NextAction::Backoff(delay);
        }
    }
    NextAction::GiveUp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CooldownTable, classify_limited_message, classify_retryable, failure_detail};

    /// How the fake backend reports a failure.
    #[derive(Debug, Clone, Copy)]
    enum Failure {
        Limited(&'static str),
        Failed(&'static str),
        Unusable,
        Unstarted,
    }

    /// The smallest caller: a candidate list, its retry state and a cooldown
    /// table.
    struct Run<'t> {
        table: &'t CooldownTable,
        keys: Vec<&'static str>,
        current: usize,
        next: usize,
        attempts: usize,
        max_retries: usize,
        model_fallback: bool,
        base_delay_ms: u64,
        max_delay_ms: u64,
    }

    impl<'t> Run<'t> {
        fn new(table: &'t CooldownTable, keys: &[&'static str], max_retries: usize) -> Self {
            Self {
                table,
                keys: keys.to_vec(),
                current: 0,
                next: 1,
                attempts: 0,
                max_retries,
                model_fallback: true,
                base_delay_ms: 500,
                max_delay_ms: 60_000,
            }
        }

        fn model(&self) -> &'static str {
            self.keys[self.current]
        }

        fn fail(&mut self, failure: Failure, streamed: bool) -> NextAction<&'static str> {
            let (class, message) = match failure {
                Failure::Limited(message) => (classify_limited_message(message), message),
                Failure::Failed(message) => (classify_retryable(message), message),
                Failure::Unusable => (Some(RetryClass::ModelUnusable), ""),
                Failure::Unstarted => (Some(RetryClass::LaunchUnavailable), ""),
            };
            let Some(class) = class else {
                return NextAction::GiveUp;
            };
            let previous = self.model();
            let failed = FailedAttempt {
                class,
                message,
                attempts: self.attempts,
                max_retries: self.max_retries,
                switching_blocked: streamed || !self.model_fallback,
                base_delay_ms: self.base_delay_ms,
                max_delay_ms: self.max_delay_ms,
            };
            let action = next_action(&failed, || {
                self.table
                    .next_candidate(&self.keys, &mut self.next, |_| true)
            });
            let cool = class.cools_down();
            match action {
                NextAction::Switch(index) => {
                    if cool {
                        self.table.start(previous);
                    }
                    self.current = index;
                    self.attempts = 0;
                    NextAction::Switch(self.model())
                }
                NextAction::Backoff(delay) => {
                    self.attempts += 1;
                    NextAction::Backoff(delay)
                }
                NextAction::GiveUp => {
                    if cool && class != RetryClass::ModelUnusable {
                        self.table.start(previous);
                    }
                    NextAction::GiveUp
                }
            }
        }
    }

    fn cooling(table: &CooldownTable, key: &str) -> bool {
        table.remaining(key).is_some()
    }

    fn backs_off(action: &NextAction<&str>) -> bool {
        matches!(action, NextAction::Backoff(_))
    }

    const LIMIT: Failure = Failure::Limited("429");

    #[test]
    fn computed_backoff_is_jittered_and_grows_with_the_attempt() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a"], 2);
        for full in [500, 1_000] {
            let NextAction::Backoff(delay) = run.fail(LIMIT, false) else {
                panic!("expected a backoff");
            };
            assert!(delay >= Duration::from_millis(full * 750 / 1_000));
            assert!(delay <= Duration::from_millis(full));
        }
        assert_eq!(run.fail(LIMIT, false), NextAction::GiveUp);
    }

    #[test]
    fn retry_after_hint_beats_the_computed_backoff() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a"], 1);
        assert_eq!(
            run.fail(Failure::Limited("429; retry-after: 30"), false),
            NextAction::Backoff(Duration::from_secs(30))
        );
    }

    #[test]
    fn retry_after_hint_above_max_delay_ms_is_refused() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a"], 3);
        run.max_delay_ms = 5_000;
        assert_eq!(
            run.fail(Failure::Limited("429; retry-after: 30"), false),
            NextAction::GiveUp
        );
    }

    #[test]
    fn retry_rate_limit_switches_immediately_and_cools_the_model_down() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b", "c"], 1);
        assert_eq!(
            run.fail(Failure::Limited("429; retry-after: 60"), false),
            NextAction::Switch("b")
        );
        assert_eq!(run.attempts, 0, "the new model gets a fresh budget");
        assert!(cooling(&table, "a"));
    }

    #[test]
    fn retry_rate_limit_chain_advances_then_backs_off_then_fails() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b", "c"], 1);
        assert_eq!(run.fail(LIMIT, false), NextAction::Switch("b"));
        assert_eq!(run.fail(LIMIT, false), NextAction::Switch("c"));
        assert!(backs_off(&run.fail(LIMIT, false)));
        assert_eq!(run.fail(LIMIT, false), NextAction::GiveUp);
        assert_eq!(run.model(), "c");
        assert!(cooling(&table, "c"));
    }

    #[test]
    fn retry_rate_limit_skips_cooling_candidates() {
        let table = CooldownTable::new();
        table.start("cooling");
        let mut run = Run::new(&table, &["a", "cooling", "open"], 2);
        assert_eq!(run.fail(LIMIT, false), NextAction::Switch("open"));
    }

    #[test]
    fn retry_rate_limit_keeps_retry_after_backoff_when_no_candidate_is_usable() {
        let table = CooldownTable::new();
        table.start("cooling");
        let mut run = Run::new(&table, &["a", "cooling"], 2);
        assert_eq!(
            run.fail(Failure::Limited("429; retry-after: 60"), false),
            NextAction::Backoff(Duration::from_mins(1))
        );
        assert_eq!(run.model(), "a");
        assert!(!cooling(&table, "a"), "a backoff records no cooldown");
    }

    #[test]
    fn retry_budget_of_zero_never_switches_models() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b"], 0);
        assert_eq!(run.fail(LIMIT, false), NextAction::GiveUp);
        assert_eq!(run.model(), "a");
    }

    #[test]
    fn retry_after_visible_text_backs_off_but_never_switches_model() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b"], 1);
        assert!(backs_off(&run.fail(LIMIT, true)));
        assert_eq!(run.fail(LIMIT, true), NextAction::GiveUp);
        assert_eq!(run.model(), "a");
    }

    #[test]
    fn retry_model_fallback_disabled_never_switches() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b"], 1);
        run.model_fallback = false;
        assert!(backs_off(&run.fail(LIMIT, false)));
        assert_eq!(run.fail(LIMIT, false), NextAction::GiveUp);
        assert_eq!(run.model(), "a");
    }

    #[test]
    fn retry_server_and_network_errors_switch_first_and_cool_down() {
        for message in [
            "HTTP status 503",
            "connection reset by peer",
            "API Error: HTTP 408 request timeout",
        ] {
            let table = CooldownTable::new();
            let mut run = Run::new(&table, &["a", "b"], 3);
            assert_eq!(
                run.fail(Failure::Failed(message), false),
                NextAction::Switch("b"),
                "for {message}"
            );
            assert!(cooling(&table, "a"), "for {message}");
            // With no candidate left it re-sends to the same model.
            assert!(
                backs_off(&run.fail(Failure::Failed(message), false)),
                "for {message}"
            );
        }
        assert_eq!(
            failure_detail(RetryClass::Network, "connection reset by peer"),
            "network error"
        );
    }

    #[test]
    fn retry_client_error_switches_and_never_resends_or_cools() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b"], 3);
        let refused = Failure::Failed("API Error: 400 invalid_request: context length exceeded");
        assert_eq!(run.fail(refused, false), NextAction::Switch("b"));
        assert_eq!(run.fail(refused, false), NextAction::GiveUp);
        assert!(!cooling(&table, "a"));
        assert!(!cooling(&table, "b"));
    }

    #[test]
    fn retry_client_error_after_visible_text_or_without_fallback_gives_up() {
        let table = CooldownTable::new();
        let refused = Failure::Failed("HTTP 413 payload too large");
        let mut streamed = Run::new(&table, &["a", "b"], 3);
        assert_eq!(streamed.fail(refused, true), NextAction::GiveUp);

        let mut disabled = Run::new(&table, &["a", "b"], 3);
        disabled.model_fallback = false;
        assert_eq!(disabled.fail(refused, false), NextAction::GiveUp);
        assert!(!cooling(&table, "a"));
    }

    #[test]
    fn retry_model_missing_switches_and_cools_the_model_down() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b"], 1);
        assert_eq!(
            run.fail(Failure::Failed("HTTP 400 model_not_supported"), false),
            NextAction::Switch("b")
        );
        assert!(cooling(&table, "a"));
    }

    #[test]
    fn retry_model_missing_cools_the_model_down_even_when_it_cannot_switch() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a"], 3);
        assert_eq!(
            run.fail(Failure::Failed("404 model_not_found"), false),
            NextAction::GiveUp
        );
        assert!(cooling(&table, "a"));
    }

    #[test]
    fn retry_switches_when_the_computed_delay_exceeds_max_delay_ms() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b"], 3);
        run.base_delay_ms = 5_000;
        run.max_delay_ms = 1_000;
        assert_eq!(run.fail(LIMIT, false), NextAction::Switch("b"));
        assert_eq!(run.fail(LIMIT, false), NextAction::GiveUp);
    }

    #[test]
    fn retry_undispatchable_model_moves_on_without_budget_even_when_blocked() {
        let table = CooldownTable::new();
        let mut run = Run::new(&table, &["a", "b"], 0);
        run.model_fallback = false;
        assert_eq!(run.fail(Failure::Unusable, true), NextAction::Switch("b"));
        assert!(cooling(&table, "a"));
        assert_eq!(run.fail(Failure::Unusable, false), NextAction::GiveUp);
        assert!(!cooling(&table, "b"));
    }

    #[test]
    fn launch_unavailable_switches_with_budget_but_never_backs_off_or_cools() {
        let table = CooldownTable::new();
        let mut broke = Run::new(&table, &["a", "b"], 0);
        assert_eq!(broke.fail(Failure::Unstarted, false), NextAction::GiveUp);

        let mut run = Run::new(&table, &["a", "b"], 1);
        assert_eq!(run.fail(Failure::Unstarted, false), NextAction::Switch("b"));
        assert_eq!(run.fail(Failure::Unstarted, false), NextAction::GiveUp);
        assert!(!cooling(&table, "a"));
        assert!(!cooling(&table, "b"));
    }
}
