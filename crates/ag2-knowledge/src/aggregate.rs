use crate::{KnowledgeStore, check_id, memory::read_text};
use ag2_core::{CompletedTurn, DynProvider, Error, Event, Observation, Provider, UsageRecord};
use serde_json::json;
use time::OffsetDateTime;

pub const WORKING_MEMORY_PATH: &str = "/memory/working.md";
pub const CONVERSATIONS_PREFIX: &str = "/memory/conversations/";

/// OR-combined thresholds. Zero disables a counter. A suspended logical turn
/// is considered only when the agent has accepted a final reply.
#[derive(Clone, Copy, Debug, Default)]
pub struct AggregateTrigger {
    pub every_n_turns: usize,
    pub every_n_events: usize,
    pub on_end: bool,
}
impl AggregateTrigger {
    pub fn on_end() -> Self {
        Self {
            on_end: true,
            ..Self::default()
        }
    }
    pub fn due(&self, events: &[Event]) -> bool {
        let (mut turns, mut baseline, mut count) = (0, 0, 0);
        for event in events {
            if let Event::ModelRequest(v) = event
                && v["starts_turn"].as_bool().unwrap_or(true)
                && v["__event__"] != "ag2.events.input_events.DrainedModelRequest"
            {
                turns += 1;
                baseline = count;
            }
            if matches!(
                event,
                Event::ModelRequest(_)
                    | Event::ModelResponse(_)
                    | Event::ToolCalls(_)
                    | Event::ToolResults(_)
            ) {
                count += 1;
            }
        }
        turns > 0
            && (self.on_end
                || self.every_n_turns > 0 && turns % self.every_n_turns == 0
                || self.every_n_events > 0
                    && count / self.every_n_events > baseline / self.every_n_events)
    }
}

#[derive(Clone, Copy)]
enum Target {
    Working,
    Conversation,
}

/// One tool-free model request per activation. The new value is checked
/// before replacing a stored entry.
#[derive(Clone)]
pub struct AggregateStrategy {
    target: Target,
    model: DynProvider,
    template: String,
}
impl AggregateStrategy {
    pub fn working_memory(model: impl Provider) -> Self {
        Self {
            target: Target::Working,
            model: DynProvider::new(model),
            template: concat!(
                "Update the agent's working memory. Preserve important existing context, ",
                "remove outdated information and keep it concise and actionable.\n\n",
                "## Current Working Memory\n{existing}\n\n## New Conversation\n{events}"
            )
            .into(),
        }
    }
    pub fn conversation_summary(model: impl Provider) -> Self {
        Self {
            target: Target::Conversation,
            model: DynProvider::new(model),
            template: concat!(
                "Summarize this conversation, including decisions, findings, ",
                "outcomes and unfinished work.\n\n{events}"
            )
            .into(),
        }
    }
    /// Replace the prompt. Placeholders are evaluated once, only in the template.
    pub fn prompt(mut self, template: impl Into<String>) -> Self {
        self.template = template.into();
        self
    }
    fn name(&self) -> &'static str {
        match self.target {
            Target::Working => "WorkingMemoryAggregate",
            Target::Conversation => "ConversationSummaryAggregate",
        }
    }

    async fn update(
        &self,
        turn: &CompletedTurn<'_>,
        store: &dyn KnowledgeStore,
    ) -> Result<Option<UsageRecord>, Error> {
        let (path, existing) = match self.target {
            Target::Working => (
                WORKING_MEMORY_PATH.to_owned(),
                read_text(store, WORKING_MEMORY_PATH).await?,
            ),
            Target::Conversation => {
                check_id(turn.conversation_id)?;
                let now = OffsetDateTime::now_utc();
                let (year, month, day) = now.to_calendar_date();
                let (hour, minute, second) = now.to_hms();
                let stamp = format!(
                    "{year:04}{:02}{day:02}T{hour:02}{minute:02}{second:02}",
                    month as u8
                );
                (
                    format!("{CONVERSATIONS_PREFIX}{stamp}_{}.md", turn.conversation_id),
                    String::new(),
                )
            }
        };
        let existing = if existing.is_empty() {
            "(empty)"
        } else {
            &existing
        };
        let prompt = self
            .template
            .split("{events}")
            .map(|part| part.replace("{existing}", existing))
            .collect::<Vec<_>>()
            .join(&turn.transcript()?);
        let (text, usage) = turn
            .auxiliary_model(&self.model, prompt, "aggregation")
            .await?;
        store.put(&path, text.as_bytes()).await?;
        Ok(usage)
    }

    pub(crate) async fn run(&self, turn: &CompletedTurn<'_>, store: &dyn KnowledgeStore) {
        let strategy = self.name();
        let event_count = turn.events.len();
        let started =
            turn.maintenance_info(json!({"strategy":strategy, "event_count":event_count}));
        let _ = turn.observe(Observation::AggregationStarted(started)).await;
        let result = match self.update(turn, store).await {
            Ok(charge) => {
                let usage = charge.map(|r| json!(r.usage)).unwrap_or_else(|| json!({}));
                Observation::AggregationCompleted(turn.maintenance_info(json!({
                    "strategy":strategy, "event_count":event_count, "llm_calls":1, "usage":usage,
                })))
            }
            Err(error) => {
                let kind = match error {
                    Error::Provider(_) => "provider",
                    Error::Storage(_) => "storage",
                    Error::Limit(_) => "limit",
                    _ => "aggregation",
                };
                Observation::AggregationFailed(turn.maintenance_info(json!({
                    "strategy":strategy, "error_type":kind, "error":"Aggregation failed",
                })))
            }
        };
        let _ = turn.observe(result).await;
    }
}
