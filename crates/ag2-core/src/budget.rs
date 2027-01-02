use crate::{Error, EventBus, History, Limit, ModelResponse, Usage, UsageRecord, UsageReport};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::time::Instant;

#[derive(Debug, Default, Clone, Copy)]
pub enum TokenPolicy {
    #[default]
    Soft,
    Strict,
}
#[derive(Debug, Default, Clone)]
pub struct Limits {
    pub max_depth: Option<usize>,
    pub model_calls: Option<usize>,
    pub tool_calls: Option<usize>,
    pub tokens: Option<u64>,
    pub policy: TokenPolicy,
    pub timeout: Option<Duration>,
}
#[derive(Default)]
struct Counts {
    models: usize,
    tools: usize,
    usage: Usage,
    // Admission may know a total or have to retain an unmeasured strict
    // reservation without inventing an input/output split in public reports.
    spent: u64,
    reserved: u64,
}
pub(crate) struct UsageTarget {
    pub id: String,
    pub agent: String,
    pub task: Option<String>,
    pub bus: std::sync::Weak<dyn EventBus>,
    pub background: bool,
    pub history: Arc<dyn History>,
}

/// Foreground charges travel in the transcript. A background route publishes
/// its own envelope to the parent's journal, including consecutive background
/// ancestors. Above the first foreground parent, only forward the charge.
enum Forward {
    Transcript,
    ViaWorker,
    Journal,
}

impl UsageTarget {
    async fn publish(&self, event: crate::Event) -> Result<(), Error> {
        self.history
            .append(&self.id, std::slice::from_ref(&event))
            .await?;
        if let Some(bus) = self.bus.upgrade() {
            bus.publish(&self.id, event).await?;
        }
        Ok(())
    }
}

struct Node {
    target: UsageTarget,
    report: Mutex<UsageReport>,
    limits: Limits,
    deadline: Option<Instant>,
    counts: Mutex<Counts>,
    exhausted: OnceLock<Limit>,
}
impl Node {
    fn new(limits: Limits, target: UsageTarget) -> Arc<Self> {
        Arc::new(Self {
            target,
            report: Mutex::default(),
            deadline: limits.timeout.and_then(|d| Instant::now().checked_add(d)),
            limits,
            counts: Mutex::default(),
            exhausted: OnceLock::new(),
        })
    }
    fn reject(&self, limit: Limit) -> Error {
        Error::Limit(*self.exhausted.get_or_init(|| limit))
    }
}
/// Ancestors are locked in root-to-leaf order for atomic batch admission.
#[derive(Clone)]
pub(crate) struct Budget(Vec<Arc<Node>>);
impl Budget {
    pub fn new(limits: Limits, target: UsageTarget) -> Self {
        Self(vec![Node::new(limits, target)])
    }
    pub fn child(&self, limits: Limits, target: UsageTarget) -> Result<Self, Error> {
        for (i, node) in self.0.iter().enumerate() {
            if node.limits.max_depth.is_some_and(|n| self.0.len() - i > n) {
                return Err(node.reject(Limit::Depth));
            }
        }
        let mut path = self.0.clone();
        path.push(Node::new(limits, target));
        Ok(Self(path))
    }
    /// An ancestor's refusal must propagate through all descendants. A
    /// child's own limits are outside its parent's path and can be isolated.
    pub fn check(&self) -> Result<(), Error> {
        for node in &self.0 {
            if let Some(limit) = node.exhausted.get() {
                return Err(Error::Limit(*limit));
            }
        }
        Ok(())
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.0.iter().filter_map(|n| n.deadline).min()
    }
    pub fn usage(&self) -> Usage {
        self.0.last().unwrap().counts.lock().unwrap().usage
    }
    pub fn report(&self) -> UsageReport {
        self.0.last().unwrap().report.lock().unwrap().clone()
    }

