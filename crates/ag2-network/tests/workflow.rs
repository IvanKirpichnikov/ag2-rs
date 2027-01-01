use ag2_network::*;
use serde_json::json;

#[tokio::test]
async fn ordered_handlers_run_until_sequence_completion() -> Result<()> {
    let hub = Hub::new();
    for agent in ["writer", "editor", "publisher"] {
        hub.register(agent, move |turn| async move {
            assert_eq!(agent, turn.speaker);
            Ok(Reply::text(format!("{}>{agent}", turn.input)))
        })
        .await?;
    }
    let graph = TransitionGraph::sequence(["writer", "editor", "writer", "publisher"])?;
    let config = serde_json::to_value(&graph)?;
    assert_eq!(serde_json::from_value::<TransitionGraph>(config)?, graph);
    let channel = hub
        .open(Workflow::new(graph), ["editor", "writer", "publisher"])
        .await?;
    let turns = channel.run("outline", 10).await?;
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[3].depth, 3);
    assert_eq!(
        turns[3].event.body(),
        Some("outline>writer>editor>writer>publisher")
    );
    assert_eq!(
        channel.info().await.close_reason.as_deref(),
        Some("sequence_complete")
    );
    assert_eq!(channel.expected().await, None);
    Ok(())
}

#[tokio::test]
async fn graph_priority_and_packet_context_are_atomic() -> Result<()> {
    let hub = Hub::new();
    for agent in ["a", "b", "c"] {
        hub.register_passive(agent).await?;
    }
    let graph = TransitionGraph::new("a")
        .transition(Transition::new(Condition::Always, Target::Stay))
        .transition(
            Transition::new(
                Condition::ContextEquals {
                    key: "ready".into(),
                    value: json!(true),
                },
                Target::Agent("b".into()),
            )
            .priority(-1),
        )
        .transition(
            Transition::new(
                Condition::ToolCalled("review".into()),
                Target::Agent("c".into()),
            )
            .priority(-1),
        )
        .transition(
            Transition::new(
                Condition::FromSpeaker("c".into()),
                Target::RevertToInitiator,
            )
            .priority(-2),
        );
    let channel = hub.open(Workflow::new(graph), ["a", "b", "c"]).await?;
    channel
        .update_context("c", ContextUpdates::default().set("draft", "seed"))
        .await?;
    assert_eq!(channel.state().await.turns.turn_count, 0);
    let packet = Packet::new("review me")
        .route(Routing::Tool {
            tool: "review".into(),
        })
        .updates(ContextUpdates::default().set("ready", true).delete("draft"));
    assert!(matches!(
        channel.packet("b", packet.clone()).await,
        Err(NetworkError::OutOfTurn { .. })
    ));
    assert_eq!(channel.state().await.context["draft"], "seed");
    channel.packet("a", packet).await?;
    assert_eq!(channel.expected().await.as_deref(), Some("b"));
    assert!(!channel.state().await.context.contains_key("draft"));
    channel
        .packet(
            "b",
            Packet::new("approved")
                .route(Routing::Tool {
                    tool: "review".into(),
                })
                .updates(ContextUpdates::default().delete("ready")),
        )
        .await?;
    assert_eq!(channel.expected().await.as_deref(), Some("c"));
    channel.send("c", "back").await?;
    assert_eq!(channel.expected().await.as_deref(), Some("a"));
    let invalid = Packet::new("invalid")
        .route(Routing::Handoff {
            target: "outsider".into(),
            reason: "bad".into(),
        })
        .updates(ContextUpdates::default().set("leaked", true));
    assert!(channel.packet("a", invalid).await.is_err());
    assert!(!channel.state().await.context.contains_key("leaked"));
    assert_eq!(channel.state().await.turns.turn_count, 3);
    Ok(())
}

#[tokio::test]
async fn resolved_handoff_and_finish_override_static_rules() -> Result<()> {
    let hub = Hub::new();
    hub.register("planner", |turn| async move {
        assert_eq!(turn.context["seed"], 2);
        Ok(Reply::Packet(
            Packet::new("ready")
                .route(Routing::Handoff {
                    target: "solver".into(),
                    reason: "needs review".into(),
                })
                .updates(ContextUpdates::default().set("score", 10)),
        ))
    })
    .await?;
    hub.register("solver", |turn| async move {
        assert_eq!(turn.input, "ready");
        assert_eq!(turn.context["score"], 10);
        Ok(Reply::Packet(Packet::new("solution").route(
            Routing::Finish {
                reason: "done".into(),
            },
        )))
    })
    .await?;
    let graph = TransitionGraph::new("planner")
        .otherwise(Target::Stay)
        .max_turns(2);
    let workflow = Workflow::new(graph).with_context(Context::from([("seed".into(), json!(2))]));
    let channel = hub.open(workflow, ["planner", "solver"]).await?;
    assert_eq!(channel.run("start", 10).await?.len(), 2);
    assert_eq!(channel.info().await.close_reason.as_deref(), Some("done"));
    Ok(())
}

#[tokio::test]
async fn caller_budget_pauses_but_workflow_cap_closes() -> Result<()> {
    let hub = Hub::new();
    for name in ["a", "b"] {
        hub.register(name, |turn| async move { Ok(Reply::text(turn.speaker)) })
            .await?;
    }
    let invalid = Workflow::new(TransitionGraph::new("a").otherwise(Target::Agent("c".into())));
    assert!(hub.open(invalid, ["a", "b"]).await.is_err());
    let channel = hub
        .open(
            Workflow::new(TransitionGraph::round_robin("a").max_turns(3)),
            ["a", "b"],
        )
        .await?;
    let turns = channel.run("seed", 2).await?;
    assert_eq!(turns.len(), 2);
    assert_eq!(channel.info().await.state, ChannelState::Active);
    channel.step(None).await?;
    assert_eq!(
        channel.info().await.close_reason.as_deref(),
        Some("max_turns")
    );
    Ok(())
}
