use std::collections::{BTreeMap, BTreeSet};

use formal_verify_skopli::{
    EventSpec, check_candidate_key_invariants, json_eq, make_event, options_with, oracle_cost_usd,
    oracle_is_zero_cost, price_to_ts_json, run_ts_bridge, single_catalog_pricing,
};
use serde_json::{Value, json};
use skopli_core::pricing::{
    GroupPricing, ModelPrice, PriceLookup, PriceMap, PriceTier, Pricing, PricingCatalog,
    PricingMode, RollupPricing, TierMode, candidate_keys, cost_usd, is_zero_cost,
};
use skopli_core::rollup::{Rollup, RollupBy, rollup};
use skopli_core::types::{TokenCounts, UsageEvent};

fn tok(
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write1h: Option<u64>,
    reasoning: u64,
) -> TokenCounts {
    TokenCounts {
        input,
        output,
        cache_read,
        cache_write,
        cache_write1h,
        reasoning,
    }
}

fn tiered_price(mode: Option<TierMode>, tiers: Vec<PriceTier>) -> ModelPrice {
    ModelPrice {
        input: 2.0,
        output: 8.0,
        cache_read: Some(0.5),
        cache_write: Some(2.5),
        cache_write1h: Some(4.0),
        tiers: Some(tiers),
        tier_mode: mode,
    }
}

fn build_price_grid() -> Vec<ModelPrice> {
    let mut prices = Vec::new();
    // Flat prices covering every combination of optional cache rates omitted vs present.
    for cache_read in [None, Some(0.5)] {
        for cache_write in [None, Some(2.5)] {
            for cache_write1h in [None, Some(4.0)] {
                prices.push(ModelPrice {
                    input: 2.0,
                    output: 8.0,
                    cache_read,
                    cache_write,
                    cache_write1h,
                    tiers: None,
                    tier_mode: None,
                });
            }
        }
    }

    // 1-tier and 2-tier schedules in WholeRequest, Marginal, and default (None => Marginal),
    // exercising inheritance of cache_read/cache_write and non-inheritance of cache_write1h.
    let modes = [None, Some(TierMode::Marginal), Some(TierMode::WholeRequest)];
    for &mode in &modes {
        for base_read in [None, Some(0.25)] {
            for base_write in [None, Some(1.5)] {
                for base_1h in [None, Some(3.5)] {
                    for tier_read in [None, Some(1.0)] {
                        for tier_write in [None, Some(5.0)] {
                            for tier_1h in [None, Some(7.0)] {
                                // Exact power-of-two thresholds (256, 512) and real-world threshold (200_000).
                                prices.push(ModelPrice {
                                    input: 2.0,
                                    output: 8.0,
                                    cache_read: base_read,
                                    cache_write: base_write,
                                    cache_write1h: base_1h,
                                    tiers: Some(vec![PriceTier {
                                        threshold: 256.0,
                                        input: 4.0,
                                        output: 12.0,
                                        cache_read: tier_read,
                                        cache_write: tier_write,
                                        cache_write1h: tier_1h,
                                    }]),
                                    tier_mode: mode,
                                });
                            }
                        }
                    }
                }
            }
        }
        // Two-tier schedule (unsorted order too, tested separately for permutation invariance).
        prices.push(tiered_price(
            mode,
            vec![
                PriceTier {
                    threshold: 256.0,
                    input: 4.0,
                    output: 12.0,
                    cache_read: None,
                    cache_write: Some(5.0),
                    cache_write1h: None,
                },
                PriceTier {
                    threshold: 512.0,
                    input: 6.0,
                    output: 16.0,
                    cache_read: Some(1.5),
                    cache_write: None,
                    cache_write1h: Some(14.0),
                },
            ],
        ));
        // Realistic Anthropic-like 200k threshold.
        prices.push(tiered_price(
            mode,
            vec![PriceTier {
                threshold: 200_000.0,
                input: 6.0,
                output: 22.5,
                cache_read: Some(0.6),
                cache_write: Some(7.5),
                cache_write1h: None,
            }],
        ));
    }
    prices
}

fn build_token_grid() -> Vec<TokenCounts> {
    vec![
        tok(0, 0, 0, 0, None, 0),
        tok(0, 128, 0, 0, None, 64),
        tok(128, 64, 64, 64, None, 0), // context = 256 (exact threshold)
        tok(129, 64, 64, 64, Some(32), 16), // context = 257 (threshold + 1)
        tok(128, 64, 64, 64, Some(0), 0), // explicit 0 split
        tok(128, 64, 64, 64, Some(64), 0), // full 1h split
        tok(128, 64, 64, 64, Some(999), 0), // 1h split exceeding cache_write (clamped)
        tok(256, 32, 128, 128, Some(64), 32), // context = 512 (exact 2nd threshold)
        tok(257, 32, 128, 128, Some(200), 32), // context = 513 (2nd threshold + 1)
        tok(512, 100, 256, 256, Some(128), 50), // context = 1024 (well past 2nd threshold)
        tok(199_999, 1_000, 0, 0, None, 500), // 1 below 200k
        tok(200_000, 1_000, 0, 0, None, 500), // exact 200k
        tok(200_001, 1_000, 0, 0, None, 500), // 1 above 200k
        tok(150_000, 2_000, 50_000, 50_000, Some(25_000), 1_000), // context = 250k across cache
    ]
}

