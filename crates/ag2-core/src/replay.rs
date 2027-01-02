//! Validate an archived conversation before replacing history or invoking tools.
use crate::{Error, Event, ToolCall, ToolResult};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Next action at the last verified boundary of a transcript.
#[derive(Clone, Debug, PartialEq)]
pub enum ReplayPoint {
    /// A model request or a complete result batch can be delivered.
    Model,
    /// The batch contains a final answer. No model call is needed.
    FinalTool,
    /// Only calls without recorded outcomes need a decision.
    Tools {
        completed: Vec<String>,
        pending: Vec<ToolCall>,
    },
    /// A Rust approval is bound to the conversation that recorded it.
    PendingApproval { id: String, calls: Vec<ToolCall> },
    /// The turn already has an assistant reply.
    Finished,
}

/// A completed action in issue order, with the recorded public output.
/// Reading it never resolves or invokes a tool.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedAction {
    pub call: ToolCall,
    pub output: ToolResult,
    pub failure: Option<crate::ToolFailureKind>,
}
impl RecordedAction {
    pub fn signature(&self) -> String {
        let mut args = self.call.arguments.clone();
        args.sort_all_objects();
        format!("{}({args})", self.call.name)
    }
}

/// A validated copy, independent of the source store. Inspecting never
/// dispatches a tool, calls a model or consumes a pending approval.
#[derive(Clone, Debug)]
pub struct Replay {
    events: Vec<Event>,
    point: ReplayPoint,
    // Preserve the verified unfinished round for the executor. Never infer
    // pending calls a second time from the untrusted tail of the transcript.
    batch: Option<ToolBatch>,
}

impl Replay {
    pub fn inspect(source: &[Event]) -> Result<Self, Error> {
        Self::try_from(source.to_vec())
    }
    pub fn point(&self) -> &ReplayPoint {
        &self.point
    }
    pub fn events(&self) -> &[Event] {
        &self.events
    }
    /// Exclusive offsets immediately after each complete result batch in
    /// this validated view. A split handoff has a single resumable boundary.
    pub fn resumable_cuts(&self) -> impl Iterator<Item = usize> + '_ {
        self.events
            .iter()
            .enumerate()
            .filter_map(|(i, e)| matches!(e, Event::ToolResults(_)).then_some(i + 1))
    }

    /// Reconstruct outcomes in model call order. IDs may repeat in later
    /// rounds, and the same result can occur singly and in its batch wrapper.
    pub fn actions(&self) -> Result<Vec<RecordedAction>, Error> {
        let mut indexes = HashMap::new();
        let mut calls = Vec::new();
        let mut outputs = HashMap::new();
        for event in &self.events {
            if let Event::ModelResponse(_) = event {
                indexes.clear();
                for call in event.calls()? {
                    indexes.insert(call.id.clone(), calls.len());
                    calls.push(call);
                }
            }
            let results = match event {
                Event::ToolResults(v) => v["results"]
                    .as_array()
                    .ok_or_else(|| invalid("missing result batch"))?
                    .as_slice(),
                Event::ToolResult(v) => std::slice::from_ref(v),
                _ => continue,
            };
            for raw in results {
                let id = object_id(raw, "parent_id")?;
                if let Some(position) = indexes.remove(id) {
                    outputs.insert(position, Event::ToolResult(raw.clone()));
                }
            }
        }
        calls
            .into_iter()
            .enumerate()
            .filter_map(|(i, call)| outputs.remove(&i).map(|event| (call, event)))
            .map(|(call, event)| {
                Ok(RecordedAction {
                    call,
                    output: event.tool_output()?,
                    failure: event.tool_failure(),
                })
            })
            .collect()
    }
    pub(crate) fn into_batch(self) -> Result<(Vec<Event>, ToolBatch), Error> {
        Ok((
            self.events,
            self.batch.ok_or_else(|| invalid("no active tool batch"))?,
        ))
    }
    pub fn into_events(self) -> Vec<Event> {
        self.events
    }
    /// Reconcile external effects after checking their outcomes at the source.
    /// No recorded result can be replaced. Supply a subset to leave the rest pending.
    pub fn resolve(
        &self,
        outcomes: impl IntoIterator<Item = (String, ToolResult)>,
    ) -> Result<Self, Error> {
        let ReplayPoint::Tools { pending, .. } = &self.point else {
            return Err(invalid("no unresolved tools"));
        };
        let mut events = self.events.clone();
        let mut remaining: HashMap<_, _> = pending.iter().map(|c| (c.id.as_str(), c)).collect();
        for (id, result) in outcomes {
            let call = remaining
                .remove(id.as_str())
                .ok_or_else(|| invalid("unexpected or repeated result"))?;
            events.push(Event::result(call, result));
        }
        Self::try_from(events)
    }
}

