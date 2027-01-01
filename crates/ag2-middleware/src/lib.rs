//! Tower layers for model requests.
#![forbid(unsafe_code)]
use ag2_core::{ModelCall, Role};
use std::{
    num::NonZeroUsize,
    task::{Context, Poll},
};
use tower::{Layer, Service};

/// Retain the newest N user turns, never splitting a tool call from its result.
/// Persistent history is unaffected.
#[derive(Clone, Copy, Debug)]
pub struct HistoryLimiter(pub NonZeroUsize);
impl<S> Layer<S> for HistoryLimiter {
    type Service = LimitedHistory<S>;
    fn layer(&self, inner: S) -> Self::Service {
        LimitedHistory {
            inner,
            turns: self.0.get(),
        }
    }
}
#[derive(Clone)]
pub struct LimitedHistory<S> {
    inner: S,
    turns: usize,
}
impl<S: Service<ModelCall>> Service<ModelCall> for LimitedHistory<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, mut req: ModelCall) -> Self::Future {
        let history = &mut req.request.messages;
        if let Some((cut, _)) = history
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, m)| m.role == Role::User)
            .nth(self.turns - 1)
        {
            let mut i = 0;
            history.retain(|m| {
                let keep = i >= cut || m.role == Role::System;
                i += 1;
                keep
            });
        }
        self.inner.call(req)
    }
}