#[test]
fn cost_usd_matches_independent_oracle_and_algebraic_laws() {
    let prices = build_price_grid();
    let tokens_grid = build_token_grid();
    let mut checked = 0usize;

    for price in &prices {
        // Law 1: Zero tokens always bill $0.00.
        assert_eq!(cost_usd(&TokenCounts::default(), price), 0.0);

        // Law 2: Permutation invariance on unsorted tiers.
        let mut reversed = price.clone();
        if let Some(ref mut tiers) = reversed.tiers {
            tiers.reverse();
        }

        // Flat base copy for threshold boundary checks.
        let mut flat_base = price.clone();
        flat_base.tiers = None;
        flat_base.tier_mode = None;

        let min_threshold = price.tiers().iter().map(|t| t.threshold).reduce(f64::min);

        for tokens in &tokens_grid {
            let got = cost_usd(tokens, price);
            let want = oracle_cost_usd(tokens, price);
            assert!(
                got.is_finite() && got >= 0.0,
                "non-finite or negative cost {got}"
            );

            // Agreement with independent oracle (within 2 ULPs for floating-point rounding).
            let tol = (want.abs() * 1e-12).max(1e-15);
            assert!(
                (got - want).abs() <= tol,
                "oracle mismatch: got={got} want={want} tokens={tokens:?} price={price:?}"
            );

            // Law 2 check: reversed tier list produces bit-exact cost.
            assert_eq!(
                got.to_bits(),
                cost_usd(tokens, &reversed).to_bits(),
                "tier permutation changed cost for tokens={tokens:?} price={price:?}"
            );

            // Law 3: Reasoning tokens bill identically to output tokens.
            let folded_reasoning = TokenCounts {
                output: tokens.output + tokens.reasoning,
                reasoning: 0,
                ..tokens.clone()
            };
            assert_eq!(
                got.to_bits(),
                cost_usd(&folded_reasoning, price).to_bits(),
                "reasoning equivalence failed for tokens={tokens:?}"
            );

            // Law 4: 1h write clamping (None == Some(0), Some(v > cache_write) == Some(cache_write)).
            if tokens.cache_write1h.is_none() {
                let with_zero = TokenCounts {
                    cache_write1h: Some(0),
                    ..tokens.clone()
                };
                assert_eq!(got.to_bits(), cost_usd(&with_zero, price).to_bits());
            }
            if let Some(w1h) = tokens.cache_write1h
                && w1h > tokens.cache_write
            {
                let clamped = TokenCounts {
                    cache_write1h: Some(tokens.cache_write),
                    ..tokens.clone()
                };
                assert_eq!(got.to_bits(), cost_usd(&clamped, price).to_bits());
            }

            // Law 5: At or below the lowest threshold, tiered cost equals flat base cost.
            let ctx = (tokens.input + tokens.cache_read + tokens.cache_write) as f64;
            if let Some(t0) = min_threshold
                && ctx <= t0
            {
                let flat_got = cost_usd(tokens, &flat_base);
                assert!(
                    (got - flat_got).abs() <= tol,
                    "below/at threshold cost diverged from flat base: got={got} flat={flat_got} ctx={ctx} t0={t0}"
                );
            }

            checked += 1;
        }
    }

    // Law 6: Monotone non-decreasing tier schedule => Marginal <= WholeRequest everywhere,
    // and marginal is continuous across threshold whereas WholeRequest jumps.
    let mono_tiers = vec![
        PriceTier {
            threshold: 256.0,
            input: 4.0,
            output: 12.0,
            cache_read: Some(1.0),
            cache_write: Some(5.0),
            cache_write1h: Some(8.0),
        },
        PriceTier {
            threshold: 512.0,
            input: 8.0,
            output: 20.0,
            cache_read: Some(2.0),
            cache_write: Some(10.0),
            cache_write1h: Some(16.0),
        },
    ];
    let marginal_p = tiered_price(Some(TierMode::Marginal), mono_tiers.clone());
    let whole_p = tiered_price(Some(TierMode::WholeRequest), mono_tiers);
    for tokens in &tokens_grid {
        let m = cost_usd(tokens, &marginal_p);
        let w = cost_usd(tokens, &whole_p);
        assert!(
            m <= w + 1e-15,
            "marginal exceeded whole-request on monotone tiers: m={m} w={w} tokens={tokens:?}"
        );
    }
    let at_256 = cost_usd(&tok(256, 0, 0, 0, None, 0), &marginal_p);
    let at_257 = cost_usd(&tok(257, 0, 0, 0, None, 0), &marginal_p);
    assert!(
        ((at_257 - at_256) - 4.0 / 1_000_000.0).abs() <= 1e-15,
        "marginal discontinuity at threshold: delta={}",
        at_257 - at_256
    );
    let whole_256 = cost_usd(&tok(256, 0, 0, 0, None, 0), &whole_p);
    let whole_257 = cost_usd(&tok(257, 0, 0, 0, None, 0), &whole_p);
    assert!(
        ((whole_257 - whole_256) - (257.0 * 4.0 - 256.0 * 2.0) / 1_000_000.0).abs() <= 1e-15,
        "whole-request did not reprice entire context above threshold"
    );

    // Law 7: Flat additivity and 1h-split invariance when cache_write1h == cache_write.
    let equal_split_price = ModelPrice {
        input: 2.0,
        output: 4.0,
        cache_read: Some(0.5),
        cache_write: Some(3.0),
        cache_write1h: Some(3.0),
        tiers: None,
        tier_mode: None,
    };
    for w1h in [None, Some(0), Some(17), Some(64), Some(100)] {
        let a = cost_usd(&tok(100, 50, 20, 64, None, 10), &equal_split_price);
        let b = cost_usd(&tok(100, 50, 20, 64, w1h, 10), &equal_split_price);
        assert_eq!(a.to_bits(), b.to_bits(), "equal-rate 1h split changed cost");
    }

    // Law 8: Explicit non-inheritance of cache_write1h across tiers.
    // Base sets cache_write1h = 99.0; tier omits cache_write1h and has input = 5.0.
    // Tier MUST use 5.0 * 2.0 = 10.0, NEVER inherit 99.0!
    let non_inherit_price = ModelPrice {
        input: 2.0,
        output: 4.0,
        cache_read: Some(0.25),
        cache_write: Some(2.5),
        cache_write1h: Some(99.0),
        tiers: Some(vec![PriceTier {
            threshold: 100.0,
            input: 5.0,
            output: 10.0,
            cache_read: None,    // MUST inherit 0.25
            cache_write: None,   // MUST inherit 2.5
            cache_write1h: None, // MUST NOT inherit 99.0; must use 5.0 * 2 = 10.0
        }]),
        tier_mode: Some(TierMode::WholeRequest),
    };
    let t = tok(10, 0, 10, 100, Some(100), 0); // context = 120 > 100
    let expected: f64 = (10.0 * 5.0 + 10.0 * 0.25 + 100.0 * 10.0) / 1_000_000.0;
    assert_eq!(
        cost_usd(&t, &non_inherit_price).to_bits(),
        expected.to_bits(),
        "tier inheritance law violated"
    );

    println!("cost_usd oracle + algebraic laws: {checked} core cases verified");
}

