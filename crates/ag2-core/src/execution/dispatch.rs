//! Dispatch a validated tool round. Completed outcomes occupy their original
//! positions, even when pending calls finish in a different order.
use super::*;
use froodi::DefaultScope;
use futures::{StreamExt, TryStreamExt, stream};
use std::collections::HashMap;

pub(super) enum Dispatch<'a> {
    Live,
    Recover,
    Approve(&'a PendingApproval, bool),
}

impl<D: Send + 'static> Turn<'_, D> {
    pub(super) fn can_retry(&self, call: &ToolCall, round: &ToolRound<'_>) -> bool {
        match self.config.recovery {
            Recovery::Manual => false,
            Recovery::IdempotentOnly => round.tools.get(&call.name).is_some_and(|t| t.idempotent),
            Recovery::RetryAll => true,
        }
    }

    pub(super) async fn batch(
        &self,
        events: &mut Vec<Event>,
        round: &ToolRound<'_>,
        budget: &Budget,
        errors: &mut Vec<Error>,
        batch: ToolBatch,
        source: Dispatch<'_>,
    ) -> Result<(), Error> {
        let cfg = &self.config;
        let gated = |c: &ToolCall| round.tools.get(&c.name).is_some_and(|t| t.approval);
        let needs_approval = !matches!(source, Dispatch::Approve(..))
            && cfg.approval.is_none()
            && batch.pending().any(gated);
        let (calls, mut results) = batch.into_ordered();
        if needs_approval {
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
        let mut clients = Vec::new();
        let mut work = Vec::new();
        for (i, call) in calls.into_iter().enumerate() {
            if results[i].is_some() {
                continue;
            }
            if cfg.is_client_tool(&call.name) {
                clients.push(call);
            } else {
                work.push((i, call));
            }
        }
        let count = work.len()
            + if matches!(source, Dispatch::Recover) {
                0
            } else {
                clients.len()
            };
        budget.tools(count)?;
        let approval = match source {
            Dispatch::Approve(pending, allow) => {
                // After all local checks, atomically claim the batch across workers.
                if !cfg.history.consume_approval(pending).await? {
                    return Err(Error::Config("approval expired".into()));
                }
                Some(allow)
            }
            _ => None,
        };
        let work = work
            .into_iter()
            .map(|(i, call)| async move {
                let (event, error) = self.run_tool(&call, round, budget, approval).await?;
                Ok::<_, Error>((i, event, error))
            })
            .collect::<Vec<_>>();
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

    pub(super) async fn accept_client_results(
        &self,
        events: &mut Vec<Event>,
        batch: ToolBatch,
        results: Vec<(String, ToolResult)>,
    ) -> Result<(), Error> {
        let mut supplied = HashMap::new();
        for (id, output) in results {
            if output.final_answer || supplied.insert(id, output).is_some() {
                return Err(Error::Config("invalid client tool result".into()));
            }
        }
        let (calls, completed) = batch.into_ordered();
        let mut ordered = Vec::with_capacity(calls.len());
        let mut fresh = Vec::new();
        for (call, result) in calls.iter().zip(completed) {
            if let Some(result) = result {
                ordered.push(result);
            } else if self.config.is_client_tool(&call.name) {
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
        self.record(events, fresh).await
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
            record["__event__"] = if round.tools.contains_key(&call.name) {
                "ag2.events.tool_events.ToolErrorEvent"
            } else {
                "ag2.events.tool_events.ToolNotFoundEvent"
            }
            .into();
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
