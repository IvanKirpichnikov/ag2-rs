//! Source-level token accounting. Only an AG2 UsageEvent spends tokens.
//! A ModelResponse, a partial stream update and a task summary never add spend.
use crate::{Error, Event, ModelResponse, Observation, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

// AG2's Python adapters often serialize integral token counts as 12.0.
fn count<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let value = Value::deserialize(d)?;
    if value.is_null() {
        return Ok(None);
    }
    if let Some(n) = value.as_u64() {
        return Ok(Some(n));
    }
    if value.is_f64()
        && let Some(n) = value.as_f64()
        && (0.0..=9_007_199_254_740_991.0).contains(&n)
        && n.fract() == 0.0
    {
        return Ok(Some(n as u64));
    }
    Err(serde::de::Error::custom(
        "expected a nonnegative whole token count",
    ))
}

/// AG2's normalized counters. None means unreported, Some(0) is a measured zero.
/// Cache tokens are a subset of the input and thinking is a subset of the output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageDetails {
    #[serde(deserialize_with = "count")]
    pub prompt_tokens: Option<u64>,
    #[serde(deserialize_with = "count")]
    pub completion_tokens: Option<u64>,
    #[serde(deserialize_with = "count")]
    pub total_tokens: Option<u64>,
    #[serde(deserialize_with = "count")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(deserialize_with = "count")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(deserialize_with = "count")]
    pub cache_creation_extended_input_tokens: Option<u64>,
    #[serde(deserialize_with = "count")]
    pub thinking_tokens: Option<u64>,
}

impl UsageDetails {
    pub fn basic(self) -> Usage {
        Usage {
            input_tokens: self.prompt_tokens.unwrap_or_default(),
            output_tokens: self.completion_tokens.unwrap_or_default(),
        }
    }
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
    pub fn sum(counts: impl IntoIterator<Item = Option<u64>>) -> Option<u64> {
        counts.into_iter().flatten().reduce(u64::saturating_add)
    }
    pub(crate) fn wire(self) -> Value {
        json!({"__dataclass__":"ag2.events.types.Usage","data":self})
    }
    fn from_wire(value: &Value) -> Result<Self, Error> {
        if value["__dataclass__"] != "ag2.events.types.Usage" || !value["data"].is_object() {
            return Err(Error::Config("invalid usage record".into()));
        }
        Ok(Self::deserialize(&value["data"])?)
    }
}
impl From<Usage> for UsageDetails {
    fn from(value: Usage) -> Self {
        Self {
            prompt_tokens: Some(value.input_tokens),
            completion_tokens: Some(value.output_tokens),
            total_tokens: Some(value.total()),
            ..Self::default()
        }
    }
}
impl std::ops::AddAssign for UsageDetails {
    fn add_assign(&mut self, other: Self) {
        let sum = |a, b| Self::sum([a, b]);
        self.prompt_tokens = sum(self.prompt_tokens, other.prompt_tokens);
        self.completion_tokens = sum(self.completion_tokens, other.completion_tokens);
        self.total_tokens = sum(self.total_tokens, other.total_tokens);
        self.cache_read_input_tokens =
            sum(self.cache_read_input_tokens, other.cache_read_input_tokens);
        self.cache_creation_input_tokens = sum(
            self.cache_creation_input_tokens,
            other.cache_creation_input_tokens,
        );
        self.cache_creation_extended_input_tokens = sum(
            self.cache_creation_extended_input_tokens,
            other.cache_creation_extended_input_tokens,
        );
        self.thinking_tokens = sum(self.thinking_tokens, other.thinking_tokens);
    }
}

impl ModelResponse {
    /// Set both the admission counters and the optional fields recorded in history.
    pub fn set_usage(&mut self, details: UsageDetails) {
        self.usage = details.basic();
        self.usage_details = Some(Box::new(details));
    }
    pub fn with_usage(mut self, details: UsageDetails) -> Self {
        self.set_usage(details);
        self
    }
    pub fn counters(&self) -> UsageDetails {
        self.usage_details.as_deref().copied().unwrap_or_else(|| {
            if self.usage.total() == 0 {
                UsageDetails::default()
            } else {
                self.usage.into()
            }
        })
    }
}

