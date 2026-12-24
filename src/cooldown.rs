//! In-memory model cooldowns and next-candidate selection.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a model that failed retryably is skipped when resolving the model
/// for a later turn. In-memory only: nothing is persisted across processes.
const MODEL_COOLDOWN: Duration = Duration::from_mins(30);

/// Models that failed recently, keyed by strings the caller has already
/// normalized.
///
/// Keys are compared verbatim. A caller that treats `provider/m:high` and
/// `provider/m:low` as one model, or the same model name on two backends as
/// different ones, must encode that in the key.
///
/// [`CooldownTable::new`] is `const`, so one process-wide `static` can be
/// shared by every run.
#[derive(Debug, Default)]
pub struct CooldownTable {
    until: Mutex<Option<HashMap<String, Instant>>>,
}

impl CooldownTable {
    /// An empty table.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            until: Mutex::new(None),
        }
    }

    /// Skip `key` for the next 30 minutes, restarting a running cooldown.
    pub fn start(&self, key: &str) {
        self.lock()
            .get_or_insert_default()
            .insert(key.to_owned(), Instant::now() + MODEL_COOLDOWN);
    }

    /// Time left before `key` is usable again, or `None` when it is not
    /// cooling down. Expired entries are dropped as it goes.
    #[must_use]
    pub fn remaining(&self, key: &str) -> Option<Duration> {
        let mut guard = self.lock();
        let map = guard.as_mut()?;
        let now = Instant::now();
        map.retain(|_, until| *until > now);
        map.get(key).map(|until| until.duration_since(now))
    }

    /// Index of the next usable entry of `keys`, starting at `*next_index`.
    ///
    /// Entries are visited in order. A cooling-down key is skipped; any other
    /// is offered to `accept`, which returns `false` to reject it for the
    /// caller's own availability rules. `*next_index` is left just past the
    /// last entry visited, so a later call never revisits one.
    pub fn next_candidate<K: AsRef<str>>(
        &self,
        keys: &[K],
        next_index: &mut usize,
        mut accept: impl FnMut(usize) -> bool,
    ) -> Option<usize> {
        while let Some(key) = keys.get(*next_index) {
            let index = *next_index;
            *next_index += 1;
            if self.remaining(key.as_ref()).is_none() && accept(index) {
                return Some(index);
            }
        }
        None
    }

    fn lock(&self) -> MutexGuard<'_, Option<HashMap<String, Instant>>> {
        self.until.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_model_cooldown_lasts_for_thirty_minutes() {
        let table = CooldownTable::new();
        table.start("test/model");

        let Some(remaining) = table.remaining("test/model") else {
            panic!("cooldown entry missing");
        };
        assert!(
            remaining >= Duration::from_secs(1_790),
            "cooldown should last about 30 minutes, only {remaining:?} remain"
        );
        assert!(
            remaining <= Duration::from_mins(30),
            "cooldown should not exceed 30 minutes, {remaining:?} remain"
        );
        assert_eq!(table.remaining("test/other"), None);
    }

    #[test]
    fn expired_cooldowns_are_dropped() {
        let table = CooldownTable::new();
        table
            .lock()
            .get_or_insert_default()
            .insert("test/expired".to_owned(), Instant::now());

        assert_eq!(table.remaining("test/expired"), None);
        assert!(table.lock().as_ref().is_some_and(HashMap::is_empty));
    }

    #[test]
    fn next_candidate_skips_cooling_and_rejected_keys_in_order() {
        let table = CooldownTable::new();
        table.start("b");
        let keys = ["a", "b", "c", "d"];
        let mut next = 1;
        let mut offered = Vec::new();

        let found = table.next_candidate(&keys, &mut next, |index| {
            offered.push(index);
            index != 2
        });

        assert_eq!(found, Some(3));
        assert_eq!(offered, [2, 3], "a cooling key is never offered");
        assert_eq!(next, 4);
        assert_eq!(table.next_candidate(&keys, &mut next, |_| true), None);
    }
}
