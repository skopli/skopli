use serde::de::{self, Visitor};

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// An ignored JSON value validated with the same numeric-range, Unicode-string,
/// and recursion limits as `serde_json::Value`, but not materialized. Unlike
/// `serde::de::IgnoredAny`, this uses ordinary `deserialize_any`, so malformed
/// values in unmodeled fields still invalidate the enclosing JSON exactly as
/// they did before the selective readers.
pub struct ValidatedIgnoredAny;

impl<'de> serde::Deserialize<'de> for ValidatedIgnoredAny {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ValidatedIgnoredVisitor)
    }
}

struct ValidatedIgnoredVisitor;

impl<'de> serde::de::Visitor<'de> for ValidatedIgnoredVisitor {
    type Value = ValidatedIgnoredAny;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(ValidatedIgnoredAny)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {}
        Ok(ValidatedIgnoredAny)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while map
            .next_entry::<std::borrow::Cow<'de, str>, ValidatedIgnoredAny>()?
            .is_some()
        {}
        Ok(ValidatedIgnoredAny)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum NumberValue {
    I64(i64),
    U64(u64),
    F64(f64),
}

pub(crate) enum ScalarValue {
    String(String),
    Number(NumberValue),
    Bool(bool),
    Other,
}

impl<'de> Deserialize<'de> for ScalarValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(ScalarVisitor)
    }
}

struct ScalarVisitor;