/// One original provider charge, with the same event ID at each forwarding hop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub event_id: String,
    pub usage: UsageDetails,
    pub kind: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub finish_reason: Option<String>,
    pub label: Option<String>,
    pub task_id: Option<String>,
    pub agent_name: Option<String>,
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub path: Vec<String>,
}
impl UsageRecord {
    pub fn new(kind: impl Into<String>, usage: UsageDetails) -> Self {
        Self {
            event_id: crate::agent::new_id(),
            usage,
            kind: kind.into(),
            model: None,
            provider: None,
            finish_reason: None,
            label: None,
            task_id: None,
            agent_name: None,
            conversation_id: None,
            path: vec![],
        }
    }
    pub(crate) fn for_model(response: &ModelResponse, kind: &str) -> Option<Self> {
        let usage = response.counters();
        if usage.is_empty() {
            return None;
        }
        let get = |key: &str| response.metadata[key].as_str().map(String::from);
        Some(Self {
            model: get("model"),
            provider: get("provider"),
            finish_reason: get("finish_reason"),
            ..Self::new(kind, usage)
        })
    }
    fn decode(value: &Value) -> Result<Self, Error> {
        let usage = UsageDetails::from_wire(&value["usage"])?;
        let mut data = value.clone();
        data["usage"] = json!(usage);
        data["conversation_id"] = value["ag2_rs_conversation_id"].clone();
        if data["agent_name"].is_null() {
            data["agent_name"] = value["ag2_rs_source_agent"].clone();
        }
        let record = Self::deserialize(data)?;
        if record.event_id.is_empty() || record.kind.is_empty() {
            return Err(Error::Config(
                "usage record without an identity or kind".into(),
            ));
        }
        Ok(record)
    }

    pub fn event(&self) -> Event {
        let forwarded = self.task_id.is_some();
        let mut raw = json!({"__event__":"ag2.events.types.UsageEvent","created_at":crate::event::now(),
            "event_id":self.event_id,"usage":self.usage.wire(),"kind":self.kind,"model":self.model,
            "provider":self.provider,"finish_reason":self.finish_reason,"label":self.label,"task_id":self.task_id,
            "agent_name":if forwarded {self.agent_name.as_ref()}else{None},"path":self.path,"parts":[]});
        if let Some(id) = &self.conversation_id {
            raw["ag2_rs_conversation_id"] = json!(id);
        }
        if !forwarded && let Some(name) = &self.agent_name {
            raw["ag2_rs_source_agent"] = json!(name);
        }
        Event::Usage(raw)
    }
}

impl Event {
    /// Extract only the accounting source, including legacy delegation envelopes.
    /// Embedded details of archived subtask rollups are deliberately not traversed.
    pub fn usage_record(&self) -> Result<Option<UsageRecord>, Error> {
        let mut raw = match self {
            Event::Usage(v) => v,
            Event::Observation(o) => match o.as_ref() {
                Observation::Child(d)
                | Observation::TransientChild(d)
                | Observation::Down(d)
                | Observation::TransientDown(d) => &d.inner,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        loop {
            match raw["__event__"].as_str() {
                Some(
                    "ag2.events.delegation.ChildEvent"
                    | "ag2.events.delegation.TransientChildEvent"
                    | "ag2.events.delegation.DownEvent"
                    | "ag2.events.delegation.TransientDownEvent",
                ) => raw = &raw["inner"],
                Some("ag2.events.types.UsageEvent") => return UsageRecord::decode(raw).map(Some),
                _ => return Ok(None),
            }
        }
    }
    /// The local measurement on a response or usage event, without aggregation.
    pub fn usage_details(&self) -> Result<Option<UsageDetails>, Error> {
        match self {
            Self::ModelResponse(raw) if !raw["usage"].is_null() => {
                UsageDetails::from_wire(&raw["usage"]).map(Some)
            }
            _ => Ok(self.usage_record()?.map(|record| record.usage)),
        }
    }
}

type Groups = BTreeMap<String, UsageDetails>;

/// Aggregate each distinct source once. Keys without a reported value are omitted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub total: UsageDetails,
    pub records: Vec<UsageRecord>,
    pub by_model: Groups,
    pub by_provider: Groups,
    pub by_kind: Groups,
    pub by_agent: Groups,
    pub by_conversation: Groups,
}
impl UsageReport {
    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a Event>) -> Result<Self, Error> {
        let mut report = Self::default();
        let mut seen = HashSet::new();
        for event in events {
            if let Some(record) = event.usage_record()?
                && seen.insert(record.event_id.clone())
                && !record.usage.is_empty()
            {
                report.push(record);
            }
        }
        Ok(report)
    }
    pub(crate) fn push(&mut self, record: UsageRecord) {
        self.total += record.usage;
        let add = |map: &mut Groups, key: &Option<String>| {
            if let Some(key) = key {
                *map.entry(key.clone()).or_default() += record.usage;
            }
        };
        add(&mut self.by_model, &record.model);
        add(&mut self.by_provider, &record.provider);
        add(&mut self.by_agent, &record.agent_name);
        add(&mut self.by_conversation, &record.conversation_id);
        *self.by_kind.entry(record.kind.clone()).or_default() += record.usage;
        self.records.push(record);
    }
}
