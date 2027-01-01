use crate::{
    agent::{Start, new_id},
    *,
};
use froodi::DefaultScope;
use futures::{StreamExt, TryStreamExt, stream};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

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
        let _guard = tokio::select! {
            biased;
            _=cancel.cancelled()=>return Err(Error::Cancelled),
            guard=self.session.gate.lock()=>guard,
        };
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
            .execute_scoped(start, budget, cancel.clone(), output, lease.as_ref())
            .await;
        if let (Some(task), Some(lease)) = (&self.task, lease)
            && let Some(terminal) = lease.end(
                result
                    .as_ref()
                    .map(|reply| (Value::String(reply.body.clone()), reply.usage)),
            )
        {
            // The owner always has the terminal observation. Cancellation and
            // expiry must also work if an optional bus subscriber stopped reading.
            let published = tokio::select! {
                biased;
                sent=task.publish(terminal)=>sent,
                _=cancel.cancelled()=>Err(Error::Cancelled),
                _=task.interrupted()=>Err(Error::Cancelled),
                _=std::future::ready(()), if matches!(result,Err(Error::Limit(Limit::Time)))=>Ok(()),
            };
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
        cancel: CancellationToken,
        output: &ResponseSchema<O>,
        lease: Option<&crate::task::TaskLease>,
    ) -> Result<AgentReply<O, D>, Error> {
        let request = self.session.scope.child(DefaultScope::Request)?;
        if let Some(owner) = self.owner {
            if !matches!(self.config.inheritance, Inheritance::SharedSession) {
                owner.track(self.session.scope.clone())?;
            }
            owner.track(request.clone())?;
        }
        let deadline = async {
            if let Some(time) = budget.deadline() {
                tokio::time::sleep_until(time).await
            } else {
                std::future::pending::<()>().await
            }
        };
        let result = tokio::select! {
            biased;
            _=cancel.cancelled()=>Err(Error::Cancelled),
            _=deadline=>Err(Error::Limit(Limit::Time)),
            error=async{
                if let Some(task)=&self.task{task.interrupted().await}else{std::future::pending().await}
            }=>Err(error),
            r=async{
                if let Some(lease)=lease{lease.initialize().await?;}
                let mut reply = {
                    let (reply, events, plugins) = self.drive(start, &request, &budget, output).await?;
                    plugins.complete(&CompletedTurn {
                        agent: &self.config.name,
                        conversation_id: self.id(),
                        events: &events,
                        history: self.config.history.as_ref(),
                        budget: &budget,
                        bus: self.bus.as_ref(),
                    }).await;
                    reply
                };
                if let Some((trigger,strategy))=&self.config.compaction {
                    reply.compaction=self.maintain(*trigger,strategy,&budget).await;
                }
                reply.usage = budget.usage();
                reply.usage_report = budget.report();
                if let Some(task)=&self.task{task.check_running()?;}
                Ok(reply)
            }=>r,
        };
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
        let mut events = self.history().await?;
        let mut start = start;
        let mut inbox = crate::background::Inbox::default();
        if let Start::Ask(prompt) = &mut start
            && !prompt.0.is_empty()
        {
            inbox = self.background_inbox(&events).await?;
            inbox.prepend(prompt);
        }
        let mut plugins =
            ActivePlugins::open(cfg, self.id(), scope, &self.context, &start, &events).await?;
        match start {
            Start::Ask(text) => {
                if text.0.is_empty() {
                    return Err(Error::Config("a prompt needs at least one input".into()));
                }
                if let Some(Event::PendingApproval { id, calls }) = events.last() {
                    return Err(self.pending(id, calls));
                }
                if !events.is_empty() {
                    let replay = Replay::try_from(events)?;
                    if let ReplayPoint::Tools { pending, .. } = replay.point() {
                        return Err(Error::Unresolved(pending[0].id.clone()));
                    }
                    if matches!(replay.point(), ReplayPoint::Model | ReplayPoint::FinalTool)
                        && !matches!(
                            crate::replay::trigger(replay.events()),
                            Some(Event::ModelRequest(_))
                        )
                    {
                        return Err(Error::Config(
                            "recover the interrupted tool round before asking".into(),
                        ));
                    }
                    events = replay.into_events();
                }
                self.record(&mut events, vec![inbox.mark(plugins.input(text))])
                    .await?;
            }
            start @ (Start::Resume(_) | Start::Recover) => {
                let importing = matches!(start, Start::Resume(_));
                if importing && matches!(events.last(), Some(Event::PendingApproval { .. })) {
                    return Err(Error::Config(
                        "resolve the existing approval before replacing history".into(),
                    ));
                }
                let source = if let Start::Resume(trajectory) = start {
                    trajectory
                } else {
                    events.clone()
                };
                let replay = Replay::try_from(source)?;
                let pending_round = match replay.point() {
                    ReplayPoint::Finished => {
                        return Err(Error::Config("no interrupted turn".into()));
                    }
                    ReplayPoint::PendingApproval { id, calls } => {
                        if importing {
                            return Err(Error::Config(
                                "approval belongs to its original conversation".into(),
                            ));
                        }
                        return Err(self.pending(id, calls));
                    }
                    ReplayPoint::Tools { pending, .. } => {
                        // An older copy must not overwrite progress journalled
                        // since import. Reopen this conversation and recover it.
                        if importing && !events.is_empty() {
                            return Err(Error::Config(
                                "import incomplete tools into a fresh conversation or use recover"
                                    .into(),
                            ));
                        }
                        let round = plugins.round(cfg, scope, replay.events()).await?;
                        round.verify(replay.events(), pending)?;
                        for call in pending {
                            if !cfg.is_client_tool(&call.name) && !self.can_retry(call, &round) {
                                return Err(Error::Unresolved(call.id.clone()));
                            }
                        }
                        Some(round)
                    }
                    ReplayPoint::Model | ReplayPoint::FinalTool => None,
                };
                if replay.events() != events {
                    cfg.history.replace(self.id(), replay.events()).await?;
                }
                events = replay.into_events();
                if let Some(round) = pending_round {
                    self.batch(&mut events, &round, budget, &mut errors, None, true)
                        .await?;
                }
            }
            Start::Approve(pending, allow) => {
                let Some(Event::PendingApproval { id, calls }) = events.last() else {
                    return Err(Error::Config("approval expired".into()));
                };
                if self.id() != pending.conversation_id
                    || *id != pending.id
                    || *calls != pending.calls
                {
                    return Err(Error::Config(
                        "approval does not match pending calls".into(),
                    ));
                }
                let validated = Replay::inspect(&events)?;
                if validated.events() != events {
                    return Err(Error::Config(
                        "approval history requires reconciliation".into(),
                    ));
                }
                events.pop();
                if outstanding(&events)? != pending.calls {
                    return Err(Error::Config("tool batch changed".into()));
                }
                let round = plugins.round(cfg, scope, &events).await?;
                round.verify(&events, &pending.calls)?;
                // The gate is local to this agent. Other workers can be
                // approving the same batch through a shared history.
                if !cfg.history.consume_approval(&pending).await? {
                    return Err(Error::Config("approval expired".into()));
                }
                self.batch(&mut events, &round, budget, &mut errors, Some(allow), false)
                    .await?;
            }
            Start::ClientResults(results) => {
                if let Some(Event::PendingApproval { id, calls }) = events.last() {
                    return Err(self.pending(id, calls));
                }
                let calls = outstanding(&events)?;
                let mut completed = completed_calls(&events);
                let mut supplied = HashMap::new();
                for (id, output) in results {
                    if output.final_answer || supplied.insert(id, output).is_some() {
                        return Err(Error::Config("invalid client tool result".into()));
                    }
                }
                let mut ordered = Vec::new();
                let mut fresh = Vec::new();
                for call in &calls {
                    if let Some(result) = completed.remove(&call.id) {
                        ordered.push(result);
                    } else if cfg.is_client_tool(&call.name) {
                        let output = supplied
                            .remove(&call.id)
                            .ok_or_else(|| Error::Config("missing client tool result".into()))?;
                        let event = Event::result(call, output);
                        fresh.push(event.clone());
                        ordered.push(event);
                    } else {
                        return Err(Error::Unresolved(call.id.clone()));
                    }
                }
                if !supplied.is_empty() || fresh.is_empty() {
                    return Err(Error::Config("unmatched client tool results".into()));
                }
                fresh.push(Event::results(&ordered));
                self.record(&mut events, fresh).await?;
            }
        }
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
        let schema = output.json_schema().cloned();
        loop {
            if let Some(batch) = crate::replay::trigger(&events)
                && let Some((body, metadata, event)) = batch.final_reply()?
            {
                self.record(&mut events, vec![event]).await?;
                return Ok((
                    AgentReply {
                        content: output
                            .validate(&body, &metadata, self.id(), scope, &self.context.variables)
                            .await?,
                        variables: self.context.variables.clone(),
                        parts: vec![Input::text(&body)],
                        body,
                        metadata,
                        usage: Usage::default(),
                        usage_report: UsageReport::default(),
                        conversation: self.conversation.clone(),
                        tool_errors: errors,
                        compaction: None,
                    },
                    events,
                    plugins,
                ));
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
            let reservation = budget.reserve((cfg.bound)(&request))?;
            let response = cfg
                .model
                .clone()
                .oneshot(ModelCall {
                    request,
                    stream: DeltaSink::for_stream(self.bus.clone(), self.id()),
                })
                .await?;
            let charged = reservation.finish(response.counters().basic());
            if let Some(spend) = UsageRecord::for_model(&response) {
                budget.record(spend).await?;
            }
            charged?;
            let mut ids = HashSet::new();
            if response
                .tool_calls
                .iter()
                .any(|c| c.id.is_empty() || !ids.insert(&c.id))
            {
                return Err(Error::Provider("duplicate or empty tool id".into()));
            }
            if !response.parts.is_empty()
                && response.content != ModelResponse::text_of(&response.parts)
            {
                return Err(Error::Provider(
                    "model text disagrees with output parts".into(),
                ));
            }
            let mut event = Event::response(&response);
            round.bind(&mut event, &response.tool_calls);
            let mut batch = vec![event.clone()];
            if let Event::ModelResponse(v) = &event
                && !response.tool_calls.is_empty()
            {
                batch.push(Event::ToolCalls(v["tool_calls"].clone()));
                batch.extend(
                    v["tool_calls"]["calls"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .cloned()
                        .map(Event::ToolCall),
                );
            }
            let previous = events.len();
            self.record(&mut events, batch).await?;
            if response.tool_calls.is_empty() {
                return Ok((
                    AgentReply {
                        content: output
                            .validate(
                                &response.content,
                                &response.metadata,
                                self.id(),
                                scope,
                                &self.context.variables,
                            )
                            .await?,
                        variables: self.context.variables.clone(),
                        parts: if response.parts.is_empty() && !response.content.is_empty() {
                            vec![Input::text(&response.content)]
                        } else {
                            response.parts
                        },
                        body: response.content,
                        metadata: response.metadata,
                        usage: Usage::default(),
                        usage_report: UsageReport::default(),
                        conversation: self.conversation.clone(),
                        tool_errors: errors,
                        compaction: None,
                    },
                    events,
                    plugins,
                ));
            }
            self.batch(&mut events, &round, budget, &mut errors, None, false)
                .await?;
            if let Some(messages) = &mut messages {
                messages.extend(Event::messages(&events[previous..])?);
            }
        }
    }

    fn pending(&self, id: &str, calls: &[ToolCall]) -> Error {
        Error::ApprovalRequired(Box::new(PendingApproval {
            conversation_id: self.id().into(),
            id: id.into(),
            calls: calls.to_vec(),
        }))
    }

    fn can_retry(&self, call: &ToolCall, round: &ToolRound<'_>) -> bool {
        match self.config.recovery {
            Recovery::Manual => false,
            Recovery::IdempotentOnly => round.tools.get(&call.name).is_some_and(|t| t.idempotent),
            Recovery::RetryAll => true,
        }
    }

    async fn batch(
        &self,
        events: &mut Vec<Event>,
        round: &ToolRound<'_>,
        budget: &Budget,
        errors: &mut Vec<Error>,
        approval: Option<bool>,
        recovering: bool,
    ) -> Result<(), Error> {
        let cfg = &self.config;
        let calls = outstanding(events)?;
        let mut completed = if recovering || approval.is_some() {
            completed_calls(events)
        } else {
            HashMap::new()
        };
        let gated = |c: &ToolCall| {
            !completed.contains_key(&c.id) && round.tools.get(&c.name).is_some_and(|t| t.approval)
        };
        if approval.is_none() && cfg.approval.is_none() && calls.iter().any(gated) {
            let id = new_id();
            self.record(
                events,
                vec![Event::PendingApproval {
                    id: id.clone(),
                    calls: calls.clone(),
                }],
            )
            .await?;
            return Err(self.pending(&id, &calls));
        }
        let width = match cfg.concurrency {
            Concurrency::Parallel => calls.len().max(1),
            Concurrency::Limited(n) => n.get(),
            Concurrency::Sequential => 1,
        };
        let clients = calls
            .iter()
            .filter(|c| cfg.is_client_tool(&c.name) && !completed.contains_key(&c.id))
            .cloned()
            .collect::<Vec<_>>();
        let count = calls.len().saturating_sub(completed.len());
        budget.tools(if recovering {
            count.saturating_sub(clients.len())
        } else {
            count
        })?;
        let work = calls
            .iter()
            .enumerate()
            .filter(|(_, call)| {
                !completed.contains_key(&call.id) && !cfg.is_client_tool(&call.name)
            })
            .map(|(i, call)| async move {
                let (event, error) = self.run_tool(call, round, budget, approval).await?;
                Ok::<_, Error>((i, event, error))
            })
            .collect::<Vec<_>>();
        let mut results = vec![None; calls.len()];
        for (i, c) in calls.iter().enumerate() {
            results[i] = completed.remove(&c.id);
        }
        let mut stream = stream::iter(work).buffer_unordered(width);
        while let Some((i, event, error)) = stream.try_next().await? {
            if let Some(e) = error {
                errors.push(e);
            }
            // Journal each completion immediately; the aggregate follows model call order.
            self.record(events, vec![event.clone()]).await?;
            results[i] = Some(event);
        }
        if !clients.is_empty() {
            return Err(Error::ClientToolsRequired(clients));
        }
        let ordered = results
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Error::Task("incomplete tool batch".into()))?;
        self.record(events, vec![Event::results(&ordered)]).await
    }

    async fn run_tool(
        &self,
        call: &ToolCall,
        round: &ToolRound<'_>,
        budget: &Budget,
        approval: Option<bool>,
    ) -> Result<(Event, Option<Error>), Error> {
        let error = match self.invoke(call, round, budget, approval).await {
            Ok(value) => return Ok((Event::result(call, value), None)),
            Err(e) => e,
        };
        budget.check()?;
        if let Some(failure) = crate::human::input_failure(&error) {
            return Err(failure.into());
        }
        if matches!(error, Error::Cancelled | Error::ApprovalRequired(_))
            || (matches!(error, Error::Limit(_))
                && self.config.child_failure == ChildFailure::Propagate)
        {
            return Err(error);
        }
        let visible = match self.config.tool_errors {
            ToolErrors::Abort => return Err(error),
            ToolErrors::Redact => match &error {
                Error::Data(_) => "Invalid tool arguments".to_string(),
                Error::Limit(_) => "Subagent budget exhausted".to_string(),
                _ => "Tool execution failed".to_string(),
            },
            ToolErrors::Public(render) => render(&error),
        };
        let mut event = Event::result(call, Value::String(visible.clone()));
        if let Event::ToolResult(record) = &mut event {
            record["__event__"] = "ag2.events.tool_events.ToolErrorEvent".into();
            record["error"] = serde_json::json!({"__exception__":"RuntimeError","message":visible});
            record["ag2_rs_public_error"] = visible.into();
        }
        Ok((event, Some(error)))
    }

    async fn invoke(
        &self,
        call: &ToolCall,
        round: &ToolRound<'_>,
        budget: &Budget,
        approval: Option<bool>,
    ) -> Result<ToolResult, Error> {
        let tool = round
            .tools
            .get(&call.name)
            .ok_or_else(|| Error::Config(format!("unknown tool {}", call.name)))?;
        if tool.approval {
            let allowed = if let Some(allow) = approval {
                allow
            } else {
                self.config
                    .approval
                    .clone()
                    .ok_or_else(|| Error::Config("missing approval handler".into()))?
                    .oneshot(call.clone())
                    .await?
            };
            if !allowed {
                return Ok(ToolResult::new("Tool call denied by user"));
            }
        }
        let action = round.scope.child(DefaultScope::Action)?;
        let context = Context {
            task: self.task.clone(),
            human: HumanInput::bind(
                self.context.human.as_ref(),
                self.id(),
                Some(&call.id),
                &action,
            ),
            call_id: call.id.clone(),
            variables: self.context.variables.clone(),
            conversation_id: self.id().to_owned(),
            container: action.container.clone(),
            scope: action.clone(),
            budget: budget.clone(),
            parent: AgentContext {
                session: self.session.clone(),
                config: self.config.clone(),
            },
        };
        let result = tool
            .service
            .clone()
            .oneshot(ToolRequest {
                call: call.clone(),
                context,
            })
            .await;
        action.close().await;
        result
    }
}
fn completed_calls(events: &[Event]) -> HashMap<String, Event> {
    events
        .iter()
        .rev()
        .take_while(|e| {
            !matches!(
                e,
                Event::ModelResponse(_) | Event::ToolResults(_) | Event::ModelRequest(_)
            )
        })
        .filter_map(|event| match event {
            Event::ToolResult(v) => Some((v["parent_id"].as_str()?.to_owned(), event.clone())),
            _ => None,
        })
        .collect()
}
fn outstanding(events: &[Event]) -> Result<Vec<ToolCall>, Error> {
    for event in events.iter().rev() {
        match event {
            Event::ToolResults(_) | Event::ModelRequest(_) => break,
            Event::ModelResponse(_) => return event.calls(),
            _ => {}
        }
    }
    Ok(vec![])
}
