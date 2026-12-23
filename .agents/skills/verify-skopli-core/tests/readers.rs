use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use serde_json::Value;
use skopli_core::readers::shared::date_parse_ms;
use skopli_core::time::to_iso_string;
use verify_skopli_core::readers::*;

/// Group failures by class and show the first counterexamples of each.
fn report(kind: &str, failures: Vec<(String, String)>, total: usize) {
    let mut by_class: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (class, detail) in &failures {
        by_class
            .entry(class.clone())
            .or_default()
            .push(detail.clone());
    }
    assert!(
        by_class.is_empty(),
        "{kind}: {} of {total} runs failed:\n{}",
        failures.len(),
        by_class
            .iter()
            .map(|(class, d)| format!(
                "- {class} ({} runs):\n    {}",
                d.len(),
                d[..d.len().min(8)].join("\n    ")
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// A damage class of the totality check: every byte-level damage of a file, or
/// every JSON leaf replaced by one adversarial value.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Damage {
    Bytes,
    Cell(&'static str),
}

/// Every reader survives every damage of the class to its golden input. An
/// event whose timestamp no longer parses may leave the reader, but the wire
/// read the facades call must then drop it with a diagnostic instead of
/// keeping it.
fn totality(damage: Damage) {
    let cells: Vec<_> = adversarial_values()
        .into_iter()
        .filter(|(label, _)| damage == Damage::Cell(label))
        .collect();
    let mut failures = Vec::new();
    let mut runs = 0;
    let mut unusable = 0;
    for case in golden_cases() {
        let scratch = Scratch::new("total");
        let Seed { input, ctx, opts } = seed(&case, &scratch.0);
        for rel in files_under(&input) {
            let path = input.join(&rel);
            let original = fs::read(&path).unwrap();
            let text = String::from_utf8(original.clone()).unwrap_or_default();
            let mut check = |label: String| {
                runs += 1;
                let where_ = format!("{} {} [{label}]", case.id(), rel.display());
                let result = match read(&case.harness, &ctx) {
                    Err(panic) => {
                        failures.push((
                            format!("panic in {}", case.id()),
                            format!("{where_}: {panic}"),
                        ));
                        return;
                    }
                    Ok(r) => r,
                };
                let bad = result
                    .events
                    .iter()
                    .filter(|e| date_parse_ms(&e.timestamp).is_none())
                    .count();
                if bad > 0 {
                    unusable += 1;
                    let (kept, diagnostics) = wire_read(&opts);
                    let dropped = diagnostics
                        .iter()
                        .filter(|d| d.contains("unusable timestamp"))
                        .count();
                    if kept != result.events.len() - bad || dropped != bad {
                        failures.push((
                            format!("unusable timestamp kept by the wire for {}", case.harness),
                            format!("{where_}: {bad} unusable, wire kept {kept} of {} and dropped {dropped}", result.events.len()),
                        ));
                    }
                }
            };
            if damage == Damage::Bytes {
                for (label, bytes) in damaged(&original) {
                    fs::write(&path, &bytes).unwrap();
                    check(label.to_owned());
                }
            }
            for doc in docs(&path, &text) {
                for leaf in leaves(&doc.value) {
                    for (label, replacement) in &cells {
                        let mut mutated = Doc {
                            line: doc.line,
                            value: doc.value.clone(),
                        };
                        match replacement {
                            Some(v) => *get_mut(&mut mutated.value, &leaf) = v.clone(),
                            None if leaf.is_empty() => continue,
                            None => remove(&mut mutated.value, &leaf),
                        }
                        write_doc(&path, &text, &mutated);
                        check(format!("{} = {label}", leaf.join(".")));
                    }
                }
            }
            fs::write(&path, &original).unwrap();
        }
    }
    eprintln!(
        "{damage:?}: {runs} damaged inputs, {unusable} of them left the reader with an unusable timestamp"
    );
    report(&format!("totality {damage:?}"), failures, runs);
}

/// One test per damage class, so libtest runs the classes on separate
/// threads. The last test fails when a cell value has no test of its own.
macro_rules! totality_tests {
    ($($test:ident => $damage:expr),* $(,)?) => {
        $(
            #[test]
            fn $test() {
                totality($damage);
            }
        )*

        #[test]
        fn every_damage_class_has_a_totality_test() {
            let classes: Vec<Damage> = std::iter::once(Damage::Bytes)
                .chain(adversarial_values().into_iter().map(|(label, _)| Damage::Cell(label)))
                .collect();
            assert_eq!([$($damage),*].to_vec(), classes);
        }
    };
}

totality_tests! {
    readers_never_panic_on_damaged_bytes => Damage::Bytes,
    readers_never_panic_on_null_cells => Damage::Cell("null"),
    readers_never_panic_on_empty_string_cells => Damage::Cell("empty string"),
    readers_never_panic_on_text_cells => Damage::Cell("text"),
    readers_never_panic_on_negative_cells => Damage::Cell("negative"),
    readers_never_panic_on_huge_cells => Damage::Cell("huge"),
    readers_never_panic_on_past_u64_cells => Damage::Cell("past u64"),
    readers_never_panic_on_bool_cells => Damage::Cell("bool"),
    readers_never_panic_on_object_cells => Damage::Cell("object"),
    readers_never_panic_on_array_cells => Damage::Cell("array"),
    readers_never_panic_on_removed_cells => Damage::Cell("removed"),
}

/// Silent drops the check finds in the product today. Each entry pins a
/// reader, a cell path suffix and the mutation; the check fails when one of
/// them stops reproducing so the list cannot outlive its fix.
const KNOWN_SILENT_DROPS: &[(&str, &str, &str)] = &[];

/// Token cells a reader reads around on purpose, each with the reason the
/// reader's own documentation gives. A cell matches when its harness is the
/// first field and `path=value` contains the second. An entry no mutation
/// touches fails the check so the list cannot drift from the corpus.
const IGNORED_BY_DESIGN: &[(&str, &str, &str)] = &[
    (
        "copilot",
        "data.usage.maxPromptTokens",
        "a context limit, not a token count",
    ),
    (
        "copilot",
        "data.usage.maxOutputTokens",
        "an output limit, not a token count",
    ),
    (
        "droid",
        "inclusiveTokenUsage.",
        "running session totals; the per-call counters are read from tokenUsage",
    ),
    (
        "droid",
        "lastCallTokenUsage.",
        "restates the last tokenUsage, which is read",
    ),
    (
        "droid",
        "figures.childTokenUsage.",
        "child/subagent usage; each child session has its own session file, which is read",
    ),
    (
        "droid",
        "figures.tokenUsage.bySkill.",
        "skill-scoped subset restating part of figures.tokenUsage, which is read",
    ),
    (
        "pi",
        "usage.cost.",
        "dollar costs named after the counters they price",
    ),
    (
        "prime",
        "usage.cost.",
        "dollar costs named after the counters they price",
    ),
    (
        "claude",
        "turnPosition.promptIndex",
        "a turn ordinal, not a token count",
    ),
    (
        "codebuddy",
        "providerData.rawUsage.",
        "the raw provider usage only marks the wire shape; the counters are read from message.usage",
    ),
    (
        "codebuddy",
        "providerData.usage.",
        "restates message.usage, which is read",
    ),
    (
        "gajae",
        "usage.cost.",
        "dollar costs named after the counters they price",
    ),
    (
        "omp",
        "usage.cost.",
        "dollar costs named after the counters they price",
    ),
    (
        "omp",
        "contextSnapshot.promptTokens",
        "the context size after the turn, not the request's usage",
    ),
    (
        "jcode",
        "token_usage.input_tokens",
        "provider-native input whose cache inclusion varies by wire; the cache-inclusive prompt_tokens total is read instead",
    ),
    (
        "qwen",
        "systemPayload.snapshot.promptCount",
        "prompt ordinals of the project snapshot, not token counts",
    ),
    (
        "qwen",
        "systemPayload.uiEvent.",
        "the UI event restates the usage record of the same turn, which is read",
    ),
    (
        "amp",
        "messages.",
        "per-message usage is the fallback for a thread without a usage ledger; the golden thread has one",
    ),
    (
        "claude",
        "cache_creation.ephemeral_5m_input_tokens",
        "the 5m write is cache_creation_input_tokens minus the 1h write, both of which are read",
    ),
    (
        "claude",
        "cache_creation.ephemeral_1h_input_tokens=-",
        "a negative 1h split is dropped as absent, so the record stays at zero after the bump",
    ),
    (
        "deepseek",
        "data.chunk.usage.",
        "the early chunk sample is superseded by the message usage of the same step",
    ),
    (
        "fx",
        "snapshot.input_tokens",
        "snapshot totals restate the per-model rows, which are read",
    ),
    (
        "fx",
        "snapshot.output_tokens",
        "snapshot totals restate the per-model rows, which are read",
    ),
    (
        "fx",
        "snapshot.cache_read_tokens",
        "snapshot totals restate the per-model rows, which are read",
    ),
    (
        "fx",
        "snapshot.cache_write_tokens",
        "snapshot totals restate the per-model rows, which are read",
    ),
    (
        "fx",
        "snapshot.reasoning_tokens",
        "snapshot totals restate the per-model rows, which are read",
    ),
    (
        "fx",
        "turn_summary.token_progress.",
        "fx's own running estimate (input_exact false); the usage record carries the provider counts, which are read",
    ),
    (
        "prime",
        "child_usage_attributed.",
        "usage attributed from child sessions is not the message's own usage",
    ),
    (
        "reasonix",
        "status.cumulative.promptTokens",
        "the prompt total is split into cacheHitTokens and cacheMissTokens, which are read",
    ),
    (
        "reasonix",
        "usage.promptTokens",
        "the telemetry prompt total is split into cacheHitTokens and cacheMissTokens, which are read",
    ),
    (
        "reasonix",
        "prompt=",
        "the stats prompt total is split into cache_hit and cache_miss, which are read",
    ),
    (
        "reasonix",
        "usage.coldStart.",
        "the first request's counts, restated inside the session totals, which are read",
    ),
    (
        "kimchi",
        "message.usage.cost.",
        "dollar cost per counter, not a token count",
    ),
    (
        "codex",
        "payload.usage.",
        "the token_usage_record restates the token_count event's last_token_usage, which is read",
    ),
    (
        "codex",
        "payload.turn_token_usage.",
        "the token_usage_record restates the token_count event's last_token_usage, which is read",
    ),
    (
        "codex",
        "payload.thread_token_usage.",
        "the token_usage_record restates the token_count event's total_token_usage, which is read",
    ),
    (
        "codex",
        "user_input_order",
        "the user message's position in the thread, not a token count",
    ),
    (
        "grok",
        "params.update._meta.promptIndex",
        "the prompt's position in the session, not a token count",
    ),
    (
        "grok",
        "params.update.usage.modelUsage.",
        "per-model restatement of the usage totals, which are read",
    ),
];

/// Droid turn totals are redundant only when their record also carries the
/// per-model rows the reader prefers. Without a non-empty `byModel` object the
/// same cells are authoritative and must face mutation checks.
const DROID_BY_MODEL_TOTALS: &[(&str, &str, &str)] = &[
    (
        "droid",
        "figures.tokenUsage.inputTokens=",
        "turn totals restate the per-model byModel rows, which are read",
    ),
    (
        "droid",
        "figures.tokenUsage.outputTokens=",
        "turn totals restate the per-model byModel rows, which are read",
    ),
    (
        "droid",
        "figures.tokenUsage.cacheCreationTokens=",
        "turn totals restate the per-model byModel rows, which are read",
    ),
    (
        "droid",
        "figures.tokenUsage.cacheReadTokens=",
        "turn totals restate the per-model byModel rows, which are read",
    ),
    (
        "droid",
        "figures.tokenUsage.thinkingTokens=",
        "turn totals restate the per-model byModel rows, which are read",
    ),
];

fn ignored_by_design(
    harness: &str,
    cell: &str,
    n: i64,
    doc: &Doc,
) -> Option<&'static (&'static str, &'static str, &'static str)> {
    let path_value = format!("{cell}={n}");
    if let Some(entry) = IGNORED_BY_DESIGN
        .iter()
        .find(|(h, c, _)| *h == harness && path_value.contains(c))
    {
        return Some(entry);
    }
    let restated_by_model = harness == "droid"
        && doc.value.get("type").and_then(Value::as_str) == Some("agent_turn_figures")
        && doc
            .value
            .get("figures")
            .and_then(|f| f.get("tokenUsage"))
            .and_then(|u| u.get("byModel"))
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
    if restated_by_model {
        DROID_BY_MODEL_TOTALS
            .iter()
            .find(|(h, c, _)| *h == harness && path_value.starts_with(c))
    } else {
        None
    }
}

/// Readers whose golden input holds no token cell the mapping check can
/// reach: SQLite databases, or counters inside a JSON string. The check fails
/// when this list and the set of readers with no live mutation differ.
const NO_MAPPING_COVERAGE: &[&str] = &[
    "cherrystudio",
    "goose",
    "hermes",
    "kilo",
    "kilocode",
    "kiro",
    "roo",
    "zed",
];

/// Bumping one live token cell by one moves exactly one of its own counters
/// by one, at most its derived counter by minus one, or turns the record into
/// a diagnostic; overwriting it with text never loses the record silently. A
/// cell is live when removing its record changes the events.
#[test]
fn token_cells_reach_their_own_event_field() {
    let mut failures = Vec::new();
    let mut runs = 0;
    let mut inert = 0;
    let mut covered: BTreeSet<String> = BTreeSet::new();
    let mut reproduced: BTreeSet<(&str, &str, &str)> = BTreeSet::new();
    let mut designed: BTreeSet<(&str, &str, &str)> = BTreeSet::new();
    let cases = golden_cases();
    for case in &cases {
        let scratch = Scratch::new("map");
        let Seed { input, ctx, .. } = seed(case, &scratch.0);
        let baseline = read(&case.harness, &ctx).unwrap();
        let base = Outcome::of(&baseline);
        for rel in files_under(&input) {
            let path = input.join(&rel);
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let mut live: BTreeMap<Vec<String>, bool> = BTreeMap::new();
            for doc in docs(&path, &text) {
                for leaf in leaves(&doc.value) {
                    let Some(class) = TokenClass::of(&leaf) else {
                        continue;
                    };
                    let Some(n) = integer_cell(get(&doc.value, &leaf)) else {
                        continue;
                    };
                    let record = record_of(&leaf).to_vec();
                    let key: Vec<String> = doc
                        .line
                        .iter()
                        .map(|l| l.to_string())
                        .chain(record.iter().cloned())
                        .collect();
                    let is_live = *live.entry(key).or_insert_with(|| {
                        if record.is_empty() {
                            delete_doc(&path, &text, &doc);
                        } else {
                            let mut without = Doc {
                                line: doc.line,
                                value: doc.value.clone(),
                            };
                            remove(&mut without.value, &record);
                            write_doc(&path, &text, &without);
                        }
                        let r = read(&case.harness, &ctx).unwrap();
                        fs::write(&path, &text).unwrap();
                        r.events != baseline.events
                    });
                    if !is_live {
                        inert += 1;
                        continue;
                    }
                    let cell = leaf.join(".");
                    if let Some(entry) = ignored_by_design(&case.harness, &cell, n, &doc) {
                        designed.insert(*entry);
                        continue;
                    }
                    covered.insert(case.harness.clone());
                    for label in ["+1", "text"] {
                        let mut mutated = Doc {
                            line: doc.line,
                            value: doc.value.clone(),
                        };
                        if label == "+1" {
                            bump(&mut mutated.value, &leaf, class);
                        } else {
                            *get_mut(&mut mutated.value, &leaf) = Value::from("x");
                        }
                        write_doc(&path, &text, &mutated);
                        runs += 1;
                        let outcome = Outcome::of(&read(&case.harness, &ctx).unwrap());
                        let verdict = if label == "+1" {
                            judge_bump(class, &base, &outcome)
                        } else {
                            judge_corruption(&base, &outcome)
                        };
                        if let Err((kind, detail)) = verdict {
                            if let Some(known) = KNOWN_SILENT_DROPS.iter().find(|(h, c, l)| {
                                *h == case.harness && cell.ends_with(c) && *l == label
                            }) {
                                reproduced.insert(*known);
                                continue;
                            }
                            failures.push((
                                format!("{kind} in {}", case.id()),
                                format!(
                                    "{} {}:{} {cell} {label}: {detail}",
                                    case.id(),
                                    rel.display(),
                                    doc.line.map_or(0, |l| l + 1)
                                ),
                            ));
                        }
                    }
                }
            }
            fs::write(&path, &text).unwrap();
        }
    }
    let uncovered: Vec<&str> = cases
        .iter()
        .map(|c| c.harness.as_str())
        .filter(|h| !covered.contains(*h))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if uncovered != NO_MAPPING_COVERAGE {
        failures.push((
            "mapping coverage differs from NO_MAPPING_COVERAGE".to_owned(),
            format!("readers with no live mutation: {uncovered:?}"),
        ));
    }
    for known in KNOWN_SILENT_DROPS {
        if !reproduced.contains(known) {
            failures.push((
                "known finding no longer reproduces".to_owned(),
                format!("{known:?}"),
            ));
        }
    }
    for entry in IGNORED_BY_DESIGN.iter().chain(DROID_BY_MODEL_TOTALS.iter()) {
        if !designed.contains(entry) {
            failures.push((
                "ignored-by-design entry matched no cell".to_owned(),
                format!("{entry:?}"),
            ));
        }
    }
    eprintln!(
        "{runs} live token cell mutations over {} readers, {inert} inert cells skipped, {} ignored-by-design entries exercised, {} known silent drops reproduced",
        covered.len(),
        designed.len(),
        reproduced.len()
    );
    report("mapping", failures, runs);
}

/// A diagnostic excuses exactly one vanished event and nothing else: a bump
/// that takes a neighbour with the rejected record, or alters one, is still a
/// cross-event attribution.
#[test]
fn a_diagnostic_excuses_one_vanished_event_only() {
    let event = |n: u8, input: i128| {
        let id = format!("e{n}");
        (
            (id.clone(), id.clone(), id.clone(), id),
            [input, 0, 0, 0, 0, 0],
        )
    };
    let outcome = |events: &[(Identity, [i128; 6])], diagnostics| Outcome {
        events: events.to_vec(),
        diagnostics,
    };
    let base = outcome(&[event(1, 1), event(2, 1), event(3, 1)], 0);
    let kind = |bumped: &Outcome| judge_bump(TokenClass::Input, &base, bumped).map_err(|f| f.0);
    assert_eq!(kind(&outcome(&[event(1, 1), event(3, 1)], 1)), Ok(()));
    assert_eq!(
        kind(&outcome(&[event(1, 1), event(3, 1)], 0)),
        Err("silent drop")
    );
    assert_eq!(
        kind(&outcome(&[event(1, 1)], 1)),
        Err("cross-event attribution")
    );
    assert_eq!(
        kind(&outcome(&[event(1, 1), event(3, 2)], 1)),
        Err("cross-event attribution")
    );
}

/// A cumulative cell may move its own event by one and the next by minus one
/// on the same counter; anything wider or on another counter is still a
/// cross-event attribution.
#[test]
fn a_cumulative_cell_moves_its_event_and_the_next_in_opposite_directions() {
    let event = |n: u8, input: i128, output: i128| {
        let id = format!("e{n}");
        (
            (id.clone(), "s".to_owned(), id.clone(), id),
            [input, output, 0, 0, 0, 0],
        )
    };
    let outcome = |events: &[(Identity, [i128; 6])]| Outcome {
        events: events.to_vec(),
        diagnostics: 0,
    };
    let base = outcome(&[event(1, 10, 1), event(2, 10, 1), event(3, 10, 1)]);
    let kind = |bumped: &Outcome| judge_bump(TokenClass::Input, &base, bumped).map_err(|f| f.0);
    assert_eq!(
        kind(&outcome(&[
            event(1, 11, 1),
            event(2, 9, 1),
            event(3, 10, 1)
        ])),
        Ok(())
    );
    assert_eq!(
        kind(&outcome(&[
            event(1, 11, 1),
            event(2, 9, 0),
            event(3, 10, 1)
        ])),
        Err("cross-event attribution")
    );
    assert_eq!(
        kind(&outcome(&[
            event(1, 11, 1),
            event(2, 10, 1),
            event(3, 9, 1)
        ])),
        Err("cross-event attribution")
    );

    let mut x1 = event(1, 10, 1);
    x1.0.1 = "s1".to_owned();
    let mut x2 = event(2, 10, 1);
    x2.0.1 = "s2".to_owned();
    let mut y1 = event(1, 11, 1);
    y1.0.1 = "s1".to_owned();
    let mut y2 = event(2, 9, 1);
    y2.0.1 = "s2".to_owned();
    let cross_base = outcome(&[x1, x2]);
    let cross = outcome(&[y1, y2]);
    assert_eq!(
        judge_bump(TokenClass::Input, &cross_base, &cross).map_err(|f| f.0),
        Err("cross-event attribution")
    );
}

#[test]
fn a_turn_bump_may_offset_only_its_own_session_residual() {
    let ev = |ts: &str, sess: &str, msg: &str, input: i128| {
        (
            (
                ts.to_owned(),
                sess.to_owned(),
                msg.to_owned(),
                "m".to_owned(),
            ),
            [input, 0, 0, 0, 0, 0],
        )
    };
    let outcome = |events: &[(Identity, [i128; 6])]| Outcome {
        events: events.to_vec(),
        diagnostics: 0,
    };
    let base = outcome(&[
        ev("t0", "s1", "s1:residual", 50),
        ev("t1", "s1", "turn:a", 10),
        ev("t2", "s1", "turn:b", 20),
    ]);
    let kind = |bumped: &Outcome| judge_bump(TokenClass::Input, &base, bumped).map_err(|f| f.0);
    assert_eq!(
        kind(&outcome(&[
            ev("t0", "s1", "s1:residual", 49),
            ev("t1", "s1", "turn:a", 10),
            ev("t2", "s1", "turn:b", 21),
        ])),
        Ok(())
    );
    assert_eq!(
        kind(&outcome(&[
            ev("t0", "s1", "s1:residual", 51),
            ev("t1", "s1", "turn:a", 10),
            ev("t2", "s1", "turn:b", 19),
        ])),
        Err("cross-event attribution")
    );

    let evc = |ts: &str, sess: &str, msg: &str, counts: [i128; 6]| {
        (
            (
                ts.to_owned(),
                sess.to_owned(),
                msg.to_owned(),
                "m".to_owned(),
            ),
            counts,
        )
    };
    let counter_base = outcome(&[
        evc("t0", "s1", "s1:residual", [50, 1, 0, 0, 0, 0]),
        evc("t1", "s1", "turn:a", [10, 0, 0, 0, 0, 0]),
    ]);
    let wrong_counter = outcome(&[
        evc("t0", "s1", "s1:residual", [50, 0, 0, 0, 0, 0]),
        evc("t1", "s1", "turn:a", [11, 0, 0, 0, 0, 0]),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &counter_base, &wrong_counter).map_err(|f| f.0),
        Err("cross-event attribution")
    );

    let third_changed = outcome(&[
        ev("t0", "s1", "s1:residual", 49),
        ev("t1", "s1", "turn:a", 11),
        ev("t2", "s1", "turn:b", 21),
    ]);
    let pair_base = outcome(&[
        ev("t0", "s1", "s1:residual", 50),
        ev("t1", "s1", "turn:a", 10),
        ev("t2", "s1", "turn:b", 20),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &pair_base, &third_changed).map_err(|f| f.0),
        Err("cross-event attribution")
    );
}

#[test]
fn token_cell_names_classify_reasoning() {
    let path = |parts: &[&str]| parts.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    for parts in [
        &["figures", "tokenUsage", "thinkingTokens"][..],
        &["usage", "output_tokens_details", "thinking_tokens"][..],
        &["usage", "thinking", "tokens"][..],
    ] {
        assert_eq!(
            TokenClass::of(&path(parts)),
            Some(TokenClass::Reasoning),
            "{parts:?}"
        );
    }
    for parts in [
        &["usage", "thinking_duration_ms"][..],
        &["usage", "reasoning_duration_ms"][..],
        &["usage", "thinkingLevel"][..],
        &["usage", "totalThinkingTokens"][..],
    ] {
        assert_eq!(TokenClass::of(&path(parts)), None, "{parts:?}");
    }
}

#[test]
fn residual_bump_oracles_cover_disappearance_and_cross_session_offsets() {
    let ev = |ts: &str, sess: &str, msg: &str, input: i128| {
        (
            (
                ts.to_owned(),
                sess.to_owned(),
                msg.to_owned(),
                "m".to_owned(),
            ),
            [input, 0, 0, 0, 0, 0],
        )
    };
    let outcome = |events: &[(Identity, [i128; 6])]| Outcome {
        events: events.to_vec(),
        diagnostics: 0,
    };
    let base = outcome(&[
        ev("t0", "s1", "s1:residual", 1),
        ev("t1", "s1", "turn:a", 10),
    ]);
    let kind = |bumped: &Outcome| judge_bump(TokenClass::Input, &base, bumped).map_err(|f| f.0);
    assert_eq!(kind(&outcome(&[ev("t1", "s1", "turn:a", 11)])), Ok(()));
    let two_base = outcome(&[
        ev("t0", "s1", "s1:residual", 2),
        ev("t1", "s1", "turn:a", 10),
    ]);
    let two_vanished = outcome(&[ev("t1", "s1", "turn:a", 11)]);
    assert_eq!(
        judge_bump(TokenClass::Input, &two_base, &two_vanished).map_err(|f| f.0),
        Err("cross-event attribution")
    );

    let cross_base = outcome(&[
        ev("t0", "s1", "s1:residual", 50),
        ev("t1", "s2", "turn:a", 10),
    ]);
    let cross = outcome(&[
        ev("t0", "s1", "s1:residual", 49),
        ev("t1", "s2", "turn:a", 11),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &cross_base, &cross).map_err(|f| f.0),
        Err("cross-event attribution")
    );

    let reverse_cross = outcome(&[
        ev("t0", "s1", "s1:residual", 51),
        ev("t1", "s2", "turn:a", 9),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &cross_base, &reverse_cross).map_err(|f| f.0),
        Err("cross-event attribution")
    );

    let wide_cross_base = outcome(&[
        ev("t0", "s1", "s1:residual", 50),
        ev("tm", "sx", "turn:unchanged", 5),
        ev("t1", "s2", "turn:a", 10),
    ]);
    let wide_cross = outcome(&[
        ev("t0", "s1", "s1:residual", 49),
        ev("tm", "sx", "turn:unchanged", 5),
        ev("t1", "s2", "turn:a", 11),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &wide_cross_base, &wide_cross).map_err(|f| f.0),
        Err("cross-event attribution")
    );

    let two_residual_base = outcome(&[
        ev("t0", "s1", "s1:residual", 50),
        ev("t1", "s1", "s1:residual", 10),
    ]);
    let two_residual = outcome(&[
        ev("t0", "s1", "s1:residual", 49),
        ev("t1", "s1", "s1:residual", 11),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &two_residual_base, &two_residual).map_err(|f| f.0),
        Err("cross-event attribution")
    );

    let outcome_d = |events: &[(Identity, [i128; 6])], diagnostics: usize| Outcome {
        events: events.to_vec(),
        diagnostics,
    };
    let removed_base = outcome(&[
        ev("t0", "s1", "s1:residual", 1),
        ev("t1", "s1", "turn:a", 10),
    ]);
    let diagnosed_removal = outcome_d(&[ev("t1", "s1", "turn:a", 10)], 1);
    assert_eq!(
        judge_bump(TokenClass::Input, &removed_base, &diagnosed_removal).map_err(|f| f.0),
        Ok(())
    );
    let silent_removal = outcome_d(&[ev("t1", "s1", "turn:a", 10)], 0);
    assert_eq!(
        judge_bump(TokenClass::Input, &removed_base, &silent_removal).map_err(|f| f.0),
        Err("silent drop")
    );

    let evc = |ts: &str, sess: &str, msg: &str, counts: [i128; 6]| {
        (
            (
                ts.to_owned(),
                sess.to_owned(),
                msg.to_owned(),
                "m".to_owned(),
            ),
            counts,
        )
    };
    let duplicate_base = outcome(&[
        evc("t0", "s1", "s1:residual", [1, 0, 0, 0, 0, 0]),
        evc("t1", "s1", "turn:a", [10, 100, 0, 0, 0, 0]),
        evc("t1", "s1", "turn:a", [11, 0, 0, 0, 0, 0]),
    ]);
    let duplicate_reordered = outcome(&[
        evc("t1", "s1", "turn:a", [11, 0, 0, 0, 0, 0]),
        evc("t1", "s1", "turn:a", [11, 100, 0, 0, 0, 0]),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &duplicate_base, &duplicate_reordered).map_err(|f| f.0),
        Ok(())
    );

    let zero_base = outcome(&[ev("t1", "s1", "turn:a", 10)]);
    let emerged = outcome(&[
        ev("t0", "s1", "s1:residual", 1),
        ev("t1", "s1", "turn:a", 10),
    ]);
    assert_eq!(
        judge_bump(TokenClass::Input, &zero_base, &emerged).map_err(|f| f.0),
        Ok(())
    );
}

/// Two reads of the same home are identical, the event count is the golden
/// one, and every emitted timestamp is a real instant that survives a parse
/// and format round trip.
#[test]
fn readers_are_deterministic_and_timestamps_round_trip() {
    for case in golden_cases() {
        let scratch = Scratch::new("det");
        let Seed { ctx, .. } = seed(&case, &scratch.0);
        let first = read(&case.harness, &ctx).unwrap();
        let second = read(&case.harness, &ctx).unwrap();
        assert_eq!(
            first.events,
            second.events,
            "{}: events differ between reads",
            case.id()
        );
        assert_eq!(
            first.skipped,
            second.skipped,
            "{}: skipped differ",
            case.id()
        );
        assert_eq!(
            first.warnings,
            second.warnings,
            "{}: warnings differ",
            case.id()
        );
        assert_eq!(
            first.events.len(),
            case.expected_events().len(),
            "{}: event count differs from the golden expectation",
            case.id()
        );
        for e in &first.events {
            let ms = date_parse_ms(&e.timestamp).unwrap_or_else(|| {
                panic!("{}: unparseable timestamp {:?}", case.id(), e.timestamp)
            });
            let iso = to_iso_string(ms).unwrap();
            assert_eq!(
                date_parse_ms(&iso),
                Some(ms),
                "{}: {iso} does not round trip",
                case.id()
            );
            assert!(
                e.cost_usd.is_none_or(f64::is_finite),
                "{}: non-finite cost",
                case.id()
            );
        }
    }
}