    /// Publish at the source and forward the same identity to each ancestor.
    /// No lock is held while a storage or delivery backend is awaited.
    async fn record(&self, mut record: UsageRecord) -> Result<(), Error> {
        let source = &self.0.last().unwrap().target;
        record.conversation_id = Some(source.id.clone());
        record.agent_name = Some(source.agent.clone());
        let mut failure = None;
        let mut forward = Forward::Transcript;
        for node in self.0.iter().rev() {
            let dest = &node.target;
            node.report.lock().unwrap().push(record.clone());
            let saved = match forward {
                Forward::Transcript => {
                    if dest.background {
                        forward = Forward::ViaWorker;
                    }
                    dest.publish(record.event()).await
                }
                Forward::ViaWorker => {
                    if !dest.background {
                        forward = Forward::Journal;
                    }
                    Ok(())
                }
                Forward::Journal => {
                    let key = crate::background::journal_key(&dest.id);
                    dest.history.append(&key, &[record.event()]).await
                }
            };
            if let Err(e) = saved {
                failure.get_or_insert(e);
            }
            if let Some(task) = &dest.task {
                record.task_id.get_or_insert_with(|| task.clone());
                record.path.insert(0, task.clone());
            }
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn tools(&self, n: usize) -> Result<(), Error> {
        self.check()?;
        let mut counters = self
            .0
            .iter()
            .map(|node| node.counts.lock().unwrap())
            .collect::<Vec<_>>();
        for (node, state) in self.0.iter().zip(&counters) {
            if node
                .limits
                .tool_calls
                .is_some_and(|limit| state.tools.saturating_add(n) > limit)
            {
                return Err(node.reject(Limit::ToolCalls));
            }
        }
        for state in &mut counters {
            state.tools += n;
        }
        Ok(())
    }
    pub fn reserve(&self, bound: Option<u64>) -> Result<Reservation, Error> {
        self.check()?;
        let mut counters = self
            .0
            .iter()
            .map(|node| node.counts.lock().unwrap())
            .collect::<Vec<_>>();
        let mut held = Vec::new();
        for (node, state) in self.0.iter().zip(&counters) {
            if node.limits.model_calls.is_some_and(|n| state.models >= n) {
                return Err(node.reject(Limit::ModelCalls));
            }
            let mut amount = 0;
            if let Some(tokens) = node.limits.tokens {
                let remaining = tokens
                    .saturating_sub(state.spent)
                    .saturating_sub(state.reserved);
                if remaining == 0 {
                    return Err(node.reject(Limit::Tokens));
                }
                if matches!(node.limits.policy, TokenPolicy::Strict) {
                    amount = bound.ok_or_else(|| {
                        Error::Config(
                            "strict token accounting needs a certified provider bound".into(),
                        )
                    })?;
                    if amount > remaining {
                        return Err(node.reject(Limit::Tokens));
                    }
                }
            }
            held.push(amount);
        }
        for (state, &amount) in counters.iter_mut().zip(&held) {
            state.models += 1;
            state.reserved += amount;
        }
        Ok(Reservation {
            budget: self.clone(),
            held,
        })
    }
}
// Unsettled reservations remain charged if the provider failed after admission.
pub(crate) struct Reservation {
    budget: Budget,
    held: Vec<u64>,
}
impl Reservation {
    /// Settle each admitted call once. Record even an over-bound measurement
    /// before returning an error, for both regular and maintenance calls.
    pub async fn finish(
        self,
        response: &ModelResponse,
        kind: &str,
    ) -> Result<Option<UsageRecord>, Error> {
        let details = response.counters();
        let usage = details.basic();
        let known = usage.total().max(details.total_tokens.unwrap_or_default());
        let complete = details.total_tokens.is_some()
            || (details.prompt_tokens.is_some() && details.completion_tokens.is_some());
        for (node, held) in self.budget.0.iter().zip(self.held) {
            let mut counts = node.counts.lock().unwrap();
            counts.usage += usage;
            counts.spent =
                counts
                    .spent
                    .saturating_add(if complete { known } else { known.max(held) });
            counts.reserved -= held;
            if matches!(node.limits.policy, TokenPolicy::Strict)
                && node.limits.tokens.is_some()
                && known > held
            {
                node.reject(Limit::Tokens);
            }
        }
        let charge = UsageRecord::for_model(response, kind);
        if let Some(record) = &charge {
            self.budget.record(record.clone()).await?;
        }
        self.budget.check()?;
        Ok(charge)
    }
}
