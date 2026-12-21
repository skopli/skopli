---
name: formal-verify-skopli
description: Bounded exhaustive checks of Skopli's pricing engine across crates/skopli-core/src/pricing and src/pricing - cost math and tier inheritance against an independent oracle and bit-exact TypeScript parity, model matching and zero-cost placeholder short-circuiting, multi-catalog priority lattice, and rollup/event-group costing modes. Use before calling a change to cost.rs, match_model.rs, pricing/mod.rs, src/pricing/index.ts, or src/pricing/match.ts done, and whenever a reviewer asks whether a tiered bill can misprice a boundary, a catalog override can be preempted, or Rust and TypeScript can disagree on a price or model key.
---

# Formal verify Skopli pricing

Every dollar figure Skopli prints passes through the pricing engine in `crates/skopli-core/src/pricing/` and its TypeScript sibling helpers in `src/pricing/`.
A wrong tier boundary, an inherited 1h cache-write rate, a bypassed zero-cost placeholder, a flat market catalog preempting a tiered one, or a dropped block bucket silently prints wrong spend with no runtime error.
The existing `verify-skopli-core` skill covers `rollup.rs`, the forty readers, and harness detection, and explicitly leaves pricing uncovered.
This skill fills that gap with bounded exhaustive checks over the real Rust core and Node 24 parity checks against `src/pricing/index.ts` and `src/pricing/match.ts`.

## Tool choice

The checks use Rust `cargo test` (pinned to Rust 1.89.0 by `rust-toolchain.toml`) driving `skopli-core` and `skopli-wire` directly as path dependencies, paired with a small Node 24 bridge (`ts-pricing.mjs`) that imports `src/pricing/index.ts` and `src/pricing/match.ts` directly.
Running bounded exhaustive enumeration on the real code is cheaper and more faithful than a separate hand model because the promises here are arithmetic ordering (`f64` bit-exact parity), string normalization, and catalog/event-group priority rules rather than concurrent interleavings.
No native addon build is required because `ts-pricing.mjs` only invokes the pure TypeScript functions `costUsd`, `candidateKeys`, `isZeroCost`, and `matchModel`, and `src/native.ts` loads the addon lazily.

## Run

From the repository root, with the pinned Rust toolchain (`rust-toolchain.toml`, Rust 1.89.0) and Node 24 on `PATH`:

```sh
cargo test --release --manifest-path .agents/skills/formal-verify-skopli/Cargo.toml
```

Add `-- --nocapture` to print the verified case counts per test.
To run one test alone, pass `--test pricing <test_name> -- --exact`.
After the first release build, the full suite finishes in about five seconds.
The crate is its own `[workspace]` with a local `Cargo.lock` seeded from the root `Cargo.lock`; when the root `Cargo.lock` updates, copy it over `.agents/skills/formal-verify-skopli/Cargo.lock` and let `cargo` prune it on the next run.

## Coverage record

Last confirmed sync commit: `c3efb4a`

