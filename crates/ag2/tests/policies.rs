use ag2::*;
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

struct Counter {
    active: AtomicUsize,
    peak: AtomicUsize,
}
#[tool]
async fn count(n: u32, Inject(counter): Inject<Counter>) -> u32 {
    let active = counter.active.fetch_add(1, Ordering::SeqCst) + 1;
    counter.peak.fetch_max(active, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis((4 - n) as u64)).await;
    counter.active.fetch_sub(1, Ordering::SeqCst);
    n
}

#[tokio::test]
async fn batch_has_one_concurrency_policy_and_preserves_input_order() {
    use froodi::{DefaultScope::App, registry};
    for (policy, expected) in [
        (Concurrency::Parallel, 3),
        (Concurrency::Sequential, 1),
        (Concurrency::Limited(2.try_into().unwrap()), 2),
    ] {
        let app = Container::new(
            registry! {provide(App,||Ok(Counter{active:AtomicUsize::new(0),peak:AtomicUsize::new(0)}))},
        );
        let calls = (1..=3)
            .map(|n| ToolCall::new("count", json!({"n":n})))
            .collect();
        let model = TestConfig::new([ModelResponse::calls(calls), ModelResponse::text("done")]);
        let agent = Agent::new("a", model.clone())
            .container(app.clone())
            .tool(count)
            .concurrency(policy);
        agent.ask("go").await.unwrap();
        assert_eq!(
            app.get::<Counter>()
                .await
                .unwrap()
                .peak
                .load(Ordering::SeqCst),
            expected
        );
        let requests = model.requests();
        let results = requests[1]
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(results, ["1", "2", "3"]);
        app.close().await;
    }
}

#[tool]
fn fail() -> Result<String, std::io::Error> {
    Err(std::io::Error::other("sensitive internal details"))
}
#[tokio::test]
async fn private_errors_stay_out_of_history() {
    let config = TestConfig::new([
        Step::from(ToolCall::new("fail", json!({}))),
        Step::from("failed"),
    ]);
    let agent = Agent::new("redact", config.clone()).tool(fail);
    let reply = agent.ask("go").await.unwrap();
    assert!(reply.tool_errors[0].to_string().contains("sensitive"));
    assert!(
        !serde_json::to_string(&reply.history().await.unwrap())
            .unwrap()
            .contains("sensitive")
    );
    assert_eq!(
        config.requests()[1].messages[2].content,
        "Tool execution failed"
    );
}

#[tokio::test]
async fn strict_budget_checks_before_dispatch_soft_records_actual_usage() {
    let strict = Limits {
        tokens: Some(10),
        policy: TokenPolicy::Strict,
        ..Default::default()
    };
    let large = TestConfig::new(["one"]).with_token_bound(11);
    assert!(matches!(
        Agent::new("a", large.clone())
            .limits(strict.clone())
            .ask("q")
            .await,
        Err(Error::Limit(Limit::Tokens))
    ));
    assert!(large.requests().is_empty());
    let unknown = TestConfig::new(["one"]);
    assert!(matches!(
        Agent::new("a", unknown.clone())
            .limits(strict)
            .ask("q")
            .await,
        Err(Error::Config(_))
    ));
    assert!(unknown.requests().is_empty());
    let response = ModelResponse {
        usage: Usage {
            input_tokens: 11,
            output_tokens: 2,
        },
        ..ModelResponse::text("yes")
    };
    let answer = Agent::new("a", TestConfig::new([response]))
        .limits(Limits {
            tokens: Some(10),
            ..Default::default()
        })
        .ask("q")
        .await
        .unwrap();
    assert_eq!(answer.usage.total(), 13);
}

#[tokio::test]
async fn child_failures_can_abort_or_become_safe_results() {
    for policy in [ChildFailure::Isolate, ChildFailure::Propagate] {
        let worker = Agent::new("child", TestConfig::new(["never"])).limits(Limits {
            model_calls: Some(0),
            ..Default::default()
        });
        let model = TestConfig::new([
            Step::from(ToolCall::new("task_child", json!({"objective":"question"}))),
            Step::from("partial"),
        ]);
        let answer = Agent::new("parent", model)
            .tool(worker.as_tool("delegate"))
            .child_failure(policy)
            .ask("go")
            .await;
        match policy {
            ChildFailure::Isolate => assert!(matches!(
                answer.unwrap().tool_errors.first(),
                Some(Error::Limit(Limit::ModelCalls))
            )),
            ChildFailure::Propagate => {
                assert!(matches!(answer, Err(Error::Limit(Limit::ModelCalls))))
            }
        }
    }
}

#[tokio::test]
async fn unknown_events_survive_storage_and_cannot_be_executed() {
    let raw = json!({"__event__":"app.Custom","meta":{"x":14}});
    let unknown: Event = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(serde_json::to_value(&unknown).unwrap(), raw);
    let agent = Agent::new("a", TestConfig::new(["one"]));
    let convo = agent.conversation().unwrap();
    convo.ask("go").await.unwrap();
    let before = convo.history().await.unwrap();
    assert!(matches!(
        convo.resume(vec![unknown, Event::request("next")]).await,
        Err(Error::UnsupportedEvent(_))
    ));
    assert_eq!(convo.history().await.unwrap(), before);
}

