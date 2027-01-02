mod dispatch;
mod start;
use crate::{
    agent::{Start, new_id},
    *,
};
use dispatch::Dispatch;
use froodi::DefaultScope;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// All blocking phases of a run share one absolute deadline. An interrupted
/// observer must not prevent an already completed task from returning.
pub(crate) struct RunControl<'a> {
    cancel: CancellationToken,
    task: Option<&'a Task>,
    deadline: Option<tokio::time::Instant>,
}
impl<'a> RunControl<'a> {
    pub fn new(cancel: CancellationToken, task: Option<&'a Task>, budget: &Budget) -> Self {
        Self {
            cancel,
            task,
            deadline: budget.deadline(),
        }
    }

    async fn interrupted(&self) -> Error {
        tokio::select! {
            biased;
            _=self.cancel.cancelled()=>Error::Cancelled,
            _=async{
                if let Some(time)=self.deadline{tokio::time::sleep_until(time).await}
                else{std::future::pending::<()>().await}
            }=>Error::Limit(Limit::Time),
            error=async{
                if let Some(task)=self.task{task.interrupted().await}
                else{std::future::pending().await}
            }=>error,
        }
    }

    async fn run<T>(&self, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        tokio::select! {
            biased;
            error=self.interrupted()=>Err(error),
            result=work=>result,
        }
    }

    /// The owner already has the outcome. Make a best effort to publish it
    /// even if interrupted, without waiting past the caller's deadline.
    pub async fn publish(
        &self,
        send: impl Future<Output = Result<(), Error>>,
    ) -> Result<(), Error> {
        tokio::select! {
            biased;
            result=send=>result,
            _=self.interrupted()=>Ok(()),
        }
    }
}

