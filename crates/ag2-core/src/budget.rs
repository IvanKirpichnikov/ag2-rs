use crate::{Error, Limit, Usage};
use std::sync::{Arc, Mutex};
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
    reserved: u64,
}
struct Node {
    limits: Limits,
    deadline: Option<Instant>,
    counts: Mutex<Counts>,
}
impl Node {
    fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            deadline: limits.timeout.and_then(|d| Instant::now().checked_add(d)),
            limits,
            counts: Mutex::default(),
        })
    }
}
/// Ancestors are locked in root-to-leaf order for atomic batch admission.
#[derive(Clone)]
pub(crate) struct Budget(Vec<Arc<Node>>);
impl Budget {
    pub fn new(limits: Limits) -> Self {
        Self(vec![Node::new(limits)])
    }
    pub fn child(&self, limits: Limits) -> Result<Self, Error> {
        for (i, node) in self.0.iter().enumerate() {
            if node.limits.max_depth.is_some_and(|n| self.0.len() - i > n) {
                return Err(Error::Limit(Limit::Depth));
            }
        }
        let mut path = self.0.clone();
        path.push(Node::new(limits));
        Ok(Self(path))
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.0.iter().filter_map(|n| n.deadline).min()
    }
    pub fn usage(&self) -> Usage {
        self.0.last().unwrap().counts.lock().unwrap().usage
    }
    pub fn tools(&self, n: usize) -> Result<(), Error> {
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
                return Err(Error::Limit(Limit::ToolCalls));
            }
        }
        for state in &mut counters {
            state.tools += n;
        }
        Ok(())
    }
    pub fn reserve(&self, bound: Option<u64>) -> Result<Reservation, Error> {
        let mut counters = self
            .0
            .iter()
            .map(|node| node.counts.lock().unwrap())
            .collect::<Vec<_>>();
        let mut held = Vec::new();
        for (node, state) in self.0.iter().zip(&counters) {
            if node.limits.model_calls.is_some_and(|n| state.models >= n) {
                return Err(Error::Limit(Limit::ModelCalls));
            }
            let mut amount = 0;
            if let Some(tokens) = node.limits.tokens {
                let remaining = tokens
                    .saturating_sub(state.usage.total())
                    .saturating_sub(state.reserved);
                if remaining == 0 {
                    return Err(Error::Limit(Limit::Tokens));
                }
                if matches!(node.limits.policy, TokenPolicy::Strict) {
                    amount = bound.ok_or_else(|| {
                        Error::Config(
                            "strict token accounting needs a certified provider bound".into(),
                        )
                    })?;
                    if amount > remaining {
                        return Err(Error::Limit(Limit::Tokens));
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
    pub fn finish(mut self, usage: Usage) -> Result<(), Error> {
        let mut exceeded = false;
        for (node, held) in self.budget.0.iter().zip(&mut self.held) {
            let mut counts = node.counts.lock().unwrap();
            counts.usage += usage;
            if matches!(node.limits.policy, TokenPolicy::Strict)
                && node.limits.tokens.is_some()
                && usage.total() > *held
            {
                exceeded = true;
            }
            counts.reserved -= *held;
            *held = 0;
        }
        if exceeded {
            Err(Error::Limit(Limit::Tokens))
        } else {
            Ok(())
        }
    }
}