#[test]
fn cost_usd_agrees_bit_exactly_with_typescript() {
    let prices = build_price_grid();
    let tokens_grid = build_token_grid();

    let mut cases = Vec::new();
    let mut rust_results = Vec::new();

    // Sample full Cartesian product over prices x tokens (~3,000+ cases) plus large 2^40 counters
    // and TS non-finite cacheWrite1h handling ("NaN", "Infinity").
    for price in &prices {
        for tokens in &tokens_grid {
            rust_results.push(cost_usd(tokens, price));
            cases.push(json!({
                "tokens": tokens,
                "price": price_to_ts_json(price),
            }));
        }
    }

    // Large 2^40 counters (still exact in IEEE-754 f64).
    let big = 1_u64 << 40;
    let big_tokens = tok(big, big / 2, big / 4, big / 8, Some(big / 16), big / 32);
    for price in prices.iter().take(12) {
        rust_results.push(cost_usd(&big_tokens, price));
        cases.push(json!({
            "tokens": big_tokens,
            "price": price_to_ts_json(price),
        }));
    }

    // Non-finite TS cacheWrite1h must match Rust None (0).
    let flat_p = ModelPrice {
        input: 3.0,
        output: 15.0,
        cache_read: Some(0.3),
        cache_write: Some(3.75),
        cache_write1h: Some(6.0),
        tiers: None,
        tier_mode: None,
    };
    let base_tok = tok(1000, 500, 200, 300, None, 100);
    for bad in ["NaN", "Infinity", "-Infinity"] {
        rust_results.push(cost_usd(&base_tok, &flat_p));
        cases.push(json!({
            "tokens": {
                "input": 1000,
                "output": 500,
                "cacheRead": 200,
                "cacheWrite": 300,
                "cacheWrite1h": bad,
                "reasoning": 100
            },
            "price": price_to_ts_json(&flat_p),
        }));
    }

    let ts_out = run_ts_bridge(&json!({ "kind": "cost", "cases": cases }));
    let ts_arr = ts_out.as_array().expect("array of numbers");
    assert_eq!(ts_arr.len(), rust_results.len());

    for (i, (rs, ts_val)) in rust_results.iter().zip(ts_arr.iter()).enumerate() {
        let ts_bits = u64::from_str_radix(ts_val["bits"].as_str().expect("hex bits"), 16)
            .expect("valid hex u64");
        let ts = f64::from_bits(ts_bits);
        assert_eq!(
            rs.to_bits(),
            ts_bits,
            "Rust vs TS cost_usd bit mismatch at case {i}: rust={rs} (0x{:016x}) ts={ts} (0x{:016x}) input={}",
            rs.to_bits(),
            ts_bits,
            cases[i]
        );
    }

    println!(
        "cost_usd Rust/TS bit-exact parity: {} cases verified",
        rust_results.len()
    );
}

fn ascii_model_corpus() -> Vec<String> {
    let providers = [
        "",
        "anthropic/",
        "openai/",
        "amazon-bedrock/",
        "a/b/",
        "/",
        "//",
    ];
    let routes = ["", "us.", "eu.", "apac.", "global.", "us.eu."];
    let stems = [
        "",
        "claude-sonnet-4-5",
        "claude-opus-4.6",
        "gpt-5",
        "a-1-2-3-b",
        "anthropic.claude-sonnet-4-5-20250929-v1:0",
        "anthropic.claude-haiku-3-5-v2",
        "anthropic.claude-sonnet-4-5-20250929-v1:bad",
        "anthropic.claude-1-2-v1:0",
    ];
    let dates = [
        "",
        "-20250929",
        "-2025-09-29",
        "-2025-09-29-20250929",
        "-20250929-2025-09-29",
    ];

    let mut set = BTreeSet::new();
    // Full Cartesian product over providers x routes x stems (378) plus stems x dates (45).
    for p in providers {
        for r in routes {
            for s in stems {
                set.insert(format!("{p}{r}{s}"));
            }
        }
    }
    for s in stems {
        for d in dates {
            set.insert(format!("{s}{d}"));
            set.insert(format!("us.{s}{d}"));
            set.insert(format!("openrouter/{s}{d}"));
        }
    }
    set.into_iter().collect()
}