| File                                            | Functions covered                                                                                           | Checks                                                                                                                                                                                   |
| ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/skopli-core/src/pricing/cost.rs`        | `cost_usd`, `rate_schedule`, `marginal_cost`                                                                | `cost_usd_matches_independent_oracle_and_algebraic_laws`, `cost_usd_agrees_bit_exactly_with_typescript`                                                                                  |
| `src/pricing/index.ts`                          | `costUsd`, `rateSchedule`, `marginalCost`                                                                   | `cost_usd_agrees_bit_exactly_with_typescript`                                                                                                                                            |
| `crates/skopli-core/src/pricing/match_model.rs` | `candidate_keys`, `is_zero_cost`, `match_model`, `family_alias`, `digit_dash_to_dot`, `strip_trailing_date` | `matcher_ascii_invariants_and_typescript_parity`, `matcher_utf8_preserves_non_ascii_and_matches_typescript`                                                                              |
| `src/pricing/match.ts`                          | `candidateKeys`, `isZeroCost`, `matchModel`                                                                 | `matcher_ascii_invariants_and_typescript_parity`, `matcher_utf8_preserves_non_ascii_and_matches_typescript`                                                                              |
| `crates/skopli-core/src/pricing/mod.rs`         | `Pricing::lookup_model`, `Pricing::price_rollups`, `Pricing::price_events`                                  | `lookup_model_priority_lattice_holds`, `price_rollups_modes_and_tiered_aggregate_hold`, `price_events_keyed_dimensions_match_oracle`, `price_events_block_dimension_prices_every_bucket` |
| `crates/skopli-wire/src/wire.rs`                | `model_price_json`                                                                                          | `cost_usd_agrees_bit_exactly_with_typescript`, `matcher_ascii_invariants_and_typescript_parity`                                                                                          |

Advance the sync commit only after confirming that the tests and oracle in `src/lib.rs` and `tests/pricing.rs` still describe the covered code at the new commit (or use `/maintain-formal-verification-skill`).

## Properties checked

Eight tests live in `tests/pricing.rs`; the independent oracles and Node bridge live in `src/lib.rs` and `ts-pricing.mjs`.

1. `cost_usd_matches_independent_oracle_and_algebraic_laws` (2,884 core cases).
   Property: `cost_usd` matches an independent billing oracle across flat, 1-tier, and 2-tier schedules in `WholeRequest`, `Marginal`, and default (`None`) modes, and obeys zero-token neutrality, non-negativity, tier-permutation invariance, reasoning-as-output equivalence, 1h cache-write clamping (`None == Some(0)`, `w1h > cache_write` clamped to `cache_write`), strict threshold activation (`context <= threshold` equals flat base; `context == threshold + 1` activates the tier), marginal continuity versus whole-request repricing, `marginal <= whole_request` on monotone schedules, and rate-inheritance rules (`cache_read`/`cache_write` inherit from lower levels; `cache_write1h` never inherits and falls back to `tier.input * 2.0`).
   Harm prevented: silent overbilling or underbilling at context thresholds, across cache TTL splits, or when tiers arrive unsorted.
2. `cost_usd_agrees_bit_exactly_with_typescript` (2,899 cases).
   Property: Rust `cost_usd` and TypeScript `costUsd` produce identical 64-bit IEEE-754 bit patterns (`f64::to_bits()`, sent as exact 16-hex-digit strings from Node to avoid JSON decimal round-trip drift), including counters at `2^40` and non-finite TypeScript `cacheWrite1h` values (`NaN`, `Infinity`, `-Infinity`).
   Harm prevented: Rust and TypeScript facades disagreeing on dollar amounts for the same tokens and catalog entry.
3. `matcher_ascii_invariants_and_typescript_parity` (495 candidate strings, 64 `is_zero_cost` masks, 48 `match_model` cases).
   Property: `candidate_keys` emits no empty strings, no duplicates, puts non-empty exact inputs first, keeps every non-empty `/`-suffix in decreasing segment length order, applies route-prefix stripping, Bedrock family aliasing, non-overlapping `(\d)-(\d)` dot normalization, sequential date stripping, and `claude-*` provider prefixing identically to TypeScript `candidateKeys`; `is_zero_cost` agrees with an independent oracle and TypeScript across all 32 flat and 32 tier rate masks; `match_model` agrees with TypeScript and short-circuits a market catalog when its highest-confidence match is a zero-cost placeholder.
   Harm prevented: a model name silently falling through to the wrong price key or matching a paid lower-confidence key behind a zero-cost placeholder.
4. `matcher_utf8_preserves_non_ascii_and_matches_typescript` (4 non-ASCII UTF-8 cases).
   Property: `candidate_keys` preserves non-ASCII UTF-8 characters without byte-level corruption and matches TypeScript `candidateKeys`.
   Harm prevented: mojibake keys on non-ASCII model identifiers and Rust/TypeScript matcher divergence.
5. `lookup_model_priority_lattice_holds` (729 3-catalog stacks).
   Property: Across every combination of `(override, market_1, market_2)` over nine slot shapes (absent, empty, miss, zero-cost exact, zero-cost exact plus paid fallback, flat fallback, flat exact, tiered fallback, tiered exact), `Pricing::lookup_model` enforces the priority lattice: overrides win outright (including explicit `$0` overrides), the first tiered market hit beats any flat market hit in earlier or later catalogs, else the first flat market hit wins, and a market zero-cost placeholder short-circuits only its own catalog while recording the first `zeroCost` key on total miss.
   Harm prevented: a flat market source shadowing a tiered price from a lower-priority source, or an explicit `$0` override being ignored.
6. `price_rollups_modes_and_tiered_aggregate_hold` (288 cases).
   Property: Across all three `PricingMode` values (`Calculate`, `Display`, `Auto`), four lookup outcomes, event/call counts, and recorded-cost options, `Pricing::price_rollups` computes the exact `usd` and sets `tiered_aggregate` iff the hit is tiered, `(events > 1 || calls > 1)`, and calculated costing was actually used (`Calculate`, or `Auto` with no recorded cost).
   Harm prevented: wrong cost-mode selection or missing aggregate-tier distortion warnings.
7. `price_events_keyed_dimensions_match_oracle` (3,885 cases).
   Property: Over every sequence of zero to three events across all five keyed dimensions (`Model`, `Session`, `Harness`, `Workspace`, `Day`) and all three modes, `Pricing::price_events` aligns 1-to-1 with `rollup()`, never emits `GroupPricing::Empty`, pins expected group membership with an in-test key oracle independent of the product's `rollup_key` (a consistent mutation of the product keying must fail, not pass silently), classifies `SingleHit`/`MultiHit`/`SingleMiss`/`MultiMiss` accurately with sorted model lists and deduplicated attempted unions, filters non-finite `cost_usd`, and accumulates per-event `usd` in exact input order.
   Harm prevented: misattributed group costs, `NaN`/`Infinity` poisoning group sums, or unintended tier aggregation across separate 1-call events.
8. `price_events_block_dimension_prices_every_bucket` (2 block widths: default 5h and 30m).
   Property: `Pricing::price_events` with `RollupBy::Block` prices every block bucket returned by `rollup()` and conserves total per-event USD across blocks, never falling through to `GroupPricing::Empty`.
   Harm prevented: silent loss of all pricing data whenever events are priced by billing block.

## Findings

Two real product bugs reproduce at `c3efb4a` and are intentionally kept as failing checks so they cannot be masked:

1. `price_events` drops pricing on every valid `RollupBy::Block` bucket (`crates/skopli-core/src/pricing/mod.rs:313,374`).
   Counterexample: Two priced `claude-sonnet-4-5` events at `2026-08-01T00:10:00.000Z` and `2026-08-01T00:45:00.000Z` with `RollupBy::Block` (`tz: "UTC"`, `block_ms: None`).
   `rollup()` emits bucket key `"2026-08-01T00:00:00.000Z"`, while `price_events` keys its internal `groups` map with `rollup_key()`, which returns the day key `"2026-08-01"` for `RollupBy::Block` (`crates/skopli-core/src/rollup.rs:172`).
   `groups.get(&entry.key)` returns `None`, producing `GroupPricing::Empty { key: "2026-08-01T00:00:00.000Z" }`, which `skopli-wire` serializes as `{"attempted":["2026-08-01T00:00:00.000Z"],"model":"2026-08-01T00:00:00.000Z","priced":false}` with no `usd`.
2. `candidate_keys` corrupts non-ASCII UTF-8 strings (`crates/skopli-core/src/pricing/match_model.rs:85-107`).
   Counterexample: `candidate_keys("claudé-4-5")`.
   `digit_dash_to_dot` iterates raw UTF-8 bytes and executes `out.push(bytes[i] as char)`, reinterpreting multi-byte UTF-8 sequences as Latin-1 code points.
   Rust returns `["claudé-4-5", "claudÃ©-4.5"]`, while TypeScript `candidateKeys("claudé-4-5")` returns `["claudé-4-5", "claudé-4.5"]`.

## Bounds and limits

- `cost_usd` enumerates 206 price shapes (flat, 1-tier, 2-tier; all cache-rate omission masks; `256`/`512` and `200_000` thresholds) across 14 token shapes plus `2^40` large counters and non-finite TS splits.
- `candidate_keys` enumerates 495 ASCII combinations across provider prefixes, route prefixes, stems (including valid and malformed Bedrock ids and overlapping digit-dash runs), and trailing dates, plus 4 non-ASCII UTF-8 strings.
- `lookup_model` enumerates all `9^3 = 729` combinations of one override and two market catalogs.
- `price_events` enumerates sequences of 0..=3 events over 6 distinct event templates across all 5 keyed dimensions and 3 modes (3,885 cases), plus 2 block widths for `RollupBy::Block`.

Not covered:

- Catalog source payload parsers (`crates/skopli-core/src/pricing/parse.rs` and `src/pricing/sources.ts`), network fetching, and on-disk TTL cache/refresh concurrency (`src/pricing/cache.ts`, `createPricing` memoization).
- Negative rates, `NaN`/`Infinity` rates inside `ModelPrice`, or token counts above `2^53` where `u64 as f64` loses unit precision.
- Non-UTC time zones for `price_events` with `RollupBy::Day` or `RollupBy::Block`, or sequences longer than 3 events.
- `group_pricing_json` serialization of `GroupPricing` results: exercised only inside failure messages, never asserted.
  The `Empty` wire shape quoted in Findings is descriptive, not verified.
- Native FFI / `createPricing` end-to-end wire round-trips across Python, Ruby, Go, Java, C#, and Swift facades.

## Assumptions

- `rust-toolchain.toml` (Rust 1.89.0) and Node 24+ are active on `PATH`.
- `Rollup` rows handed to `price_rollups` carry finite `cost_usd` (which `rollup()` guarantees).
- `MODEL_ALIASES` in `src/pricing/match.ts` is empty; if aliases are added there, `match_model.rs` and the ASCII parity corpus must be updated together.

## Real bug or modeling error

Each failing test prints the exact inputs, actual output, and expected oracle or TypeScript output.
Re-check the printed case against `crates/skopli-core/src/pricing/` and `src/pricing/` before classifying:

- It is a real bug when the documented billing, matching, or catalog-priority contract is broken: an off-by-one tier threshold, a leaked `cache_write1h` inheritance, a bypassed zero-cost short-circuit, Rust and TypeScript producing different IEEE-754 bits or candidate keys, or a rollup bucket missing its event group.
- It is a modeling error when the documented contract changed on purpose (for example a new tier mode, a new route prefix, a new `MODEL_ALIASES` entry, or a deliberate change to `tiered_aggregate` rules) and `src/lib.rs` or `tests/pricing.rs` still encodes the old contract.
  Update the oracle and test domain in the same change, explain why in the commit message, rerun the suite, and move the sync commit forward.

## Broken variants verified

Each deliberate single-line break below was applied to the working tree one at a time, confirmed caught by the named check, and reverted:

| Break                                                                         | Where                                               | Caught by                                                                                                                     |
| ----------------------------------------------------------------------------- | --------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| Change `context <= step.threshold` to `<` in whole-request tier selection     | `crates/skopli-core/src/pricing/cost.rs:130`        | `cost_usd_matches_independent_oracle_and_algebraic_laws` (`got=0.001792 want=0.001024` at `ctx=256`)                          |
| Inherit `price.cache_write1h` into a tier that omits `cache_write1h`          | `crates/skopli-core/src/pricing/cost.rs:87`         | `cost_usd_agrees_bit_exactly_with_typescript` (bit mismatch at case 227: `0x3f53b8e5c3dff2e6` vs `0x3f53bb3f65115b12`)        |
| Disable zero-cost short-circuit in `match_model`                              | `crates/skopli-core/src/pricing/match_model.rs:294` | `matcher_ascii_invariants_and_typescript_parity` (panic at case matching zero-cost key)                                       |
| Let a flat market hit return immediately instead of checking later catalogs   | `crates/skopli-core/src/pricing/mod.rs:211`         | `lookup_model_priority_lattice_holds` (`priority lattice mismatch for (Absent, FlatFallback, TieredFallback)`)                |
| Drop `entry.calls > 1` from `price_rollups` `tier_exposed`                    | `crates/skopli-core/src/pricing/mod.rs:268`         | `price_rollups_modes_and_tiered_aggregate_hold` (`mode=Calculate model=tiered-m events=1 calls=2`)                            |
| Remove `.filter(\|c\| c.is_finite())` from `price_events` recorded costs      | `crates/skopli-core/src/pricing/mod.rs:337`         | `price_events_keyed_dimensions_match_oracle` (`assertion left == right failed` on `NaN`/`Infinity`)                           |
| Change the workspace fallback in `rollup_key` from `(unknown)` to `(missing)` | `crates/skopli-core/src/rollup.rs:171`              | `price_events_keyed_dimensions_match_oracle` (group lookup panics: oracle pins `(unknown)`, product groups under `(missing)`) |

## When the verified code changes on purpose

- New `TierMode` or billing rule: update `oracle_effective_schedule` and `oracle_cost_usd` in `src/lib.rs` and add the new shape to `build_price_grid` in `tests/pricing.rs`.
- New route prefix, family alias pattern, provider prefix, or `MODEL_ALIASES` entry: add representative inputs to `ascii_model_corpus` in `tests/pricing.rs` and verify Rust/TS parity holds.
- New `PricingMode` or `GroupPricing` variant: extend the mode loops and oracle match arms in `tests/pricing.rs`.
- Fix for the two documented findings: once `price_events` keys block groups by their block window and `digit_dash_to_dot` operates on UTF-8 `char` boundaries, all 8 tests will pass; remove the resolved item from `Findings` and advance the sync commit.