fn invalid(reason: &str) -> Error {
    Error::Config(format!("invalid history: {reason}"))
}

fn object_id<'a>(item: &'a Value, key: &str) -> Result<&'a str, Error> {
    item[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("missing call identifier"))
}

fn ensure_top_level(item: &Value) -> Result<(), Error> {
    if !item["outer_call_id"].is_null() {
        return Err(invalid("nested tool event outside its owner"));
    }
    Ok(())
}

/// One round of tool calls, indexed in model order. Both live and restored
/// calls must satisfy these invariants before any handler can run.
#[derive(Clone, Debug, Default)]
pub(crate) struct ToolBatch {
    calls: Vec<ToolCall>,
    positions: HashMap<String, usize>,
    announced: HashSet<String>,
    grouped: HashSet<String>,
    results: HashMap<String, Value>,
    listed: bool,
}

impl ToolBatch {
    fn new(calls: Vec<ToolCall>) -> Result<Self, Error> {
        let mut positions = HashMap::new();
        for (i, c) in calls.iter().enumerate() {
            if c.id.trim().is_empty()
                || c.name.trim().is_empty()
                || !c.arguments.is_object()
                || positions.insert(c.id.clone(), i).is_some()
            {
                return Err(invalid("duplicate or malformed tool call"));
            }
        }
        Ok(Self {
            calls,
            positions,
            ..Self::default()
        })
    }
    pub(crate) fn from_provider(calls: Vec<ToolCall>) -> Result<Self, Error> {
        Self::new(calls).map_err(|_| Error::Provider("duplicate or malformed tool call".into()))
    }
    pub(crate) fn pending(&self) -> impl Iterator<Item = &ToolCall> {
        self.calls
            .iter()
            .filter(|c| !self.results.contains_key(&c.id))
    }
    pub(crate) fn into_ordered(self) -> (Vec<ToolCall>, Vec<Option<Event>>) {
        let mut completed = self.results;
        let slots = self
            .calls
            .iter()
            .map(|c| completed.remove(&c.id).map(Event::ToolResult))
            .collect();
        (self.calls, slots)
    }

    fn call(&self, id: &str) -> Result<&ToolCall, Error> {
        let index = self
            .positions
            .get(id)
            .ok_or_else(|| invalid("unmatched tool event"))?;
        Ok(&self.calls[*index])
    }
    fn announce(&mut self, data: &Value) -> Result<(), Error> {
        let id = object_id(data, "id")?;
        if self.call(id)? != &crate::event::parse_call(data)?
            || !self.announced.insert(id.to_owned())
        {
            return Err(invalid("changed or repeated tool announcement"));
        }
        Ok(())
    }
    /// A grouped result can repeat the corresponding journal entry once.
    fn remember(&mut self, data: Value, grouped: bool) -> Result<bool, Error> {
        ensure_top_level(&data)?;
        let id = object_id(&data, "parent_id")?.to_owned();
        let call = self.call(&id)?;
        if !data["name"].is_null() && data["name"] != call.name {
            return Err(invalid("result names a different tool"));
        }
        if data["result"]["__dataclass__"] != "ag2.events.tool_events.ToolResult"
            || !data["result"]["data"]["parts"].is_array()
            || data["result"]["data"]
                .get("final")
                .is_some_and(|v| !v.is_boolean())
        {
            return Err(invalid("malformed tool result"));
        }
        crate::event::tool_result(&data)?;
        if grouped && !self.grouped.insert(id.clone()) {
            return Err(invalid("repeated result in tool batch"));
        }
        if let Some(recorded) = self.results.get(&id) {
            if !grouped || recorded != &data {
                return Err(invalid("conflicting or repeated tool result"));
            }
            return Ok(false);
        }
        self.results.insert(id, data);
        Ok(true)
    }
    fn complete(&self) -> bool {
        self.results.len() == self.calls.len()
    }
    fn ordered(&self) -> Vec<Value> {
        self.calls
            .iter()
            .filter_map(|c| self.results.get(&c.id).cloned())
            .collect()
    }
    fn point(&self) -> ReplayPoint {
        let (completed, pending): (Vec<_>, Vec<_>) = self
            .calls
            .iter()
            .partition(|c| self.results.contains_key(&c.id));
        ReplayPoint::Tools {
            completed: completed
                .into_iter()
                .map(|c: &ToolCall| c.id.clone())
                .collect(),
            pending: pending.into_iter().cloned().collect(),
        }
    }
}

