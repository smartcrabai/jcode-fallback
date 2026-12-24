//! Failure classification and model-fallback decisions for coding-agent
//! backends.
//!
//! The crate holds only the backend-independent rules:
//!
//! 1. classify a failure ([`classify_retryable`], [`classify_limited_message`]),
//! 2. decide what to do next ([`next_action`]),
//! 3. pick the next fallback model ([`CooldownTable::next_candidate`]),
//! 4. cool down the model left behind ([`CooldownTable::start`], when
//!    [`RetryClass::cools_down`]).
//!
//! Running turns, sleeping, counting attempts and configuration stay with the
//! caller.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod backoff;
mod classify;
mod cooldown;
mod decision;

pub use backoff::{backoff_delay, parse_retry_after};
pub use classify::{
    RetryClass, classify_limited_message, classify_retryable, failure_detail, is_auth_failure,
    is_limit_message, is_rate_limited, names_rate_limit, provider_head,
};
pub use cooldown::CooldownTable;
pub use decision::{FailedAttempt, NextAction, next_action};