#[test]
fn matcher_ascii_invariants_and_typescript_parity() {
    let models = ascii_model_corpus();

    // 1. candidate_keys structural invariants + exact Rust/TS parity.
    let rust_candidates: Vec<Vec<String>> = models.iter().map(|m| candidate_keys(m)).collect();
    for (m, keys) in models.iter().zip(&rust_candidates) {
        check_candidate_key_invariants(m, keys);
    }
    // Pin specific non-trivial derivations:
    assert!(
        candidate_keys("us.anthropic.claude-sonnet-4-5-20250929-v1:0")
            .contains(&"anthropic/claude-sonnet-4.5".to_owned())
    );
    assert!(
        candidate_keys("a-1-2-3-b").contains(&"a-1.2-3-b".to_owned()),
        "digit_dash_to_dot must be non-overlapping like JS /(\\d)-(\\d)/g"
    );
    assert!(
        candidate_keys("gpt-5-2025-09-29-20250929").contains(&"gpt-5".to_owned()),
        "sequential trailing date strip (-YYYYMMDD then -YYYY-MM-DD)"
    );

    let ts_cand_val = run_ts_bridge(&json!({ "kind": "candidates", "cases": models }));
    let ts_cand_arr = ts_cand_val.as_array().expect("candidates array");
    assert_eq!(ts_cand_arr.len(), rust_candidates.len());
    for (i, (m, rs)) in models.iter().zip(&rust_candidates).enumerate() {
        let ts: Vec<String> = ts_cand_arr[i]
            .as_array()
            .expect("candidate list")
            .iter()
            .map(|v| v.as_str().expect("string").to_owned())
            .collect();
        assert_eq!(
            rs, &ts,
            "candidate_keys Rust/TS mismatch for {m:?}\n  rust: {rs:?}\n  ts:   {ts:?}"
        );
    }

    // 2. is_zero_cost exhaustive over all 2^5 flat masks + all 2^5 tier masks (64 shapes + Option::None vs Some(0.0)).
    let mut zero_cases: Vec<ModelPrice> = Vec::new();
    for mask in 0_u8..32 {
        let bit = |b: u8| if (mask & (1 << b)) != 0 { 1.0 } else { 0.0 };
        zero_cases.push(ModelPrice {
            input: bit(0),
            output: bit(1),
            cache_read: Some(bit(2)),
            cache_write: Some(bit(3)),
            cache_write1h: Some(bit(4)),
            tiers: None,
            tier_mode: None,
        });
    }
    for mask in 0_u8..32 {
        let bit = |b: u8| if (mask & (1 << b)) != 0 { 1.0 } else { 0.0 };
        zero_cases.push(ModelPrice {
            input: 0.0,
            output: 0.0,
            cache_read: None,
            cache_write: None,
            cache_write1h: None,
            tiers: Some(vec![PriceTier {
                threshold: 100.0,
                input: bit(0),
                output: bit(1),
                cache_read: Some(bit(2)),
                cache_write: Some(bit(3)),
                cache_write1h: Some(bit(4)),
            }]),
            tier_mode: None,
        });
    }
    let ts_zero_payload: Vec<Value> = zero_cases.iter().map(price_to_ts_json).collect();
    let ts_zero_val = run_ts_bridge(&json!({ "kind": "zeroCost", "cases": ts_zero_payload }));
    let ts_zero_arr = ts_zero_val.as_array().expect("zeroCost array");
    for (i, p) in zero_cases.iter().enumerate() {
        let rs = is_zero_cost(p);
        let oracle = oracle_is_zero_cost(p);
        let ts = ts_zero_arr[i].as_bool().expect("bool");
        assert_eq!(rs, oracle, "is_zero_cost oracle mismatch for {p:?}");
        assert_eq!(rs, ts, "is_zero_cost Rust/TS mismatch for {p:?}");
    }

    // 3. match_model parity + zero-cost short-circuit across catalog subsets.
    let zero_p = ModelPrice::flat(0.0, 0.0);
    let paid_p = ModelPrice::flat(3.0, 15.0);
    let paid_alt = ModelPrice::flat(5.0, 20.0);

    let match_models = [
        "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
        "anthropic/claude-sonnet-4-5-20250929",
        "openai/gpt-5-2025-09-29",
        "unknown-model",
    ];
    let catalog_shapes: Vec<Vec<(&str, ModelPrice)>> = vec![
        vec![],
        vec![
            (
                "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                zero_p.clone(),
            ),
            ("anthropic/claude-sonnet-4.5", paid_p.clone()),
        ],
        vec![("anthropic/claude-sonnet-4.5", paid_p.clone())],
        vec![
            ("claude-sonnet-4-5", paid_alt.clone()),
            ("anthropic/claude-sonnet-4-5-20250929", zero_p.clone()),
        ],
        vec![("gpt-5", paid_p.clone())],
        vec![("gpt-5", zero_p.clone())],
    ];

    let mut ts_match_cases = Vec::new();
    let mut rs_match_results = Vec::new();
    for m in match_models {
        for shape in &catalog_shapes {
            for skip_zero_cost in [false, true] {
                let pricing = single_catalog_pricing(
                    "test",
                    shape.clone(),
                    !skip_zero_cost,
                    PricingMode::Calculate,
                );
                let lookup = pricing.lookup_model(m);
                rs_match_results.push(lookup);
                let entries: Vec<Value> = shape
                    .iter()
                    .map(|(k, p)| json!([k, price_to_ts_json(p)]))
                    .collect();
                ts_match_cases.push(json!({
                    "model": m,
                    "entries": entries,
                    "skipZeroCost": skip_zero_cost,
                }));
            }
        }
    }

    let ts_match_val = run_ts_bridge(&json!({ "kind": "match", "cases": ts_match_cases }));
    let ts_match_arr = ts_match_val.as_array().expect("match array");
    for (i, (rs, ts)) in rs_match_results.iter().zip(ts_match_arr.iter()).enumerate() {
        let ts_hit = ts["hit"].as_bool().expect("hit bool");
        match rs {
            PriceLookup::Hit(h) => {
                assert!(ts_hit, "case {i}: rust hit ({h:?}) but ts missed ({ts})");
                assert_eq!(
                    h.key,
                    ts["key"].as_str().unwrap(),
                    "case {i}: matched key differs"
                );
                assert!(
                    json_eq(&price_to_ts_json(&h.price), &ts["price"]),
                    "case {i}: matched price differs: rust={} ts={}",
                    price_to_ts_json(&h.price),
                    ts["price"]
                );
            }
            PriceLookup::Miss(miss) => {
                assert!(
                    !ts_hit,
                    "case {i}: rust missed ({miss:?}) but ts hit ({ts})"
                );
                assert_eq!(
                    miss.key.as_deref(),
                    ts["zeroCostKey"].as_str(),
                    "case {i}: zeroCostKey differs"
                );
                // Note: Rust skips empty catalogs before calling match_model, so attempted is [] on empty catalog.
                let is_empty_catalog = ts_match_cases[i]["entries"].as_array().unwrap().is_empty();
                if !is_empty_catalog {
                    let ts_attempted: Vec<String> = ts["attempted"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_owned())
                        .collect();
                    assert_eq!(miss.attempted, ts_attempted, "case {i}: attempted differs");
                }
            }
        }
    }

    // Explicit short-circuit check: when the highest-confidence key is zero-cost and
    // skip_zero_cost=true, a lower-confidence paid key in the SAME catalog MUST NOT match.
    let sc = single_catalog_pricing(
        "market",
        vec![
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", zero_p),
            ("anthropic/claude-sonnet-4.5", paid_p),
        ],
        false,
        PricingMode::Calculate,
    );
    match sc.lookup_model("us.anthropic.claude-sonnet-4-5-20250929-v1:0") {
        PriceLookup::Miss(m) => {
            assert_eq!(m.reason.as_deref(), Some("zeroCost"));
            assert_eq!(
                m.key.as_deref(),
                Some("us.anthropic.claude-sonnet-4-5-20250929-v1:0")
            );
        }
        PriceLookup::Hit(h) => {
            panic!("zero-cost placeholder failed to short-circuit catalog: {h:?}")
        }
    }

    println!(
        "matcher ASCII invariants + Rust/TS parity: {} candidate strings, {} zeroCost masks, {} match cases verified",
        models.len(),
        zero_cases.len(),
        rs_match_results.len()
    );
}

