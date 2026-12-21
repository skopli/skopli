use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Serialize;
use serde_json::Value;
use skopli_core::pricing::{
    ModelPrice, PriceMap, PriceTier, Pricing, PricingCatalog, PricingMode, TierMode,
};
use skopli_core::rollup::RollupOptions;
use skopli_core::types::{TokenCounts, UsageEvent};

/// Invoke `ts-pricing.mjs` with a single JSON batch over stdin and parse the JSON stdout.
pub fn run_ts_bridge(payload: &Value) -> Value {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = manifest_dir.join("ts-pricing.mjs");
    let mut child = Command::new("node")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn node 24 for ts-pricing.mjs");
    {
        let mut stdin = child.stdin.take().expect("stdin pipe");
        serde_json::to_writer(&mut stdin, payload).expect("write payload to node");
        stdin.flush().expect("flush stdin");
    }
    let output = child.wait_with_output().expect("wait for node");
    assert!(
        output.status.success(),
        "ts-pricing.mjs failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse ts-pricing.mjs JSON output")
}

/// Serialize a `ModelPrice` including `tierMode` so the TypeScript `costUsd`
/// and `matchModel` functions see the exact same shape as the Rust core.
pub fn price_to_ts_json(price: &ModelPrice) -> Value {
    skopli_wire::wire::model_price_json(price)
}

/// Compare two JSON values with numbers compared as f64 (matching JS semantics
/// where `0.0` and `0` are the same IEEE-754 number).
pub fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(fx), Some(fy)) => fx.to_bits() == fy.to_bits(),
            _ => x == y,
        },
        (Value::Array(xa), Value::Array(ya)) => {
            xa.len() == ya.len() && xa.iter().zip(ya).all(|(x, y)| json_eq(x, y))
        }
        (Value::Object(xo), Value::Object(yo)) => {
            xo.len() == yo.len()
                && xo
                    .iter()
                    .all(|(k, v)| yo.get(k).is_some_and(|yv| json_eq(v, yv)))
        }
        _ => a == b,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OracleRates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub cache_write1h: f64,
}

/// Independent specification of effective rate schedules:
/// - `cache_read` and `cache_write` inherit from the previous level, falling
///   back to this level's `input` only when no level up to here set them.
/// - `cache_write1h` never inherits from a lower level; when omitted it is
///   always this level's `input * 2.0`.
/// - Tiers are ordered ascending by `threshold`.
pub fn oracle_effective_schedule(price: &ModelPrice) -> (OracleRates, Vec<(f64, OracleRates)>) {
    let mut sorted: Vec<PriceTier> = price.tiers().to_vec();
    sorted.sort_by(|a, b| a.threshold.total_cmp(&b.threshold));

    let mut inherited_read = price.cache_read;
    let mut inherited_write = price.cache_write;
    let base = OracleRates {
        input: price.input,
        output: price.output,
        cache_read: inherited_read.unwrap_or(price.input),
        cache_write: inherited_write.unwrap_or(price.input),
        cache_write1h: price.cache_write1h.unwrap_or(price.input * 2.0),
    };

    let mut steps = Vec::with_capacity(sorted.len());
    for tier in sorted {
        if tier.cache_read.is_some() {
            inherited_read = tier.cache_read;
        }
        if tier.cache_write.is_some() {
            inherited_write = tier.cache_write;
        }
        steps.push((
            tier.threshold,
            OracleRates {
                input: tier.input,
                output: tier.output,
                cache_read: inherited_read.unwrap_or(tier.input),
                cache_write: inherited_write.unwrap_or(tier.input),
                cache_write1h: tier.cache_write1h.unwrap_or(tier.input * 2.0),
            },
        ));
    }
    (base, steps)
}

/// Independent specification of `cost_usd` directly from the documented billing rules.
pub fn oracle_cost_usd(tokens: &TokenCounts, price: &ModelPrice) -> f64 {
    let (base, steps) = oracle_effective_schedule(price);
    let out_toks = (tokens.output as f64) + (tokens.reasoning as f64);
    let in_toks = tokens.input as f64;
    let read_toks = tokens.cache_read as f64;
    let write_total = tokens.cache_write as f64;
    let write_1h = match tokens.cache_write1h {
        Some(v) => (v.min(tokens.cache_write)) as f64,
        None => 0.0,
    };
    let write_5m = write_total - write_1h;
    let ctx = in_toks + read_toks + write_total;

    let context_charge = |r: OracleRates| {
        in_toks * r.input
            + read_toks * r.cache_read
            + write_5m * r.cache_write
            + write_1h * r.cache_write1h
    };

    if steps.is_empty() {
        return (context_charge(base) + out_toks * base.output) / 1_000_000.0;
    }

    if price.tier_mode == Some(TierMode::WholeRequest) {
        let mut active = base;
        for &(threshold, rates) in &steps {
            if ctx > threshold {
                active = rates;
            }
        }
        return (context_charge(active) + out_toks * active.output) / 1_000_000.0;
    }

    // Marginal mode: context tokens are split into intervals [0, t1], (t1, t2], ...,
    // each billed at that interval's blended context rate; output bills at base.output.
    if ctx == 0.0 {
        return (out_toks * base.output) / 1_000_000.0;
    }
    let mut intervals: Vec<(f64, OracleRates)> = Vec::with_capacity(steps.len() + 1);
    let mut low = 0.0_f64;
    let mut active = base;
    for &(threshold, rates) in &steps {
        if ctx <= threshold {
            break;
        }
        intervals.push((threshold - low, active));
        low = threshold;
        active = rates;
    }
    intervals.push((ctx - low, active));

    let ctx_usd_million: f64 = intervals
        .iter()
        .map(|&(span, rates)| span * (context_charge(rates) / ctx))
        .sum();
    (ctx_usd_million + out_toks * base.output) / 1_000_000.0
}

