//! Serve an AG2 agent over AG-UI. Each ordinary run replays the client's
//! completed transcript into a fresh private conversation. Only outstanding
//! approvals keep server-side state. Authenticate the router before exposing it.
#![forbid(unsafe_code)]
mod input;
mod output;
pub mod wire;
use ag2_core::{
    Agent, AgentRun, Conversation, Error, Output as AgentOutput, OverflowPolicy, PendingApproval,
    Provider,
};
use axum::{
    Json, Router,
    extract::rejection::JsonRejection,
    http::StatusCode,
    response::{IntoResponse, Response, Sse, sse},
    routing::get,
};
use futures::{Stream, StreamExt};
use output::Output;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
pub use wire::{Event, RunAgentInput};
use wire::{Interrupt, Outcome, ResumeStatus};

/// The body or history could not be accepted. Never contains client data.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("invalid AG-UI RunAgentInput body")]
pub struct InvalidInput;

/// Dropping this stream cancels the active run.
pub struct RunStream(mpsc::Receiver<Event>);
impl Stream for RunStream {
    type Item = Event;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

struct Pending<O> {
    conversation: Conversation<O>,
    approval: PendingApproval,
    thread_id: String,
    run_id: String,
    created: Instant,
}

type Store<O> = Arc<Mutex<HashMap<String, Pending<O>>>>;

/// AG-UI server. Clone the same instance across requests in a trust domain.
pub struct AGUIStream<O, P> {
    agent: Agent<O, P>,
    pending: Store<O>,
    approvals: bool,
    trust_prompts: bool,
    queue: usize,
    limit: usize,
    ttl: Duration,
}

impl<O, P> Clone for AGUIStream<O, P> {
    fn clone(&self) -> Self {
        Self {
            agent: self.agent.clone(),
            pending: self.pending.clone(),
            approvals: self.approvals,
            trust_prompts: self.trust_prompts,
            queue: self.queue,
            limit: self.limit,
            ttl: self.ttl,
        }
    }
}

impl<O: AgentOutput, P: Provider> AGUIStream<O, P> {
    pub fn new(agent: Agent<O, P>) -> Self {
        Self {
            agent,
            pending: Default::default(),
            approvals: false,
            trust_prompts: false,
            queue: 32,
            limit: 256,
            ttl: Duration::from_secs(900),
        }
    }

    /// Only enable this if the authenticated client can authorize local tools.
    pub fn client_approvals(mut self, enabled: bool) -> Self {
        self.approvals = enabled;
        self
    }
    /// Promote client system/developer messages to instructions. By default
    /// these messages are included as untrusted context in the user input.
    pub fn trusted_prompts(mut self, enabled: bool) -> Self {
        self.trust_prompts = enabled;
        self
    }
    /// Bound the number and lifetime of incomplete approval requests.
    pub fn pending_limits(mut self, count: usize, ttl: Duration) -> Self {
        self.limit = count;
        self.ttl = ttl;
        self
    }
    /// Per-run queue capacity. Delivery applies backpressure to the agent.
    pub fn queue_capacity(mut self, n: std::num::NonZeroUsize) -> Self {
        self.queue = n.get().min(tokio::sync::Semaphore::MAX_PERMITS);
        self
    }

    pub fn capabilities(&self) -> Value {
        json!({"identity":{"name":self.agent.name(),"type":"ag2"},"transport":{"streaming":true},
               "tools":{"supported":true,"clientProvided":true},"state":{"snapshots":true},
               "humanInTheLoop":{"supported":self.approvals,"approvals":self.approvals,"interrupts":self.approvals}})
    }

    /// GET returns capabilities and POST accepts JSON and streams SSE.
    pub fn router(&self) -> Router {
        let get_agent = self.clone();
        let post_agent = self.clone();
        Router::new().route(
            "/",
            get(move || async move { Json(get_agent.capabilities()) }).post(
                move |request: Result<Json<RunAgentInput>, JsonRejection>| async move {
                    let stream = request
                        .map_err(|_| InvalidInput)
                        .and_then(|Json(input)| post_agent.dispatch(input));
                    http_response(stream)
                },
            ),
        )
    }

    /// Start a run without HTTP, for example when providing a custom transport.
    pub fn dispatch(&self, mut input: RunAgentInput) -> Result<RunStream, InvalidInput> {
        if input.thread_id.trim().is_empty() || input.run_id.trim().is_empty() {
            return Err(InvalidInput);
        }
        if let Some(version) = &input.protocol_version
            && !version
                .split_once('.')
                .is_some_and(|(major, minor)| major == "1" && minor.parse::<u32>().is_ok())
        {
            let (sender, receiver) = mpsc::channel(2);
            sender
                .try_send(Event::RunStarted {
                    thread_id: input.thread_id,
                    run_id: input.run_id,
                    parent_run_id: input.parent_run_id,
                    protocol_version: "1.0".into(),
                })
                .map_err(|_| InvalidInput)?;
            sender
                .try_send(Event::RunError {
                    code: "UNSUPPORTED_PROTOCOL_VERSION".into(),
                    message: "This server supports AG-UI 1.0.".into(),
                })
                .map_err(|_| InvalidInput)?;
            return Ok(RunStream(receiver));
        }
        let (conversation, run) = self.prepare(&mut input)?;
        let (sender, receiver) = mpsc::channel(self.queue);
        let adapter = self.clone();
        tokio::spawn(async move {
            let until_disconnect = sender.clone();
            let result = tokio::select! {
                biased;
                _=until_disconnect.closed()=>None,
                result=adapter.serve(input,conversation.clone(),run,Output::new(sender))=>Some(result)
            };
            if !matches!(result, Some(Ok(true))) {
                conversation.close().await;
            }
        });
        Ok(RunStream(receiver))
    }