/// Real product finding check: `candidate_keys` must preserve non-ASCII UTF-8
/// characters and agree with TypeScript `candidateKeys`.
#[test]
fn matcher_utf8_preserves_non_ascii_and_matches_typescript() {
    let utf8_models = ["claudé-4-5", "modèle-3-5", "模型-1-2", "foo–bar-1-2"];
    let ts_val = run_ts_bridge(&json!({ "kind": "candidates", "cases": utf8_models }));
    let ts_arr = ts_val.as_array().expect("candidates array");

    for (i, m) in utf8_models.iter().enumerate() {
        let rs = candidate_keys(m);
        let ts: Vec<String> = ts_arr[i]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            rs, ts,
            "non-ASCII UTF-8 corruption in candidate_keys for {m:?}\n  rust: {rs:?}\n  ts:   {ts:?}"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    Absent,
    Empty,
    Miss,
    ZeroExact,
    ZeroExactPlusPaidFallback,
    FlatFallback,
    FlatExact,
    TieredFallback,
    TieredExact,
}

fn slot_to_catalog(
    name: &str,
    slot: SlotKind,
    is_override: bool,
    exact_key: &str,
    fallback_key: &str,
) -> Option<PricingCatalog> {
    if slot == SlotKind::Absent {
        return None;
    }
    let mut prices = PriceMap::new();
    let zero = ModelPrice::flat(0.0, 0.0);
    let flat = ModelPrice::flat(
        if name == "override" {
            1.0
        } else if name == "m1" {
            2.0
        } else {
            3.0
        },
        10.0,
    );
    let tiered = ModelPrice {
        input: if name == "override" {
            1.5
        } else if name == "m1" {
            2.5
        } else {
            3.5
        },
        output: 12.0,
        cache_read: None,
        cache_write: None,
        cache_write1h: None,
        tiers: Some(vec![PriceTier {
            threshold: 200_000.0,
            input: 6.0,
            output: 20.0,
            cache_read: None,
            cache_write: None,
            cache_write1h: None,
        }]),
        tier_mode: Some(TierMode::WholeRequest),
    };
    match slot {
        SlotKind::Absent => unreachable!(),
        SlotKind::Empty => {}
        SlotKind::Miss => {
            prices.insert("other-model".to_owned(), flat);
        }
        SlotKind::ZeroExact => {
            prices.insert(exact_key.to_owned(), zero);
        }
        SlotKind::ZeroExactPlusPaidFallback => {
            prices.insert(exact_key.to_owned(), zero);
            prices.insert(fallback_key.to_owned(), flat);
        }
        SlotKind::FlatFallback => {
            prices.insert(fallback_key.to_owned(), flat);
        }
        SlotKind::FlatExact => {
            prices.insert(exact_key.to_owned(), flat);
        }
        SlotKind::TieredFallback => {
            prices.insert(fallback_key.to_owned(), tiered);
        }
        SlotKind::TieredExact => {
            prices.insert(exact_key.to_owned(), tiered);
        }
    }
    Some(PricingCatalog {
        source: name.to_owned(),
        fetched_at: if is_override {
            None
        } else {
            Some("2026-08-01T00:00:00Z".to_owned())
        },
        prices,
    })
}

/// Independent priority-lattice oracle for `Pricing::lookup_model`.
fn oracle_lookup(
    ov: SlotKind,
    m1: SlotKind,
    m2: SlotKind,
    exact_key: &str,
    fallback_key: &str,
) -> Result<(&'static str, &'static str), Option<&'static str>> {
    // Returns Ok((winning_source, matched_key_kind)) or Err(zero_cost_key_if_any).
    // 1. Override catalog (never skips zero-cost, wins immediately on any hit).
    match ov {
        SlotKind::ZeroExact
        | SlotKind::ZeroExactPlusPaidFallback
        | SlotKind::FlatExact
        | SlotKind::TieredExact => {
            return Ok(("override", "exact"));
        }
        SlotKind::FlatFallback | SlotKind::TieredFallback => {
            return Ok(("override", "fallback"));
        }
        SlotKind::Absent | SlotKind::Empty | SlotKind::Miss => {}
    }

    // 2. Market catalogs: first tiered hit wins outright; else first flat hit wins;
    // zero-cost exact short-circuits its own catalog and records first zeroCost key.
    let mut first_flat: Option<(&'static str, &'static str)> = None;
    let mut first_zero: Option<&'static str> = None;

    for (src, slot) in [("m1", m1), ("m2", m2)] {
        match slot {
            SlotKind::Absent | SlotKind::Empty | SlotKind::Miss => {}
            SlotKind::ZeroExact | SlotKind::ZeroExactPlusPaidFallback => {
                if first_zero.is_none() {
                    first_zero = Some("exact");
                }
            }
            SlotKind::FlatExact => {
                if first_flat.is_none() {
                    first_flat = Some((src, "exact"));
                }
            }
            SlotKind::FlatFallback => {
                if first_flat.is_none() {
                    first_flat = Some((src, "fallback"));
                }
            }
            SlotKind::TieredExact => return Ok((src, "exact")),
            SlotKind::TieredFallback => return Ok((src, "fallback")),
        }
    }

    let _ = (exact_key, fallback_key);
    if let Some(hit) = first_flat {
        return Ok(hit);
    }
    Err(first_zero)
}

