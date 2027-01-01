//! Post-turn compaction. The complete journal is authoritative. Only a
//! separately keyed cursor and optional summary are replaced.
use crate::{
    assembly::{conversational, message},
    execution::Turn,
    *,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

pub(crate) const PREFIX: &str = "ag2-rs.compaction.";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionSummary {
    pub summary: String,
    pub event_count: usize,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

/// Each zero threshold is disabled. A trigger fires strictly above a threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactTrigger {
    pub max_events: usize,
    pub max_tokens: usize,
    pub chars_per_token: usize,
}
impl Default for CompactTrigger {
    fn default() -> Self {
        Self {
            max_events: 0,
            max_tokens: 0,
            chars_per_token: 4,
        }
    }
}
impl CompactTrigger {
    pub fn events(limit: usize) -> Self {
        Self {
            max_events: limit,
            ..Self::default()
        }
    }
    pub fn tokens(limit: usize) -> Self {
        Self {
            max_tokens: limit,
            ..Self::default()
        }
    }
    pub fn exceeded(&self, events: &[Event]) -> Result<bool, Error> {
        if self.max_events > 0
            && events.iter().filter(|e| conversational(e)).count() > self.max_events
        {
            return Ok(true);
        }
        if self.max_tokens > 0 {
            let policy =
                TokenBudgetPolicy::new(self.max_tokens).chars_per_token(self.chars_per_token)?;
            let mut used = 0usize;
            for e in events {
                used = used.saturating_add(policy.estimate(e)?);
                if used > self.max_tokens {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// A compaction target counts conversational records, excluding token charges.
#[derive(Clone)]
pub struct CompactStrategy {
    target: usize,
    summarizer: Option<DynProvider>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct CompactedContext {
    pub events: Vec<Event>,
    /// Number of source entries removed from the start of this view.
    pub cut: usize,
    pub usage: Option<UsageRecord>,
}
impl CompactStrategy {
    pub fn tail_window(target: usize) -> Self {
        Self {
            target,
            summarizer: None,
        }
    }
    pub fn summarize(target: usize, model: impl Provider) -> Self {
        Self {
            target,
            summarizer: Some(DynProvider::new(model)),
        }
    }
    fn name(&self) -> &'static str {
        if self.summarizer.is_some() {
            "SummarizeCompact"
        } else {
            "TailWindowCompact"
        }
    }
    /// Make a detached view. No tools, journal writes or notifications.
    /// The summary strategy calls its configured model and reports the charge.
    pub async fn compact(&self, events: &[Event]) -> Result<CompactedContext, Error> {
        self.reduce(events, None).await
    }
    async fn reduce(
        &self,
        events: &[Event],
        budget: Option<&Budget>,
    ) -> Result<CompactedContext, Error> {
        let cut = safe_cut(events, self.target)?;
        let mut view = Vec::new();
        let mut usage = None;
        if cut > 0
            && let Some(provider) = &self.summarizer
        {
            let prompt = format!(
                "Summarize the earlier conversation. Preserve decisions, findings and outstanding work.\n{}",
                render_transcript(&events[..cut])?
            );
            let (summary, charge) = auxiliary_model(provider, prompt, "compaction", budget).await?;
            usage = charge;
            let mut fields = Map::new();
            fields.insert("created_at".into(), json!(crate::event::now()));
            view.push(Event::CompactionSummary(Box::new(CompactionSummary {
                summary,
                event_count: cut,
                fields,
            })));
        }
        view.extend_from_slice(&events[cut..]);
        Ok(CompactedContext {
            events: view,
            cut,
            usage,
        })
    }
}

// Advance a split cut past the entire tool round. Incomplete handoffs remain
// untouched, including the individual results that make recovery idempotent.
fn safe_cut(events: &[Event], target: usize) -> Result<usize, Error> {
    if target == 0 || !events.iter().any(message) {
        return Ok(0);
    }
    let Some((cut, _)) = events
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, e)| conversational(e))
        .nth(target - 1)
    else {
        return Ok(0);
    };
    if cut == 0 {
        return Ok(0);
    }
    let replay = Replay::inspect(events)?;
    if matches!(
        replay.point(),
        ReplayPoint::PendingApproval { .. } | ReplayPoint::Tools { .. }
    ) {
        return Ok(0);
    }
    // Never cut between the model response and its completed results.
    let mut start = cut;
    while start < events.len() && !message(&events[start]) {
        start += 1;
    }
    if start == events.len() {
        return Ok(0);
    }
    Ok(start)
}

pub(crate) fn render_transcript(events: &[Event]) -> Result<String, Error> {
    // Render message content once, without the duplicated dispatch
    // notifications, telemetry, raw media, URLs or private tool diagnostics.
    let mut lines = Vec::new();
    for msg in Event::messages(events)? {
        let role = match msg.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool",
            Role::System => "System",
        };
        let mut text = if msg.parts.is_empty() {
            msg.content
        } else {
            msg.parts
                .iter()
                .map(|p| match &p.part {
                    Part::Text { content } => content.clone(),
                    Part::Data { data } => crate::sizing::data_text(data),
                    Part::Binary(b) => format!("[{:?}]", b.kind).to_lowercase(),
                    Part::Url { kind, .. } => format!("[{kind:?}]").to_lowercase(),
                    Part::FileId { .. } => "[binary]".into(),
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        for call in msg.tool_calls {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&format!("{}({})", call.name, call.arguments));
        }
        lines.push(format!("{role}: {text}"));
    }
    Ok(lines.join("\n"))
}

/// Maintenance calls have no tools and do not stream into the user reply.
pub(crate) async fn auxiliary_model(
    model: &DynProvider,
    prompt: String,
    kind: &str,
    budget: Option<&Budget>,
) -> Result<(String, Option<UsageRecord>), Error> {
    let request = ModelRequest {
        messages: vec![Message::new(Role::User, prompt)],
        ..Default::default()
    };
    let reservation = budget
        .map(|b| b.reserve(model.token_bound(&request)))
        .transpose()?;
    let response = model.complete(request, DeltaSink::default()).await?;
    let charged = reservation
        .map(|r| r.finish(response.counters().basic()))
        .transpose();
    let mut usage = UsageRecord::for_model(&response);
    if let Some(record) = &mut usage {
        record.kind = kind.into();
        if let Some(b) = budget {
            b.record(record.clone()).await?;
        }
    }
    charged?;
    if !response.tool_calls.is_empty() || response.content.trim().is_empty() {
        return Err(Error::Provider(
            "maintenance requires a text response".into(),
        ));
    }
    Ok((response.content, usage))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionBoundary {
    /// Number of original conversational entries covered by this checkpoint.
    pub through: usize,
    /// Number of original conversational entries replaced in the model view.
    pub dropped: usize,
    pub summary: Option<CompactionSummary>,
    digest: String,
}
#[derive(Clone, Debug, PartialEq)]
pub enum CompactionOutcome {
    Completed(CompactionBoundary),
    Failed,
}

// An imported trajectory may reuse the same conversation ID. Check that the
// checkpoint still refers to this transcript before attaching a summary.
fn digest(events: &[Event], through: usize) -> Result<Option<String>, Error> {
    let mut writer = Sha256::new();
    let mut iter = events.iter().filter(|e| conversational(e));
    for _ in 0..through {
        let Some(event) = iter.next() else {
            return Ok(None);
        };
        serde_json::to_writer(&mut writer, event)?;
    }
    Ok(Some(format!("{:x}", writer.finalize())))
}

pub(crate) fn project<'a>(
    events: &'a [Event],
    boundary: Option<&CompactionBoundary>,
) -> Cow<'a, [Event]> {
    let Some(cursor) = boundary else {
        return Cow::Borrowed(events);
    };
    let mut active = Vec::new();
    if let Some(summary) = &cursor.summary {
        active.push(Event::CompactionSummary(Box::new(summary.clone())));
    }
    let mut skip = cursor.dropped;
    for event in events {
        if skip > 0 && conversational(event) {
            skip -= 1;
        } else {
            active.push(event.clone());
        }
    }
    Cow::Owned(active)
}

impl<D: Send + 'static> Conversation<D> {
    pub(crate) async fn boundary_for(
        &self,
        events: &[Event],
    ) -> Result<Option<CompactionBoundary>, Error> {
        if events.is_empty() {
            return Ok(None);
        }
        let records = self
            .config
            .history
            .load(&format!("{PREFIX}{}", self.id()))
            .await?;
        if records.is_empty() {
            return Ok(None);
        }
        let invalid = || Error::Storage("invalid compaction checkpoint".into());
        let [Event::Observation(record)] = records.as_slice() else {
            return Err(invalid());
        };
        let Observation::CompactionCompleted(info) = record.as_ref() else {
            return Err(invalid());
        };
        let raw = info.fields.get("ag2_rs_boundary").ok_or_else(invalid)?;
        let cursor = CompactionBoundary::deserialize(raw).map_err(|_| invalid())?;
        if cursor.dropped == 0 || cursor.dropped >= cursor.through {
            return Err(invalid());
        }
        if digest(events, cursor.through)?.as_ref() != Some(&cursor.digest) {
            return Ok(None);
        }
        Ok(Some(cursor))
    }
    pub async fn compaction_boundary(&self) -> Result<Option<CompactionBoundary>, Error> {
        self.boundary_for(&self.history().await?).await
    }
    /// Replayable context including all charges. Use history for the full journal.
    pub async fn compacted_history(&self) -> Result<Vec<Event>, Error> {
        let events = self.history().await?;
        let cursor = self.boundary_for(&events).await?;
        Ok(project(&events, cursor.as_ref()).into_owned())
    }
}

impl<D: Send + 'static> Turn<'_, D> {
    fn compact_info(&self, strategy: &CompactStrategy, fields: Value) -> MaintenanceInfo {
        let mut fields = fields.as_object().cloned().unwrap_or_default();
        fields.insert("created_at".into(), json!(crate::event::now()));
        fields.insert("strategy".into(), json!(strategy.name()));
        MaintenanceInfo {
            agent: self.config.name.clone(),
            fields,
        }
    }
    pub(crate) async fn maintain(
        &self,
        trigger: CompactTrigger,
        strategy: &CompactStrategy,
        budget: &Budget,
    ) -> Option<CompactionOutcome> {
        if trigger.max_events == 0 && trigger.max_tokens == 0 {
            return None;
        }
        match self.try_compact(trigger, strategy, budget).await {
            Ok(outcome) => outcome,
            Err(error) => {
                let reason = match error {
                    Error::Storage(_) => "storage",
                    Error::Provider(_) => "provider",
                    Error::Limit(_) => "limit",
                    _ => "compaction",
                };
                let failed = self.compact_info(
                    strategy,
                    json!({"error_type":reason,"error":"Compaction failed"}),
                );
                let _ = self
                    .bus
                    .publish(self.id(), Observation::CompactionFailed(failed).into())
                    .await;
                Some(CompactionOutcome::Failed)
            }
        }
    }

    async fn try_compact(
        &self,
        trigger: CompactTrigger,
        strategy: &CompactStrategy,
        budget: &Budget,
    ) -> Result<Option<CompactionOutcome>, Error> {
        let original = self.history().await?;
        let previous = self.boundary_for(&original).await?;
        let active = project(&original, previous.as_ref());
        if !trigger.exceeded(&active)? {
            return Ok(None);
        }
        let started = self.compact_info(strategy, json!({"event_count":active.len()}));
        self.bus
            .publish(self.id(), Observation::CompactionStarted(started).into())
            .await?;
        let reduced = strategy.reduce(&active, Some(budget)).await?;
        let usage = reduced
            .usage
            .as_ref()
            .map(|r| json!(r.usage))
            .unwrap_or_else(|| json!({}));
        let completed = self.compact_info(
            strategy,
            json!({
                "events_before":active.len(),
                "events_after":reduced.events.len(),
                "llm_calls":usize::from(reduced.cut>0 && strategy.summarizer.is_some()),
                "usage":usage,
            }),
        );
        let mut outcome = None;
        if reduced.cut > 0 {
            let through = original.iter().filter(|e| conversational(e)).count();
            let retained = active[reduced.cut..]
                .iter()
                .filter(|e| conversational(e))
                .count();
            let boundary = CompactionBoundary {
                through,
                dropped: through - retained,
                summary: match reduced.events.first() {
                    Some(Event::CompactionSummary(s)) if strategy.summarizer.is_some() => {
                        Some(s.as_ref().clone())
                    }
                    _ => None,
                },
                digest: digest(&original, through)?
                    .ok_or_else(|| Error::Storage("missing compaction source".into()))?,
            };
            // A public lifecycle event imported with a transcript cannot
            // activate a checkpoint in this separate namespace.
            let mut private = completed.clone();
            private
                .fields
                .insert("ag2_rs_boundary".into(), json!(boundary));
            self.config
                .history
                .replace(
                    &format!("{PREFIX}{}", self.id()),
                    &[Observation::CompactionCompleted(private).into()],
                )
                .await?;
            outcome = Some(CompactionOutcome::Completed(boundary));
        }
        let _ = self
            .bus
            .publish(
                self.id(),
                Observation::CompactionCompleted(completed).into(),
            )
            .await;
        Ok(outcome)
    }
}