    fn prepare(
        &self,
        input: &mut RunAgentInput,
    ) -> Result<(Conversation<O>, AgentRun<O>), InvalidInput> {
        let mut pending = self.pending.lock().map_err(|_| InvalidInput)?;
        pending.retain(|_, p| p.created.elapsed() < self.ttl);
        if let Some(resume) = input.resume.as_deref().filter(|v| !v.is_empty()) {
            let [entry] = resume else {
                return Err(InvalidInput);
            };
            if !self.approvals {
                return Err(InvalidInput);
            }
            let allow = match entry.status {
                ResumeStatus::Resolved => entry
                    .payload
                    .as_bool()
                    .or_else(|| entry.payload["allow"].as_bool())
                    .ok_or(InvalidInput)?,
                ResumeStatus::Cancelled => false,
            };
            let saved = pending.get(&entry.interrupt_id).ok_or(InvalidInput)?;
            if saved.thread_id != input.thread_id
                || input
                    .parent_run_id
                    .as_ref()
                    .is_some_and(|id| id != &saved.run_id)
            {
                return Err(InvalidInput);
            }
            let saved = pending.remove(&entry.interrupt_id).ok_or(InvalidInput)?;
            let run = saved.conversation.approve_run(saved.approval, allow);
            return Ok((saved.conversation, run));
        }
        drop(pending);
        let transcript = input.transcript(self.trust_prompts)?;
        let tools = input
            .tools
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(Into::into);
        let agent = self
            .agent
            .clone()
            .append_prompt(transcript.guidance)
            .client_tools(tools)
            .map_err(|_| InvalidInput)?;
        let conversation = agent.temporary_conversation().map_err(|_| InvalidInput)?;
        let run = conversation.resume_run(transcript.events);
        Ok((conversation, run))
    }

    async fn serve(
        &self,
        input: RunAgentInput,
        conversation: Conversation<O>,
        mut run: AgentRun<O>,
        mut output: Output,
    ) -> Result<bool, ()> {
        let RunAgentInput {
            thread_id,
            run_id,
            parent_run_id,
            state,
            ..
        } = input;
        output
            .send(Event::RunStarted {
                protocol_version: "1.0".into(),
                thread_id: thread_id.clone(),
                run_id: run_id.clone(),
                parent_run_id,
            })
            .await?;
        if let Some(snapshot) = state {
            output.send(Event::StateSnapshot { snapshot }).await?;
        }
        let mut events = run
            .subscribe(self.queue, OverflowPolicy::Wait)
            .await
            .map_err(|_| ())?;
        run.start();
        while let Some(event) = events.recv().await {
            output.forward(event).await?;
        }
        output.finish_message().await?;
        let mut retained = None;
        let outcome = match run.result().await {
            Ok(_) => Outcome::Success {
                pending_tool_call_ids: vec![],
            },
            Err(Error::ClientToolsRequired(calls)) => Outcome::Success {
                pending_tool_call_ids: calls.into_iter().map(|c| c.id).collect(),
            },
            Err(Error::ApprovalRequired(approval)) if self.approvals => {
                let id = approval.id.clone();
                let names = approval
                    .calls
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let entry = Pending {
                    conversation,
                    approval: *approval,
                    thread_id: thread_id.clone(),
                    run_id: run_id.clone(),
                    created: Instant::now(),
                };
                let saved = {
                    let mut pending = self.pending.lock().map_err(|_| ())?;
                    pending.retain(|_, p| p.created.elapsed() < self.ttl);
                    if pending.len() >= self.limit {
                        false
                    } else {
                        pending.insert(id.clone(), entry);
                        true
                    }
                };
                if !saved {
                    return fail(&output, "APPROVAL_CAPACITY").await;
                }
                retained = Some(id.clone());
                Outcome::Interrupt {
                    interrupts: vec![Interrupt {
                        id,
                        reason: "tool_call".into(),
                        message: format!("Allow the requested tools ({names})?"),
                        response_schema: json!({"type":"boolean"}),
                    }],
                }
            }
            Err(Error::ApprovalRequired(_)) => return fail(&output, "APPROVAL_REQUIRED").await,
            Err(Error::Limit(_)) => return fail(&output, "LIMIT_EXCEEDED").await,
            Err(_) => return fail(&output, "AGENT_ERROR").await,
        };
        let usage = std::mem::take(&mut output.usage);
        if output
            .send(Event::RunFinished {
                thread_id,
                run_id,
                outcome,
                usage,
            })
            .await
            .is_err()
        {
            if let Some(id) = retained {
                self.pending.lock().map_err(|_| ())?.remove(&id);
            }
            return Err(());
        }
        Ok(retained.is_some())
    }
}

async fn fail(output: &Output, code: &str) -> Result<bool, ()> {
    output
        .send(Event::RunError {
            code: code.into(),
            message: "The agent could not complete this run.".into(),
        })
        .await?;
    Ok(false)
}

fn http_response(stream: Result<RunStream, InvalidInput>) -> Response {
    match stream {
        Ok(stream) => Sse::new(stream.map(|event| sse::Event::default().json_data(event)))
            .keep_alive(sse::KeepAlive::default())
            .into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":error.to_string()})),
        )
            .into_response(),
    }
}