#[test]
fn lookup_model_priority_lattice_holds() {
    let model = "anthropic/claude-sonnet-4-5-20250929";
    let exact_key = model;
    let fallback_key = "claude-sonnet-4-5";

    let all_slots = [
        SlotKind::Absent,
        SlotKind::Empty,
        SlotKind::Miss,
        SlotKind::ZeroExact,
        SlotKind::ZeroExactPlusPaidFallback,
        SlotKind::FlatFallback,
        SlotKind::FlatExact,
        SlotKind::TieredFallback,
        SlotKind::TieredExact,
    ];

    let mut checked = 0usize;
    for &ov in &all_slots {
        for &m1 in &all_slots {
            for &m2 in &all_slots {
                let mut catalogs = Vec::new();
                let mut override_index = None;
                if let Some(c) = slot_to_catalog("override", ov, true, exact_key, fallback_key) {
                    override_index = Some(catalogs.len());
                    catalogs.push(c);
                }
                if let Some(c) = slot_to_catalog("m1", m1, false, exact_key, fallback_key) {
                    catalogs.push(c);
                }
                if let Some(c) = slot_to_catalog("m2", m2, false, exact_key, fallback_key) {
                    catalogs.push(c);
                }

                let pricing = Pricing::new(catalogs, override_index, PricingMode::Calculate);
                let got = pricing.lookup_model(model);
                let want = oracle_lookup(ov, m1, m2, exact_key, fallback_key);

                match (got, want) {
                    (PriceLookup::Hit(h), Ok((want_src, want_key_kind))) => {
                        let want_key = if want_key_kind == "exact" {
                            exact_key
                        } else {
                            fallback_key
                        };
                        assert_eq!(
                            (h.source.as_str(), h.key.as_str()),
                            (want_src, want_key),
                            "priority lattice mismatch for ({ov:?}, {m1:?}, {m2:?})"
                        );
                    }
                    (PriceLookup::Miss(miss), Err(want_zero)) => {
                        let want_reason = want_zero.map(|_| "zeroCost");
                        let want_key = want_zero.map(|_| exact_key);
                        assert_eq!(
                            (miss.reason.as_deref(), miss.key.as_deref()),
                            (want_reason, want_key),
                            "miss reason/key mismatch for ({ov:?}, {m1:?}, {m2:?})"
                        );
                        // Attempted must be empty iff no non-empty catalog was searched, else exact candidate_keys(model).
                        let any_non_empty = [ov, m1, m2]
                            .iter()
                            .any(|s| !matches!(s, SlotKind::Absent | SlotKind::Empty));
                        if any_non_empty {
                            assert_eq!(miss.attempted, candidate_keys(model));
                        } else {
                            assert!(miss.attempted.is_empty());
                        }
                    }
                    (g, w) => panic!(
                        "hit/miss mismatch for ({ov:?}, {m1:?}, {m2:?}): got={g:?} want={w:?}"
                    ),
                }
                checked += 1;
            }
        }
    }

    println!("lookup_model priority lattice: {checked} 3-catalog combinations verified");
}

#[test]
fn price_rollups_modes_and_tiered_aggregate_hold() {
    let flat_p = ModelPrice::flat(2.0, 8.0);
    let tiered_p = tiered_price(
        Some(TierMode::WholeRequest),
        vec![PriceTier {
            threshold: 200_000.0,
            input: 6.0,
            output: 20.0,
            cache_read: None,
            cache_write: None,
            cache_write1h: None,
        }],
    );
    let zero_p = ModelPrice::flat(0.0, 0.0);

    let models = ["flat-m", "tiered-m", "zero-m", "missing-m"];
    let modes = [
        PricingMode::Calculate,
        PricingMode::Display,
        PricingMode::Auto,
    ];
    let counts = [(1_u64, 1_u64), (1, 2), (2, 2), (3, 5)];
    let recorded_opts = [None, Some(0.0), Some(0.75)];
    let token_opts = [
        tok(100_000, 10_000, 0, 0, None, 0),
        tok(250_000, 10_000, 0, 0, None, 5_000),
    ];

    let mut checked = 0usize;
    for &mode in &modes {
        let pricing = single_catalog_pricing(
            "market",
            vec![
                ("flat-m", flat_p.clone()),
                ("tiered-m", tiered_p.clone()),
                ("zero-m", zero_p.clone()),
            ],
            false,
            mode,
        );

        for &m in &models {
            for &(events, calls) in &counts {
                for &recorded in &recorded_opts {
                    for tokens in &token_opts {
                        let row = Rollup {
                            key: m.to_owned(),
                            tokens: tokens.clone(),
                            events,
                            turns: 1,
                            calls,
                            cost_usd: recorded,
                        };
                        let res = pricing.price_rollups(std::slice::from_ref(&row));
                        assert_eq!(res.len(), 1);
                        assert_eq!(res[0].rollup, row);

                        match &res[0].pricing {
                            RollupPricing::Hit {
                                hit,
                                usd,
                                tiered_aggregate,
                            } => {
                                assert!(m == "flat-m" || m == "tiered-m");
                                let calc = oracle_cost_usd(tokens, &hit.price);
                                let want_usd = match mode {
                                    PricingMode::Calculate => calc,
                                    PricingMode::Display => recorded.unwrap_or(0.0),
                                    PricingMode::Auto => recorded.unwrap_or(calc),
                                };
                                assert!((*usd - want_usd).abs() <= 1e-12);
                                let want_tiered_agg = (m == "tiered-m")
                                    && (events > 1 || calls > 1)
                                    && (mode == PricingMode::Calculate
                                        || (mode == PricingMode::Auto && recorded.is_none()));
                                assert_eq!(
                                    *tiered_aggregate, want_tiered_agg,
                                    "tiered_aggregate mismatch for mode={mode:?} model={m} events={events} calls={calls} recorded={recorded:?}"
                                );
                            }
                            RollupPricing::Miss { miss, usd } => {
                                assert!(m == "zero-m" || m == "missing-m");
                                let want_usd = match mode {
                                    PricingMode::Calculate => None,
                                    PricingMode::Display => Some(recorded.unwrap_or(0.0)),
                                    PricingMode::Auto => recorded,
                                };
                                assert_eq!(*usd, want_usd);
                                if m == "zero-m" {
                                    assert_eq!(miss.reason.as_deref(), Some("zeroCost"));
                                    assert_eq!(miss.key.as_deref(), Some("zero-m"));
                                } else {
                                    assert_eq!(miss.reason, None);
                                }
                            }
                        }
                        checked += 1;
                    }
                }
            }
        }
    }

    println!("price_rollups modes + tiered_aggregate: {checked} cases verified");
}