impl<'de> Visitor<'de> for ScalarVisitor {
    type Value = ScalarValue;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(ScalarValue::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(ScalarValue::Number(NumberValue::I64(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(ScalarValue::Number(NumberValue::U64(value)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(ScalarValue::Number(NumberValue::F64(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(ScalarValue::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(ScalarValue::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(ScalarValue::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(ScalarValue::Other)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: de::SeqAccess<'de>,
    {
        while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {}
        Ok(ScalarValue::Other)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        while map
            .next_entry::<ValidatedIgnoredAny, ValidatedIgnoredAny>()?
            .is_some()
        {}
        Ok(ScalarValue::Other)
    }
}

pub(crate) enum CellValue {
    Scalar(ScalarValue),
    Null,
    Other,
}

impl<'de> Deserialize<'de> for CellValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(CellVisitor)
    }
}

struct CellVisitor;

impl<'de> serde::de::Visitor<'de> for CellVisitor {
    type Value = CellValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a token count cell")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(CellValue::Scalar(ScalarValue::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(CellValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::I64(value),
        )))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(CellValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::U64(value),
        )))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(CellValue::Scalar(ScalarValue::Number(
            crate::types::NumberValue::F64(value),
        )))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(CellValue::Scalar(ScalarValue::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(CellValue::Scalar(ScalarValue::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(CellValue::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(CellValue::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {}
        Ok(CellValue::Other)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while map
            .next_entry::<ValidatedIgnoredAny, ValidatedIgnoredAny>()?
            .is_some()
        {}
        Ok(CellValue::Other)
    }
}

pub(crate) fn cell_f64(value: Option<&CellValue>) -> Option<f64> {
    match value {
        Some(CellValue::Scalar(value)) => scalar_f64(value),
        _ => None,
    }
}

pub(crate) fn required_cell_value(value: Option<&CellValue>) -> Option<u64> {
    cell_f64(value).filter(|n| *n >= 0.0).map(|n| n as u64)
}

pub(crate) fn optional_cell_value(value: Option<&CellValue>) -> Option<u64> {
    match value {
        None | Some(CellValue::Null) => Some(0),
        _ => cell_f64(value).filter(|n| *n >= 0.0).map(|n| n as u64),
    }
}

pub(crate) fn scalar_json(value: &ScalarValue) -> serde_json::Value {
    match value {
        ScalarValue::String(value) => serde_json::Value::String(value.clone()),
        ScalarValue::Number(NumberValue::I64(value)) => serde_json::Value::from(*value),
        ScalarValue::Number(NumberValue::U64(value)) => serde_json::Value::from(*value),
        ScalarValue::Number(NumberValue::F64(value)) => serde_json::Value::from(*value),
        ScalarValue::Bool(value) => serde_json::Value::Bool(*value),
        ScalarValue::Other => serde_json::Value::Null,
    }
}

fn finite_integral_u64(value: f64) -> Option<u64> {
    (value.is_finite() && value >= 0.0 && value.fract() == 0.0).then_some(value as u64)
}

fn scalar_u64(value: &ScalarValue) -> Option<u64> {
    match value {
        ScalarValue::Number(NumberValue::U64(value)) => Some(*value),
        ScalarValue::Number(NumberValue::I64(value)) => finite_integral_u64(*value as f64),
        ScalarValue::Number(NumberValue::F64(value)) => finite_integral_u64(*value),
        _ => None,
    }
}

pub(crate) fn scalar_f64(value: &ScalarValue) -> Option<f64> {
    match value {
        ScalarValue::Number(NumberValue::U64(value)) => Some(*value as f64),
        ScalarValue::Number(NumberValue::I64(value)) => Some(*value as f64),
        ScalarValue::Number(NumberValue::F64(value)) => Some(*value),
        _ => None,
    }
}

fn scalar_bool(value: &ScalarValue) -> bool {
    matches!(value, ScalarValue::Bool(true))
}

pub(crate) fn scalar_string(value: &Option<ScalarValue>) -> Option<String> {
    match value {
        Some(ScalarValue::String(value)) => Some(value.clone()),
        _ => None,
    }
}

fn required_string<E: de::Error>(value: Option<ScalarValue>, field: &str) -> Result<String, E> {
    match value {
        Some(ScalarValue::String(value)) => Ok(value),
        _ => Err(E::custom(format!("event needs string \"{field}\""))),
    }
}

pub(crate) fn optional_string(value: Option<ScalarValue>) -> Option<String> {
    match value {
        Some(ScalarValue::String(value)) => Some(value),
        _ => None,
    }
}

/// Token counters for a single usage event. Mirrors `TokenCounts` in
/// src/types.ts. Counters are `u64` by contract (integers, never floats).
/// `cache_write1h` is absent when the source omits the split.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TokenCounts {
    #[serde(rename = "cacheRead")]
    pub cache_read: u64,
    #[serde(rename = "cacheWrite")]
    pub cache_write: u64,
    #[serde(rename = "cacheWrite1h", skip_serializing_if = "Option::is_none")]
    pub cache_write1h: Option<u64>,
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl<'de> Deserialize<'de> for TokenCounts {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(TokenCountsVisitor)
    }
}

struct TokenCountsVisitor;

impl<'de> Visitor<'de> for TokenCountsVisitor {
    type Value = TokenCounts;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a token counts object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        let mut out = TokenCounts::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "cacheRead" => {
                    out.cache_read = scalar_u64(&map.next_value::<ScalarValue>()?).unwrap_or(0);
                }
                "cacheWrite" => {
                    out.cache_write = scalar_u64(&map.next_value::<ScalarValue>()?).unwrap_or(0);
                }
                "cacheWrite1h" => {
                    out.cache_write1h = scalar_u64(&map.next_value::<ScalarValue>()?);
                }
                "input" => {
                    out.input = scalar_u64(&map.next_value::<ScalarValue>()?).unwrap_or(0);
                }
                "output" => {
                    out.output = scalar_u64(&map.next_value::<ScalarValue>()?).unwrap_or(0);
                }
                "reasoning" => {
                    out.reasoning = scalar_u64(&map.next_value::<ScalarValue>()?).unwrap_or(0);
                }
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        Ok(out)
    }
}

enum TokensValue {
    Object(TokenCounts),
    Other,
}

impl<'de> Deserialize<'de> for TokensValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(TokensVisitor)
    }
}

struct TokensVisitor;

impl<'de> Visitor<'de> for TokensVisitor {
    type Value = TokensValue;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("token counts")
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        TokenCounts::deserialize(de::value::MapAccessDeserializer::new(map))
            .map(TokensValue::Object)
    }

    crate::readers::shared::non_object_methods!(TokensValue::Other);
}

/// A single normalized usage event. Mirrors `UsageEvent` in src/types.ts,
/// with fields declared in wire key order so serialized output matches the
/// prior JSON-object representation.
///
/// Optional fields are OMITTED when `None` (never serialized as `null`) per
/// the gold-file contract. `cost_usd` is a pass-through `f64` (spike A: the
/// claude reader never re-serializes it).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls: Option<u64>,
    #[serde(rename = "costUsd", skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub harness: String,
    #[serde(rename = "messageId")]
    pub message_id: String,
    pub model: String,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub subagent: bool,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub tokens: TokenCounts,
    pub turn: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

impl<'de> Deserialize<'de> for UsageEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(UsageEventVisitor)
    }
}

struct UsageEventVisitor;

impl UsageEventVisitor {
    fn not_object<E: de::Error>() -> Result<UsageEvent, E> {
        Err(E::custom("each event must be an object"))
    }
}

impl<'de> Visitor<'de> for UsageEventVisitor {
    type Value = UsageEvent;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a usage event object")
    }

    fn visit_bool<E: de::Error>(self, _value: bool) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_i64<E: de::Error>(self, _value: i64) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_u64<E: de::Error>(self, _value: u64) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_f64<E: de::Error>(self, _value: f64) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_str<E: de::Error>(self, _value: &str) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_string<E: de::Error>(self, _value: String) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Self::not_object()
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: de::SeqAccess<'de>,
    {
        while seq.next_element::<ValidatedIgnoredAny>()?.is_some() {}
        Self::not_object()
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        let mut calls = None;
        let mut cost_usd = None;
        let mut harness = None;
        let mut message_id = None;
        let mut model = None;
        let mut session_id = None;
        let mut subagent = None;
        let mut timestamp = None;
        let mut title = None;
        let mut tokens = None;
        let mut turn = None;
        let mut workspace = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "calls" => calls = Some(map.next_value::<ScalarValue>()?),
                "costUsd" => cost_usd = Some(map.next_value::<ScalarValue>()?),
                "harness" => harness = Some(map.next_value::<ScalarValue>()?),
                "messageId" => message_id = Some(map.next_value::<ScalarValue>()?),
                "model" => model = Some(map.next_value::<ScalarValue>()?),
                "sessionId" => session_id = Some(map.next_value::<ScalarValue>()?),
                "subagent" => subagent = Some(map.next_value::<ScalarValue>()?),
                "timestamp" => timestamp = Some(map.next_value::<ScalarValue>()?),
                "title" => title = Some(map.next_value::<ScalarValue>()?),
                "tokens" => tokens = Some(map.next_value::<TokensValue>()?),
                "turn" => turn = Some(map.next_value::<ScalarValue>()?),
                "workspace" => workspace = Some(map.next_value::<ScalarValue>()?),
                _ => {
                    map.next_value::<ValidatedIgnoredAny>()?;
                }
            }
        }
        let tokens = match tokens {
            Some(TokensValue::Object(tokens)) => tokens,
            Some(TokensValue::Other) => return Err(de::Error::custom("tokens must be an object")),
            None => return Err(de::Error::custom("event needs \"tokens\"")),
        };
        Ok(UsageEvent {
            harness: required_string(harness, "harness")?,
            timestamp: required_string(timestamp, "timestamp")?,
            session_id: required_string(session_id, "sessionId")?,
            message_id: required_string(message_id, "messageId")?,
            turn: turn.as_ref().is_some_and(scalar_bool),
            subagent: subagent.as_ref().is_some_and(scalar_bool),
            model: required_string(model, "model")?,
            tokens,
            calls: calls.as_ref().and_then(scalar_u64),
            cost_usd: cost_usd.as_ref().and_then(scalar_f64),
            workspace: optional_string(workspace),
            title: optional_string(title),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validated_ignored_values_keep_value_parser_limits() {
        assert!(serde_json::from_str::<ValidatedIgnoredAny>("{\"x\":1e999}").is_err());
        assert!(serde_json::from_str::<ValidatedIgnoredAny>(r#"{"x":"\uD800"}"#).is_err());
        let mut deep = String::new();
        for _ in 0..200 {
            deep.push('[');
        }
        for _ in 0..200 {
            deep.push(']');
        }
        assert!(serde_json::from_str::<ValidatedIgnoredAny>(&deep).is_err());
        assert!(serde_json::from_str::<ValidatedIgnoredAny>(r#"{"x":"\uD800\uDC00"}"#).is_ok());
    }

    #[test]
    fn duplicate_event_and_token_keys_use_the_last_value() {
        let text = r#"{
            "harness":"claude",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "sessionId":"s",
            "messageId":"m",
            "model":"a",
            "model":"b",
            "tokens":{"input":1,"input":5,"output":2,"cacheRead":0,"cacheWrite":0,"reasoning":0}
        }"#;
        let event: UsageEvent = serde_json::from_str(text).unwrap();
        assert_eq!(event.model, "b");
        assert_eq!(event.tokens.input, 5);
    }

    #[test]
    fn duplicate_wrong_type_keys_can_be_shadowed_by_later_values() {
        let text = r#"{
            "harness":{},
            "harness":"claude",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "sessionId":"s",
            "messageId":"m",
            "model":"b",
            "tokens":null,
            "tokens":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"reasoning":0}
        }"#;
        let event: UsageEvent = serde_json::from_str(text).unwrap();
        assert_eq!(event.harness, "claude");
        assert_eq!(event.tokens.input, 1);
    }

    #[test]
    fn serialized_key_order_matches_the_json_object_representation() {
        let event = UsageEvent {
            calls: Some(1),
            cost_usd: Some(0.5),
            harness: "claude".to_owned(),
            message_id: "m".to_owned(),
            model: "model".to_owned(),
            session_id: "s".to_owned(),
            subagent: false,
            timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
            title: Some("title".to_owned()),
            tokens: TokenCounts {
                cache_read: 1,
                cache_write: 2,
                cache_write1h: Some(3),
                input: 4,
                output: 5,
                reasoning: 6,
            },
            turn: true,
            workspace: Some("workspace".to_owned()),
        };
        let text = serde_json::to_string(&event).unwrap();
        assert_eq!(
            text,
            r#"{"calls":1,"costUsd":0.5,"harness":"claude","messageId":"m","model":"model","sessionId":"s","subagent":false,"timestamp":"2026-01-01T00:00:00.000Z","title":"title","tokens":{"cacheRead":1,"cacheWrite":2,"cacheWrite1h":3,"input":4,"output":5,"reasoning":6},"turn":true,"workspace":"workspace"}"#
        );
    }
}
