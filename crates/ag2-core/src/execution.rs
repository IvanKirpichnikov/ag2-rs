use crate::{
    agent::{Start, decode, new_id, response_schema},
    *,
};
use froodi::DefaultScope;
use futures::{StreamExt, TryStreamExt, stream};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

impl<D: Output> Conversation<D> {
    pub(crate) async fn execute<O: Output>(
        &self,
        start: Start,
        budget: Budget,
        cancel: CancellationToken,
    ) -> Result<AgentReply<O, D>, Error> {
        let _guard = tokio::select! {
            biased;
            _=cancel.cancelled()=>return Err(Error::Cancelled),
            guard=self.session.gate.lock()=>guard,
        };
        let request = self.session.scope.child(DefaultScope::Request)?;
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
            r=self.drive(start,&request,&budget)=>r,
        };
        request.close().await;
        result
    }

    async fn record(&self, events: &mut Vec<Event>, batch: Vec<Event>) -> Result<(), Error> {
        self.config.history.append(self.id(), &batch).await?;
        events.extend_from_slice(&batch);
        for event in batch {
            self.config.bus.publish(self.id(), event).await?;
        }
        Ok(())
    }

    async fn drive<O: Output>(
        &self,
        start: Start,
        scope: &Scope,
        budget: &Budget,
    ) -> Result<AgentReply<O, D>, Error> {
        let cfg = &self.config;
        let mut errors = vec![];
        let mut events = self.history().await?;
        match start {
            Start::Ask(text) => {
                if let Some(Event::PendingApproval { id, calls }) = events.last() {
                    return Err(self.pending(id, calls));
                }
                if let Some(call) = outstanding(&events)?.first() {
                    return Err(Error::Unresolved(call.id.clone()));
                }
                self.record(&mut events, vec![Event::request(text)]).await?;
            }
            Start::Resume(trajectory) => {
                // Validate before replacing a durable history.
                Event::messages(&trajectory)?;
                if !matches!(
                    trajectory.last(),
                    Some(Event::ModelRequest(_) | Event::ToolResults(_))
                ) {
                    return Err(Error::Config(
                        "resume expects a request or completed tool batch as trigger".into(),
                    ));
                }
                validate_pairs(&trajectory)?;
                cfg.history.replace(self.id(), &trajectory).await?;
                events = trajectory;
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
                // Consume before executing. A restart can never treat a stale decision as fresh approval.
                events.pop();
                if outstanding(&events)? != pending.calls {
                    return Err(Error::Config("tool batch changed".into()));
                }
                cfg.history.replace(self.id(), &events).await?;
                self.batch(&mut events, scope, budget, &mut errors, Some(allow), false)
                    .await?;
            }
            Start::Recover => {
                if let Some(Event::PendingApproval { id, calls }) = events.last() {
                    return Err(self.pending(id, calls));
                }
                if !outstanding(&events)?.is_empty() {
                    self.batch(&mut events, scope, budget, &mut errors, None, true)
                        .await?;
                } else if !matches!(
                    events.last(),
                    Some(Event::ModelRequest(_) | Event::ToolResults(_))
                ) {
                    return Err(Error::Config("no interrupted turn".into()));
                }
            }
        }
        let mut messages = Event::messages(&events)?;
        if !cfg.prompt.is_empty() {
            messages.insert(0, Message::new(Role::System, &cfg.prompt));
        }
        let tools = cfg
            .tools
            .values()
            .map(|t| t.schema.clone())
            .collect::<Vec<_>>();
        let output = response_schema::<O>();
        loop {
            let request = ModelRequest {
                messages: messages.clone(),
                tools: tools.clone(),
                response_schema: output.clone(),
                max_output_tokens: cfg.max_output_tokens,
            };
            let reservation = budget.reserve((cfg.bound)(&request))?;
            let response = cfg
                .model
                .clone()
                .oneshot(ModelCall {
                    request,
                    stream: DeltaSink::for_stream(cfg.bus.clone(), self.id()),
                })
                .await?;
            reservation.finish(response.usage)?;
            let mut ids = HashSet::new();
            if response
                .tool_calls
                .iter()
                .any(|c| c.id.is_empty() || !ids.insert(&c.id))
            {
                return Err(Error::Provider("duplicate or empty tool id".into()));
            }
            let event = Event::response(&response);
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
                return Ok(AgentReply {
                    content: decode(&response.content)?,
                    body: response.content,
                    usage: budget.usage(),
                    conversation: self.clone(),
                    tool_errors: errors,
                });
            }
            self.batch(&mut events, scope, budget, &mut errors, None, false)
                .await?;
            messages.extend(Event::messages(&events[previous..])?);
        }
    }

    fn pending(&self, id: &str, calls: &[ToolCall]) -> Error {
        Error::ApprovalRequired(Box::new(PendingApproval {
            conversation_id: self.id().into(),
            id: id.into(),
            calls: calls.to_vec(),
        }))
    }

    async fn batch(
        &self,
        events: &mut Vec<Event>,
        scope: &Scope,
        budget: &Budget,
        errors: &mut Vec<Error>,
        approval: Option<bool>,
        recovering: bool,
    ) -> Result<(), Error> {
        let cfg = &self.config;
        let calls = outstanding(events)?;
        let mut completed = HashMap::new();
        if recovering {
            for event in events
                .iter()
                .rev()
                .take_while(|e| !matches!(e, Event::ModelResponse(_)))
            {
                if let Event::ToolResult(v) = event
                    && let Some(id) = v["parent_id"].as_str()
                {
                    completed.insert(id.to_owned(), event.clone());
                }
            }
            for call in &calls {
                if completed.contains_key(&call.id) {
                    continue;
                }
                let retry = match cfg.recovery {
                    Recovery::Manual => false,
                    Recovery::IdempotentOnly => {
                        cfg.tools.get(&call.name).is_some_and(|t| t.idempotent)
                    }
                    Recovery::RetryAll => true,
                };
                if !retry {
                    return Err(Error::Unresolved(call.id.clone()));
                }
            }
        }
        let gated = |c: &ToolCall| cfg.tools.get(&c.name).is_some_and(|t| t.approval);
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
        budget.tools(calls.len().saturating_sub(completed.len()))?;
        let work=calls.iter().enumerate().filter(|(_,call)|!completed.contains_key(&call.id))
            .map(|(i,call)|async move{
                let result=self.invoke(call,scope,budget,approval).await;
                let (value,error)=match result{
                    Ok(value)=>(value,None),
                    Err(e)=>{
                        if matches!(e,Error::Cancelled|Error::ApprovalRequired(_))||
                            (matches!(e,Error::Limit(_)) && cfg.child_failure==ChildFailure::Propagate){return Err(e);}
                        let visible=match cfg.tool_errors{
                            ToolErrors::Abort=>return Err(e),
                            ToolErrors::Redact=>match &e{
                                Error::Data(_)=>"Invalid tool arguments".to_string(),
                                Error::Limit(_)=>"Subagent budget exhausted".to_string(),
                                _=>"Tool execution failed".to_string(),
                            },
                            ToolErrors::Public(render)=>render(&e),
                        };
                        (Value::String(visible),Some(e))
                    }
                };
                let mut event=Event::result(call,value);
                if error.is_some() && let Event::ToolResult(record)=&mut event {
                    record["__event__"]="ag2.events.tool_events.ToolErrorEvent".into();
                    record["error"]=serde_json::json!({"__exception__":"RuntimeError","message":record["result"]["data"]["parts"][0]["content"]});
                }
                Ok::<_,Error>((i,event,error))
            }).collect::<Vec<_>>();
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
        let ordered = results
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Error::Task("incomplete tool batch".into()))?;
        self.record(events, vec![Event::results(&ordered)]).await
    }

    async fn invoke(
        &self,
        call: &ToolCall,
        scope: &Scope,
        budget: &Budget,
        approval: Option<bool>,
    ) -> Result<Value, Error> {
        let tool = self
            .config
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
                return Ok(Value::String("Tool call denied by user".into()));
            }
        }
        let action = scope.child(DefaultScope::Action)?;
        let context = Context {
            call_id: call.id.clone(),
            conversation_id: self.id().to_owned(),
            container: action.container.clone(),
            budget: budget.clone(),
            parent: AgentContext {
                session: self.session.scope.clone(),
                app: self.config.app.clone(),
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
fn validate_pairs(events: &[Event]) -> Result<(), Error> {
    let mut ids = HashSet::new();
    for message in Event::messages(events)? {
        if let Some(id) = message.tool_call_id {
            if !ids.remove(&id) {
                return Err(Error::Config("unmatched tool result".into()));
            }
        } else if !ids.is_empty() {
            return Err(Error::Config("incomplete tool call sequence".into()));
        }
        for c in message.tool_calls {
            if !ids.insert(c.id) {
                return Err(Error::Config("duplicate tool call".into()));
            }
        }
    }
    if !ids.is_empty() {
        return Err(Error::Config("missing tool results".into()));
    }
    Ok(())
}