/// Independent expected-group key derivation for keyed dimensions, pinning the
/// documented contract inside the test instead of calling the product's
/// `rollup_key`: Model/Session/Harness group by the dimension value verbatim,
/// Workspace falls back to `"(unknown)"`, and Day groups by the UTC calendar
/// date, which for the always-Z-suffixed UTC corpus timestamps is the date
/// prefix. A consistent change inside the product's `rollup_key` must fail this
/// oracle rather than pass silently; divergence between `rollup()` bucket keys
/// and `price_events` grouping is caught separately because `by_key` lookup
/// panics on any bucket key the pinned oracle never produced.
fn oracle_group_key(ev: &UsageEvent, by: RollupBy) -> String {
    match by {
        RollupBy::Model => ev.model.clone(),
        RollupBy::Session => ev.session_id.clone(),
        RollupBy::Harness => ev.harness.clone(),
        RollupBy::Workspace => ev
            .workspace
            .clone()
            .unwrap_or_else(|| "(unknown)".to_owned()),
        RollupBy::Day => ev
            .timestamp
            .get(..10)
            .expect("corpus timestamps are RFC3339 UTC")
            .to_owned(),
        RollupBy::Block => unreachable!("keyed-dimension oracle never sees RollupBy::Block"),
    }
}

#[test]
fn price_events_keyed_dimensions_match_oracle() {
    let flat_p = ModelPrice::flat(2.0, 8.0);
    let tiered_p = tiered_price(
        Some(TierMode::WholeRequest),
        vec![PriceTier {
            threshold: 200_000.0,
            input: 6.0,
            output: 20.0,
            cache_read: None,
            cache_write: None,
            cache_write1h: None,
        }],
    );
    let zero_p = ModelPrice::flat(0.0, 0.0);

    // Event templates: distinct harness/session/workspace/day/model/calls/cost shapes.
    let templates = [
        // 0: flat model, 1 call, no recorded cost, day 1, session s1
        make_event(EventSpec {
            idx: 0,
            model: "flat-m",
            session: "s1",
            harness: "h1",
            workspace: Some("w1"),
            timestamp: "2026-08-01T01:00:00.000Z",
            tokens: tok(150_000, 1_000, 0, 0, None, 0),
            calls: Some(1),
            cost_usd: None,
        }),
        // 1: tiered model, 1 call, below 200k individually (2 of them total 300k > 200k!), no recorded cost, day 1, session s1
        make_event(EventSpec {
            idx: 1,
            model: "tiered-m",
            session: "s1",
            harness: "h1",
            workspace: Some("w1"),
            timestamp: "2026-08-01T02:00:00.000Z",
            tokens: tok(150_000, 1_000, 0, 0, None, 0),
            calls: None,
            cost_usd: None,
        }),
        // 2: tiered model, calls=3 (multi-call!), finite recorded cost 0.5, day 1, session s2
        make_event(EventSpec {
            idx: 2,
            model: "tiered-m",
            session: "s2",
            harness: "h2",
            workspace: None,
            timestamp: "2026-08-01T03:00:00.000Z",
            tokens: tok(150_000, 1_000, 0, 0, None, 0),
            calls: Some(3),
            cost_usd: Some(0.5),
        }),
        // 3: zero-cost model, NaN cost_usd (must be filtered out!), day 2, session s1
        make_event(EventSpec {
            idx: 3,
            model: "zero-m",
            session: "s1",
            harness: "h1",
            workspace: Some("w2"),
            timestamp: "2026-08-02T01:00:00.000Z",
            tokens: tok(1_000, 500, 0, 0, None, 0),
            calls: Some(1),
            cost_usd: Some(f64::NAN),
        }),
        // 4: missing model, finite recorded cost 0.25, day 2, session s2
        make_event(EventSpec {
            idx: 4,
            model: "missing-m",
            session: "s2",
            harness: "h2",
            workspace: Some("w1"),
            timestamp: "2026-08-02T02:00:00.000Z",
            tokens: tok(1_000, 500, 0, 0, None, 0),
            calls: Some(1),
            cost_usd: Some(0.25),
        }),
        // 5: flat model, Infinity cost_usd (must be filtered out!), day 2, session s1
        make_event(EventSpec {
            idx: 5,
            model: "flat-m",
            session: "s1",
            harness: "h2",
            workspace: None,
            timestamp: "2026-08-02T03:00:00.000Z",
            tokens: tok(2_000, 500, 0, 0, None, 0),
            calls: Some(1),
            cost_usd: Some(f64::INFINITY),
        }),
    ];

    // Enumerate all sequences of length 0..=3 (with repetition, 1 + 6 + 36 + 216 = 259 sequences).
    let mut seqs: Vec<Vec<usize>> = vec![vec![]];
    for a in 0..templates.len() {
        seqs.push(vec![a]);
        for b in 0..templates.len() {
            seqs.push(vec![a, b]);
            for c in 0..templates.len() {
                seqs.push(vec![a, b, c]);
            }
        }
    }

    let keyed_dims = [
        RollupBy::Model,
        RollupBy::Session,
        RollupBy::Harness,
        RollupBy::Workspace,
        RollupBy::Day,
    ];
    let modes = [
        PricingMode::Calculate,
        PricingMode::Display,
        PricingMode::Auto,
    ];

    let mut checked = 0usize;
    for &mode in &modes {
        let pricing = single_catalog_pricing(
            "market",
            vec![
                ("flat-m", flat_p.clone()),
                ("tiered-m", tiered_p.clone()),
                ("zero-m", zero_p.clone()),
            ],
            false,
            mode,
        );

        for &by in &keyed_dims {
            let opts = options_with(by, Some("UTC"), None);
            for seq in &seqs {
                let events: Vec<_> = seq.iter().map(|&i| templates[i].clone()).collect();
                let want_rollups = rollup(&events, &opts);
                let got = pricing.price_events(&events, &opts);

                assert_eq!(got.len(), want_rollups.len());

                // Build independent per-group oracle from input events in exact input order.
                let mut by_key: BTreeMap<String, Vec<usize>> = BTreeMap::new();
                for (pos, ev) in events.iter().enumerate() {
                    by_key
                        .entry(oracle_group_key(ev, by))
                        .or_default()
                        .push(pos);
                }

                for (group, want_rollup) in got.iter().zip(&want_rollups) {
                    assert_eq!(group.rollup, *want_rollup);
                    let member_idxs = &by_key[&want_rollup.key];

                    let mut expected_usd = 0.0_f64;
                    let mut all_priced = true;
                    let mut models_seen: BTreeSet<&str> = BTreeSet::new();
                    let mut multi_call = false;
                    let mut first_tiered = false;
                    let mut attempted_union: Vec<String> = Vec::new();

                    for &pos in member_idxs {
                        let ev = &events[pos];
                        models_seen.insert(&ev.model);
                        if ev.calls.unwrap_or(1) > 1 {
                            multi_call = true;
                        }
                        let recorded = ev.cost_usd.filter(|c| c.is_finite());
                        match pricing.lookup_model(&ev.model) {
                            PriceLookup::Hit(h) => {
                                if models_seen.len() == 1 && h.price.is_tiered() {
                                    first_tiered = true;
                                }
                                let calc = cost_usd(&ev.tokens, &h.price);
                                expected_usd += match mode {
                                    PricingMode::Calculate => calc,
                                    PricingMode::Display => recorded.unwrap_or(0.0),
                                    PricingMode::Auto => recorded.unwrap_or(calc),
                                };
                            }
                            PriceLookup::Miss(miss) => {
                                all_priced = false;
                                expected_usd += match mode {
                                    PricingMode::Calculate => 0.0,
                                    PricingMode::Display | PricingMode::Auto => {
                                        recorded.unwrap_or(0.0)
                                    }
                                };
                                for a in miss.attempted {
                                    if !attempted_union.contains(&a) {
                                        attempted_union.push(a);
                                    }
                                }
                            }
                        }
                    }

                    match &group.pricing {
                        GroupPricing::Empty { key } => {
                            panic!(
                                "unexpected GroupPricing::Empty for keyed dim {by:?} key={key:?}"
                            );
                        }
                        GroupPricing::SingleHit {
                            model,
                            usd,
                            tiered_aggregate,
                            ..
                        } => {
                            assert!(all_priced && models_seen.len() == 1);
                            assert_eq!(model.as_str(), *models_seen.iter().next().unwrap());
                            assert_eq!(usd.to_bits(), expected_usd.to_bits());
                            let want_ta =
                                multi_call && first_tiered && mode != PricingMode::Display;
                            assert_eq!(*tiered_aggregate, want_ta);
                        }
                        GroupPricing::MultiHit { usd, models } => {
                            assert!(all_priced && models_seen.len() > 1);
                            let want_models: Vec<String> =
                                models_seen.iter().map(|s| (*s).to_owned()).collect();
                            assert_eq!(models, &want_models);
                            assert_eq!(usd.to_bits(), expected_usd.to_bits());
                        }
                        GroupPricing::SingleMiss { usd, .. } => {
                            assert!(!all_priced && models_seen.len() == 1);
                            let want_usd = if mode == PricingMode::Calculate {
                                None
                            } else {
                                Some(expected_usd)
                            };
                            assert_eq!(usd.map(f64::to_bits), want_usd.map(f64::to_bits));
                        }
                        GroupPricing::MultiMiss {
                            key,
                            attempted,
                            usd,
                        } => {
                            assert!(!all_priced && models_seen.len() > 1);
                            assert_eq!(key, &want_rollup.key);
                            assert_eq!(attempted, &attempted_union);
                            let want_usd = if mode == PricingMode::Calculate {
                                None
                            } else {
                                Some(expected_usd)
                            };
                            assert_eq!(usd.map(f64::to_bits), want_usd.map(f64::to_bits));
                        }
                    }
                }
                checked += 1;
            }
        }
    }

    println!("price_events keyed dimensions: {checked} cases verified");
}