/// Independent check for whether `price` is a zero-cost placeholder.
pub fn oracle_is_zero_cost(price: &ModelPrice) -> bool {
    let base_vals = [
        price.input,
        price.output,
        price.cache_read.unwrap_or(0.0),
        price.cache_write.unwrap_or(0.0),
        price.cache_write1h.unwrap_or(0.0),
    ];
    if base_vals.iter().any(|&v| v != 0.0) {
        return false;
    }
    price.tiers().iter().all(|t| {
        [
            t.input,
            t.output,
            t.cache_read.unwrap_or(0.0),
            t.cache_write.unwrap_or(0.0),
            t.cache_write1h.unwrap_or(0.0),
        ]
        .iter()
        .all(|&v| v == 0.0)
    })
}

/// Independent structural check on a `candidate_keys` output vector.
pub fn check_candidate_key_invariants(model: &str, keys: &[String]) {
    for k in keys {
        assert!(
            !k.is_empty(),
            "empty candidate key produced for {model:?}: {keys:?}"
        );
    }
    let unique: BTreeSet<&String> = keys.iter().collect();
    assert_eq!(
        unique.len(),
        keys.len(),
        "duplicate candidate key produced for {model:?}: {keys:?}"
    );
    if !model.is_empty() {
        assert_eq!(
            keys.first().map(String::as_str),
            Some(model),
            "exact non-empty model must be first candidate for {model:?}: {keys:?}"
        );
    }
    // Every non-empty suffix after '/' must appear in decreasing segment length order.
    let segs: Vec<&str> = model.split('/').collect();
    let mut prev_pos: Option<usize> = None;
    for i in 1..segs.len() {
        let suffix = segs[i..].join("/");
        if suffix.is_empty() {
            continue;
        }
        let pos = keys
            .iter()
            .position(|k| k == &suffix)
            .unwrap_or_else(|| panic!("missing slash suffix {suffix:?} for {model:?}: {keys:?}"));
        if let Some(p) = prev_pos {
            assert!(
                pos >= p,
                "slash suffix {suffix:?} out of order for {model:?}: {keys:?}"
            );
        }
        prev_pos = Some(pos);
    }
}

/// Fields for building a synthetic `UsageEvent` with distinct per-dimension keys.
pub struct EventSpec<'a> {
    pub idx: usize,
    pub model: &'a str,
    pub session: &'a str,
    pub harness: &'a str,
    pub workspace: Option<&'a str>,
    pub timestamp: &'a str,
    pub tokens: TokenCounts,
    pub calls: Option<u64>,
    pub cost_usd: Option<f64>,
}

/// Construct a `UsageEvent` from an `EventSpec`.
pub fn make_event(spec: EventSpec<'_>) -> UsageEvent {
    UsageEvent {
        harness: spec.harness.to_owned(),
        timestamp: spec.timestamp.to_owned(),
        session_id: spec.session.to_owned(),
        message_id: format!("m-{}", spec.idx),
        turn: spec.idx.is_multiple_of(2),
        subagent: false,
        model: spec.model.to_owned(),
        tokens: spec.tokens,
        calls: spec.calls,
        cost_usd: spec.cost_usd,
        workspace: spec.workspace.map(str::to_owned),
        title: None,
    }
}

/// Helper to build a single-catalog `Pricing` instance.
pub fn single_catalog_pricing(
    source: &str,
    entries: Vec<(&str, ModelPrice)>,
    is_override: bool,
    mode: PricingMode,
) -> Pricing {
    let mut prices = PriceMap::new();
    for (k, v) in entries {
        prices.insert(k.to_owned(), v);
    }
    let catalog = PricingCatalog {
        source: source.to_owned(),
        fetched_at: if is_override {
            None
        } else {
            Some("2026-08-01T00:00:00.000Z".to_owned())
        },
        prices,
    };
    Pricing::new(
        vec![catalog],
        if is_override { Some(0) } else { None },
        mode,
    )
}

#[derive(Serialize)]
pub struct TsCostCase {
    pub tokens: Value,
    pub price: Value,
}

pub fn options_with(
    by: skopli_core::rollup::RollupBy,
    tz: Option<&str>,
    block_ms: Option<i64>,
) -> RollupOptions {
    RollupOptions {
        by,
        tz: tz.map(str::to_owned),
        block_ms,
    }
}