pub(crate) fn trigger(events: &[Event]) -> Option<&Event> {
    events.iter().rev().find(|e| {
        !matches!(
            e,
            Event::Usage(_)
                | Event::Observation(_)
                | Event::TextDelta(_)
                | Event::TextChunk(_)
                | Event::PartDelta(_)
        )
    })
}

impl TryFrom<Vec<Event>> for Replay {
    type Error = Error;
    fn try_from(source: Vec<Event>) -> Result<Self, Error> {
        let mut events = Vec::with_capacity(source.len());
        let mut batch = ToolBatch::default();
        let mut approval = None;
        for event in source {
            if approval.is_some() {
                return Err(invalid("events after a pending approval"));
            }
            match &event {
                Event::ModelRequest(_) | Event::ModelResponse(_) | Event::CompactionSummary(_)
                    if !batch.calls.is_empty() =>
                {
                    return Err(invalid("incomplete tool call sequence"));
                }
                Event::ModelRequest(_) if event.inputs()?.is_empty() => {
                    return Err(invalid("empty model request"));
                }
                Event::ModelResponse(_) => {
                    // Event::messages validates text, files and interleaving below.
                    batch = ToolBatch::new(event.calls()?)?;
                }
                Event::ToolCalls(_) => {
                    if batch.listed || batch.calls.is_empty() || event.calls()? != batch.calls {
                        return Err(invalid("tool batch differs from model response"));
                    }
                    batch.listed = true;
                }
                Event::ToolCall(data) => batch.announce(data)?,
                Event::ToolResult(data) => {
                    batch.remember(data.clone(), false)?;
                }
                Event::ToolResults(data) => {
                    let items = data["results"]
                        .as_array()
                        .filter(|a| !a.is_empty())
                        .ok_or_else(|| invalid("empty result batch"))?;
                    let split = !batch.grouped.is_empty();
                    let mut new = Vec::new();
                    for entry in items {
                        if batch.remember(entry.clone(), true)? {
                            new.push(Event::ToolResult(entry.clone()));
                        }
                    }
                    if batch.complete() {
                        // Python may store server and client results in distinct
                        // batches. Present a single batch in model call order.
                        let mut record = data.clone();
                        record["results"] = Value::Array(batch.ordered());
                        // A sliding window must still protect the original split
                        // round when service input follows its merged results.
                        if split {
                            record["ag2_rs_split"] = Value::Bool(true);
                        }
                        events.push(Event::ToolResults(record));
                        batch = ToolBatch::default();
                    } else {
                        // Retain every completed action while its siblings await
                        // results. Do not treat a partial wrapper as a trigger.
                        events.extend(new);
                    }
                    continue;
                }
                Event::PendingApproval { id, calls } => {
                    if id.is_empty()
                        || calls.is_empty()
                        || *calls != batch.calls
                        || batch.complete()
                    {
                        return Err(invalid("approval does not match outstanding calls"));
                    }
                    approval = Some(ReplayPoint::PendingApproval {
                        id: id.clone(),
                        calls: calls.clone(),
                    });
                }
                Event::Usage(_) => {
                    event.usage_record()?;
                }
                Event::Unknown(v) => {
                    return Err(Error::UnsupportedEvent(v["__event__"].to_string()));
                }
                _ => {}
            }
            events.push(event);
        }
        // A crash can happen after the last per-call append but before
        // ToolResultsEvent is committed. Only the envelope needs rebuilding.
        if !batch.calls.is_empty() && batch.complete() {
            let ordered: Vec<_> = batch.ordered().into_iter().map(Event::ToolResult).collect();
            events.push(Event::results(&ordered));
            batch = ToolBatch::default();
        }
        Event::messages(&events)?;
        let point = if let Some(point) = approval {
            point
        } else if !batch.calls.is_empty() {
            batch.point()
        } else {
            match trigger(&events) {
                Some(Event::ModelRequest(_)) => ReplayPoint::Model,
                Some(event @ Event::ToolResults(_)) => {
                    if event.final_reply()?.is_some() {
                        ReplayPoint::FinalTool
                    } else {
                        ReplayPoint::Model
                    }
                }
                Some(Event::ModelResponse(_)) => ReplayPoint::Finished,
                _ => return Err(invalid("no replayable event")),
            }
        };
        let batch = (!batch.calls.is_empty()).then_some(batch);
        Ok(Self {
            events,
            point,
            batch,
        })
    }
}