/// Real product finding check: `Pricing::price_events` with `RollupBy::Block`
/// must price every block bucket produced by `rollup()` rather than falling
/// through to `GroupPricing::Empty`.
#[test]
fn price_events_block_dimension_prices_every_bucket() {
    let pricing = single_catalog_pricing(
        "market",
        vec![("claude-sonnet-4-5", ModelPrice::flat(3.0, 15.0))],
        false,
        PricingMode::Calculate,
    );
    let events = vec![
        make_event(EventSpec {
            idx: 0,
            model: "claude-sonnet-4-5",
            session: "s1",
            harness: "claude",
            workspace: Some("w1"),
            timestamp: "2026-08-01T00:10:00.000Z",
            tokens: tok(1_000_000, 0, 0, 0, None, 0),
            calls: Some(1),
            cost_usd: None,
        }),
        make_event(EventSpec {
            idx: 1,
            model: "claude-sonnet-4-5",
            session: "s2",
            harness: "claude",
            workspace: Some("w1"),
            timestamp: "2026-08-01T00:45:00.000Z",
            tokens: tok(1_000_000, 0, 0, 0, None, 0),
            calls: Some(1),
            cost_usd: None,
        }),
    ];

    for block_ms in [None, Some(1_800_000)] {
        let opts = options_with(RollupBy::Block, Some("UTC"), block_ms);
        let groups = pricing.price_events(&events, &opts);
        assert!(!groups.is_empty());

        let mut total_usd = 0.0_f64;
        for g in &groups {
            match &g.pricing {
                GroupPricing::SingleHit { usd, .. } => total_usd += *usd,
                other => panic!(
                    "RollupBy::Block (block_ms={block_ms:?}) bucket {:?} was not priced: got {other:?} (wire: {})",
                    g.rollup.key,
                    skopli_wire::wire::group_pricing_json(other)
                ),
            }
        }
        assert!(
            (total_usd - 6.0).abs() <= 1e-12,
            "total block USD should conserve per-event sum ($6.00), got {total_usd}"
        );
    }
}
