# jcode-fallback

Failure classification and model-fallback decisions shared by
[Cruise](https://github.com/smartcrabai/cruise) and EHT.

## Purpose

When a model turn fails, both tools need the same answers:

- Is the failure worth retrying, and why? (`classify_retryable`,
  `classify_limited_message`, `is_limit_message`, `is_auth_failure`,
  `names_rate_limit`, `is_rate_limited`)
- Should the run switch models, wait and retry, or give up? (`next_action`)
- How long should it wait? (`parse_retry_after`, `backoff_delay`)
- Which model is next, and which ones are cooling down? (`CooldownTable`)

The crate depends only on `std`. It is synchronous and performs no I/O; its
only state is the in-memory cooldown table.

## Non-goals

- Running backends, replaying prompts or sleeping between attempts.
- Parsing configuration or expanding fallback chains.
- Normalizing model names (effort suffixes, backend identity).
- Model time-window scheduling, trust, telemetry or user-facing notices.
- Backend-specific rules, such as Devin usage-limit replay.

This crate **does not replace the official `jcode-sdk`**. It does not talk to
jcode or any model provider; it only interprets the failure text a caller
already has.

## Example

```rust
use jcode_fallback::{
    CooldownTable, FailedAttempt, NextAction, classify_retryable, next_action,
};

static COOLDOWNS: CooldownTable = CooldownTable::new();

let models = ["anthropic/primary", "openai/spare"];
let (current, mut next, attempts) = (0, 1, 0);
let message = "API Error: 503 service unavailable";

let Some(class) = classify_retryable(message) else {
    panic!("a permanent failure: surface it");
};
let failed = FailedAttempt {
    class,
    message,
    attempts,
    max_retries: 3,
    switching_blocked: false, // true once visible output has streamed
    base_delay_ms: 500,
    max_delay_ms: 60_000,
};
let action = next_action(&failed, || {
    COOLDOWNS.next_candidate(&models, &mut next, |_index| true)
});

assert_eq!(action, NextAction::Switch(1));
if class.cools_down() {
    COOLDOWNS.start(models[current]);
}
```

On `NextAction::GiveUp`, also cool the current model when `class.cools_down()`,
except for `RetryClass::ModelUnusable`. See the `next_action` documentation for
the full rules.

## Versioning

The crate is not published to crates.io. Releases are git tags; depend on one:

```toml
[dependencies]
jcode-fallback = { git = "https://github.com/smartcrabai/jcode-fallback", tag = "v0.1.0" }
```

Tags are never moved. While the version is 0.x, a minor release may break the
API. The minimum supported Rust version is 1.95.

## License

Apache-2.0. See [LICENSE](LICENSE).