pub(crate) struct Turn<'a, D> {
    pub conversation: &'a Conversation<D>,
    pub bus: Arc<dyn EventBus>,
    pub owner: Option<&'a Scope>,
    pub task: Option<Task>,
    pub context: RunContext,
}
impl<D> std::ops::Deref for Turn<'_, D> {
    type Target = Conversation<D>;
    fn deref(&self) -> &Self::Target {
        self.conversation
    }
}
impl<D: Send + 'static> Turn<'_, D> {
    pub(crate) async fn execute<O: Send + 'static>(
        &self,
        start: Start,
        budget: Budget,
        cancel: CancellationToken,
        output: &ResponseSchema<O>,
    ) -> Result<AgentReply<O, D>, Error> {
        let control = RunControl::new(cancel, self.task.as_ref(), &budget);
        let lease = self
            .task
            .as_ref()
            .map(|task| {
                task.enter(Some((
                    &self.config.name,
                    self.id(),
                    self.session.stream_id,
                    &self.bus,
                )))
            })
            .transpose()?;
        let result = self
            .execute_scoped(start, budget, &control, output, lease.as_ref())
            .await;
        if let (Some(task), Some(lease)) = (&self.task, lease)
            && let Some(terminal) = lease.end(
                result
                    .as_ref()
                    .map(|reply| (Value::String(reply.body.clone()), reply.usage)),
            )
        {
            let published = control.publish(task.publish(terminal)).await;
            if result.is_ok() {
                published?;
            }
        }
        result
    }

    pub(crate) async fn execute_scoped<O: Send + 'static>(
        &self,
        start: Start,
        budget: Budget,
        control: &RunControl<'_>,
        output: &ResponseSchema<O>,
        lease: Option<&crate::task::TaskLease>,
    ) -> Result<AgentReply<O, D>, Error> {
        let _guard = control
            .run(async {
                if let Some(lease) = lease {
                    lease.initialize().await?;
                }
                Ok(self.session.gate.lock().await)
            })
            .await?;
        let request = self.session.scope.child(DefaultScope::Request)?;
        if let Some(owner) = self.owner {
            if !matches!(self.config.inheritance, Inheritance::SharedSession) {
                owner.track(self.session.scope.clone())?;
            }
            owner.track(request.clone())?;
        }
        let result = control
            .run(async {
                let mut reply = {
                    let (reply, events, plugins) =
                        self.drive(start, &request, &budget, output).await?;
                    plugins
                        .complete(&CompletedTurn {
                            agent: &self.config.name,
                            conversation_id: self.id(),
                            events: &events,
                            history: self.config.history.as_ref(),
                            budget: &budget,
                            bus: self.bus.as_ref(),
                        })
                        .await;
                    reply
                };
                if let Some((trigger, strategy)) = &self.config.compaction {
                    reply.compaction = self.maintain(*trigger, strategy, &budget).await;
                }
                reply.usage = budget.usage();
                reply.usage_report = budget.report();
                if let Some(task) = &self.task {
                    task.check_running()?;
                }
                Ok(reply)
            })
            .await;
        // Finalizers must run to completion even if cancellation won the race.
        request.plugins.lock().unwrap().outcome = match &result {
            Ok(_) => PluginExit::Completed,
            Err(Error::Cancelled) => PluginExit::Cancelled,
            Err(Error::ApprovalRequired(_) | Error::ClientToolsRequired(_)) => {
                PluginExit::Interrupted
            }
            Err(_) => PluginExit::Failed,
        };
        request.close().await;
        result
    }

    async fn record(&self, events: &mut Vec<Event>, batch: Vec<Event>) -> Result<(), Error> {
        self.config.history.append(self.id(), &batch).await?;
        events.extend_from_slice(&batch);
        for event in batch {
            self.bus.publish(self.id(), event).await?;
        }
        Ok(())
    }

    async fn drive<O: Send + 'static>(
        &self,
        start: Start,
        scope: &Scope,
        budget: &Budget,
        output: &ResponseSchema<O>,
    ) -> Result<(AgentReply<O, D>, Vec<Event>, ActivePlugins), Error> {
        let cfg = &self.config;
        let mut errors = vec![];
        let (mut events, plugins) = self.begin(start, scope, budget, &mut errors).await?;
        let boundary = if cfg.compaction.is_some() {
            self.boundary_for(&events).await?
        } else {
            None
        };
        let assembler = plugins.assembler(&self.context.assembler);
        let mut fragments = Vec::new();
        if let Some(prompt) = &self.context.prompt {
            fragments.push(prompt.clone());
        } else {
            fragments.extend(cfg.prompt.iter().filter(|s| !s.is_empty()).cloned());
            if !cfg.dynamic_prompts.is_empty() {
                let event = Arc::new(
                    crate::replay::trigger(&events)
                        .ok_or_else(|| Error::Config("no trigger event".into()))?
                        .clone(),
                );
                for prompt in &cfg.dynamic_prompts {
                    let text = prompt
                        .render(
                            event.clone(),
                            self.id(),
                            scope,
                            &self.context,
                            &fragments.join("\n"),
                        )
                        .await?;
                    if !text.is_empty() {
                        fragments.push(text);
                    }
                }
            }
            fragments.extend(plugins.prompts());
        }
        fragments.extend(output.system_prompt());
        // Without policies, extend messages incrementally as tools complete.
        // Otherwise derive a fresh view from the full transcript on every call.
        let mut messages = if assembler.is_empty() {
            let mut messages =
                Event::messages(&crate::compact::project(&events, boundary.as_ref()))?;
            crate::assembly::instructions(&mut messages, &fragments);
            Some(messages)
        } else {
            None
        };
        let schema = output.spec().map(|spec| cfg.provider.request_schema(spec));
        let mut builtin_results = Vec::new();
        let (body, parts, metadata) = loop {
            if let Some(batch) = crate::replay::trigger(&events)
                && let Some((body, metadata, event)) = batch.final_reply()?
            {
                self.record(&mut events, vec![event]).await?;
                let parts = vec![Input::text(&body)];
                break (body, parts, metadata);
            }
            if let Some(request) = self.background_inbox(&events).await?.drain() {
                if let Some(messages) = &mut messages {
                    messages.extend(Event::messages(std::slice::from_ref(&request))?);
                }
                self.record(&mut events, vec![request]).await?;
            }
            let round = plugins.round(cfg, scope, &events).await?;
            let request = ModelRequest {
                messages: match &messages {
                    Some(messages) => messages.clone(),
                    None => {
                        let view = Assembly {
                            prompts: fragments.clone(),
                            events: crate::compact::project(&events, boundary.as_ref())
                                .iter()
                                .filter(|e| crate::assembly::conversational(e))
                                .cloned()
                                .collect(),
                        };
                        let ctx = AssemblyContext::new(self.id(), &cfg.name, scope);
                        assembler.apply(view, &ctx).await?.into_messages()?
                    }
                },
                tools: round.schemas(),
                response_schema: schema.clone(),
                max_output_tokens: self.context.max_output_tokens,
            };
            let reservation = budget.reserve(cfg.provider.token_bound(&request))?;
            let response = cfg
                .model
                .clone()
                .oneshot(ModelCall {
                    request,
                    stream: DeltaSink::for_stream(self.bus.clone(), self.id()),
                })
                .await?;
            reservation.finish(&response, "model_call").await?;
            response.validate_output()?;
            let mut event = Event::response(&response);
            let mut records: Vec<_> = response
                .builtin_results
                .iter()
                .flat_map(Event::builtin)
                .collect();
            builtin_results.extend(response.builtin_results);
            if response.tool_calls.is_empty() {
                records.push(event);
                self.record(&mut events, records).await?;
                let parts = if response.parts.is_empty() && !response.content.is_empty() {
                    vec![Input::text(&response.content)]
                } else {
                    response.parts
                };
                break (response.content, parts, response.metadata);
            }
            round.bind(&mut event, &response.tool_calls);
            let calls = ToolBatch::from_provider(response.tool_calls)?;
            let previous = events.len();
            records.extend(event.with_announcements()?);
            self.record(&mut events, records).await?;
            self.batch(
                &mut events,
                &round,
                budget,
                &mut errors,
                calls,
                Dispatch::Live,
            )
            .await?;
            if let Some(messages) = &mut messages {
                messages.extend(Event::messages(&events[previous..])?);
            }
        };
        let content = output
            .validate(&body, &metadata, self.id(), scope, &self.context.variables)
            .await?;
        let reply = AgentReply {
            content,
            body,
            parts,
            metadata,
            builtin_results,
            variables: self.context.variables.clone(),
            usage: Usage::default(),
            usage_report: UsageReport::default(),
            conversation: self.conversation.clone(),
            tool_errors: errors,
            compaction: None,
        };
        Ok((reply, events, plugins))
    }

    fn pending(&self, id: &str, calls: &[ToolCall]) -> Error {
        Error::ApprovalRequired(Box::new(PendingApproval {
            conversation_id: self.id().into(),
            id: id.into(),
            calls: calls.to_vec(),
        }))
    }
}