#[tokio::test]
async fn memory_event_queues() {
    let bus = Arc::new(MemoryEventBus::default());
    let mut sub = bus
        .subscribe("one", 1, OverflowPolicy::Error)
        .await
        .unwrap();
    bus.publish("one", Event::request("a")).await.unwrap();
    assert!(matches!(
        bus.publish("one", Event::request("b")).await,
        Err(Error::Delivery(_))
    ));
    assert!(sub.recv().await.is_some());
    assert_eq!(sub.missed(), 1);
}

#[cfg(feature = "middleware")]
#[tokio::test]
async fn tower_layer_trims_model_view_only() {
    let provider = TestConfig::new(["first", "second"]);
    let agent = Agent::new("a", provider.clone())
        .prompt("guide")
        .model_layer(middleware::HistoryLimiter(1.try_into().unwrap()));
    let response = agent
        .ask("initial")
        .await
        .unwrap()
        .ask("follow")
        .await
        .unwrap();
    assert_eq!(response.history().await.unwrap().len(), 4);
    assert_eq!(provider.requests()[1].messages.len(), 2);
}

#[tokio::test]
async fn isolated_subagent_cannot_hide_a_parent_limit() {
    let child = Agent::new("child", TestConfig::new(["never"]));
    let model = TestConfig::new([
        Step::from(ToolCall::new("task_child", json!({"objective":"question"}))),
        Step::from("should not run"),
    ]);
    let answer = Agent::new("parent", model.clone())
        .tool(child.as_tool("delegate"))
        .limits(Limits {
            max_depth: Some(0),
            ..Default::default()
        })
        .ask("go")
        .await;
    assert!(matches!(answer, Err(Error::Limit(Limit::Depth))));
    assert_eq!(model.requests().len(), 1);
    assert!(child.provider().requests().is_empty());
}
#[tokio::test]
async fn token_admission_accounts_for_partial_total_and_inconsistent_measurements() {
    let total_only = UsageDetails {
        total_tokens: Some(10),
        ..Default::default()
    };
    let partial = UsageDetails {
        prompt_tokens: Some(4),
        ..Default::default()
    };
    let understated = UsageDetails {
        prompt_tokens: Some(8),
        completion_tokens: Some(2),
        total_tokens: Some(2),
        ..Default::default()
    };
    for (details, policy, limit) in [
        (total_only, TokenPolicy::Strict, 10),
        (total_only, TokenPolicy::Soft, 10),
        (partial, TokenPolicy::Strict, 14),
        (UsageDetails::default(), TokenPolicy::Strict, 10),
        (understated, TokenPolicy::Strict, 12),
    ] {
        let first =
            ModelResponse::calls(vec![ToolCall::new("noop", json!({}))]).with_usage(details);
        let model = TestConfig::new([Step::from(first), Step::from("extra")]).with_token_bound(10);
        let chat = Agent::new("limited", model.clone())
            .limits(Limits {
                tokens: Some(limit),
                policy,
                ..Default::default()
            })
            .conversation()
            .unwrap();
        assert!(
            matches!(chat.ask("go").await, Err(Error::Limit(Limit::Tokens))),
            "{details:?} under {policy:?}"
        );
        assert_eq!(model.requests().len(), 1);
        assert_eq!(chat.usage_report().await.unwrap().total, details);
    }
}

#[tokio::test]
async fn strict_reservation_releases_only_confirmed_unused_tokens() {
    for details in [
        UsageDetails {
            prompt_tokens: Some(2),
            completion_tokens: Some(1),
            ..Default::default()
        },
        UsageDetails {
            total_tokens: Some(0),
            ..Default::default()
        },
        UsageDetails {
            total_tokens: Some(3),
            ..Default::default()
        },
    ] {
        let first =
            ModelResponse::calls(vec![ToolCall::new("noop", json!({}))]).with_usage(details);
        let model = TestConfig::new([Step::from(first), Step::from("done")]).with_token_bound(10);
        let reply = Agent::new("limited", model.clone())
            .limits(Limits {
                tokens: Some(13),
                policy: TokenPolicy::Strict,
                ..Default::default()
            })
            .ask("go")
            .await
            .unwrap();
        assert_eq!(reply.body, "done");
        assert_eq!(model.requests().len(), 2);
    }
}
#[tokio::test]
async fn reported_total_above_a_certified_bound_is_recorded_once_and_rejected() {
    let response = ModelResponse::text("answer").with_usage(UsageDetails {
        total_tokens: Some(11),
        ..Default::default()
    });
    let chat = Agent::new("limited", TestConfig::new([response]).with_token_bound(10))
        .limits(Limits {
            tokens: Some(50),
            policy: TokenPolicy::Strict,
            ..Default::default()
        })
        .conversation()
        .unwrap();
    assert!(matches!(
        chat.ask("go").await,
        Err(Error::Limit(Limit::Tokens))
    ));
    let report = chat.usage_report().await.unwrap();
    assert_eq!(report.records.len(), 1);
    assert_eq!(report.total.total_tokens, Some(11));
    assert_eq!(report.total.prompt_tokens, None);
}
