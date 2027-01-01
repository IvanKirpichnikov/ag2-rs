use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ag2_network::*;
use serde_json::json;
use tokio::sync::Notify;

async fn passive(names: &[&str]) -> Result<Hub> {
    let hub = Hub::new();
    for &name in names {
        hub.register_passive(name).await?;
    }
    Ok(hub)
}

#[tokio::test]
async fn consulting_invitation_acceptance_and_single_reply() -> Result<()> {
    let hub = passive(&["client", "third"]).await?;
    hub.register("expert", |turn| async move {
        assert_eq!(turn.speaker, "expert");
        assert_eq!(turn.history.last().unwrap().event.body(), Some("question"));
        Ok(Reply::text(format!("answer to {}", turn.input)))
    })
    .await?;
    let channel: Channel<Consulting> = hub.invite(Consulting, ["client", "expert"]).await?;
    assert_eq!(channel.info().await.state, ChannelState::Pending);
    assert!(matches!(
        channel.send("client", "too soon").await,
        Err(NetworkError::Inactive(ChannelState::Pending))
    ));
    assert!(channel.accept("client").await.is_err());
    channel.accept("expert").await?;
    assert_eq!(channel.expected().await.as_deref(), Some("client"));
    assert!(channel.accept("expert").await.is_err());
    assert!(matches!(
        channel.send("expert", "wrong").await,
        Err(NetworkError::OutOfTurn { .. })
    ));
    assert!(channel.history("third", 0).await.is_err());
    assert!(channel.send("third", "wrong").await.is_err());
    assert!(
        channel
            .dynamic()
            .post("expert", Event::Closed("forged".into()), Address::default())
            .await
            .is_err()
    );
    channel
        .custom(
            "client",
            "example.info",
            json!({"code":1}),
            Address::default(),
        )
        .await?;
    assert_eq!(channel.ask("question").await?, "answer to question");
    assert_eq!(
        channel.info().await.close_reason.as_deref(),
        Some("consulting_complete")
    );
    assert_eq!(channel.state().await.turn_count, 2);
    assert!(channel.send("client", "again").await.is_err());
    let log = channel.read_wal(0).await;
    assert_eq!(log.len(), 7);
    assert_eq!(log[5].address.causation_id, Some(log[4].envelope_id));
    assert_eq!(log[5].depth, 1);
    assert!(matches!(&log[6].event, Event::Closed(_)));
    Ok(())
}

#[tokio::test]
async fn invitation_rejection_is_terminal_and_validates_participants() -> Result<()> {
    let hub = passive(&["a", "b", "c"]).await?;
    assert!(hub.open(Discussion, ["a", "a"]).await.is_err());
    assert!(
        hub.open(ConversationProtocol, ["a", "b", "c"])
            .await
            .is_err()
    );
    assert!(hub.open(Discussion, ["a", "missing"]).await.is_err());
    let ch = hub.invite(Discussion, ["a", "b", "c"]).await?;
    ch.accept("b").await?;
    ch.reject("c", "busy").await?;
    let info = ch.info().await;
    assert_eq!(info.rejected_by.as_deref(), Some("c"));
    assert_eq!(info.state, ChannelState::Closed);
    assert_eq!(info.close_reason.as_deref(), Some("busy"));
    assert_eq!(hub.channels().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn conversation_supports_delivery_disconnect_and_explicit_close() -> Result<()> {
    let hub = passive(&["a"]).await?;
    hub.register("b", |turn| async move {
        Ok(Reply::text(turn.input.to_uppercase()))
    })
    .await?;
    let ch = hub.open(ConversationProtocol, ["a", "b"]).await?;
    assert_eq!(ch.exchange("a", "hi").await?, "HI");
    ch.send("b", "anything else?").await?;
    ch.send("b", "still here").await?;
    let mut inbox = hub.subscribe("a").await?;
    let sent = ch.send("b", "ping").await?;
    assert_eq!(inbox.recv().await.unwrap(), sent);
    hub.disconnect("a").await?;
    assert!(inbox.recv().await.is_err());
    assert!(matches!(
        ch.send("a", "offline").await,
        Err(NetworkError::Disconnected(_))
    ));
    let missed = ch.send("b", "offline delivery").await?;
    hub.reconnect("a").await?;
    assert_eq!(ch.history("a", sent.sequence + 1).await?, [missed]);
    ch.close("done").await?;
    assert_eq!(ch.info().await.state, ChannelState::Closed);
    Ok(())
}

#[tokio::test]
async fn discussion_filters_private_events_and_rejects_bad_addresses() -> Result<()> {
    let hub = passive(&["a", "b", "c", "d"]).await?;
    let ch = hub.open(Discussion, ["a", "b", "c"]).await?;
    let mut b = hub.subscribe("b").await?;
    let mut c = hub.subscribe("c").await?;
    let private = ch
        .custom("c", "progress", json!({"percent":50}), Address::to("b"))
        .await?;
    assert_eq!(b.recv().await.unwrap(), private);
    assert!(c.try_recv().is_err());
    assert!(ch.history("a", private.sequence).await?.is_empty());
    assert!(
        ch.send_to("a", "bad", Address::reply_to(private.envelope_id))
            .await
            .is_err()
    );
    assert!(ch.send_to("a", "bad", Address::to("d")).await.is_err());
    assert!(
        ch.send_to("a", "hidden from b", Address::to("c"))
            .await
            .is_err()
    );
    assert!(ch.send("b", "early").await.is_err());
    for name in ["a", "b", "c"] {
        ch.send(name, name).await?;
    }
    assert_eq!(ch.state().await.turn_count, 3);
    assert_eq!(ch.expected().await.as_deref(), Some("a"));
    let runtime = hub.channel(ch.id()).await?;
    assert!(runtime.typed::<Consulting>().await.is_err());
    assert_eq!(
        runtime.typed::<Discussion>().await?.state().await,
        ch.state().await
    );
    Ok(())
}

#[tokio::test]
async fn registry_enforces_capabilities_rules_and_limits() -> Result<()> {
    let hub = passive(&["a", "b"]).await?;
    let mut profile = Profile::new("editor");
    profile.capabilities.insert("review".into());
    profile.rule.inbound_from = Some(BTreeSet::from(["a".into()]));
    hub.register_with(profile, |turn| async move { Ok(Reply::text(turn.input)) })
        .await?;
    assert_eq!(hub.agents(Some("review")).await[0].name, "editor");
    assert!(hub.register_passive("editor").await.is_err());
    assert!(hub.open(Consulting, ["b", "editor"]).await.is_err());
    hub.set_rule(
        "a",
        Rule {
            max_channels: Some(1),
            ..Rule::default()
        },
    )
    .await?;
    let ch = hub.open(Discussion, ["a", "b", "editor"]).await?;
    assert!(hub.open(Discussion, ["a", "b"]).await.is_err());
    ch.send("a", "start").await?;
    assert!(matches!(
        ch.send("b", "blocked broadcast").await,
        Err(NetworkError::Denied(_))
    ));
    hub.set_rule(
        "editor",
        Rule {
            delegation_depth: Some(0),
            ..Rule::default()
        },
    )
    .await?;
    let sent = ch.send("b", "allowed").await?;
    assert!(matches!(
        ch.send_to("editor", "deep", Address::reply_to(sent.envelope_id))
            .await,
        Err(NetworkError::Denied(_))
    ));
    ch.close("release limit").await?;
    hub.open(Consulting, ["a", "editor"]).await?;
    Ok(())
}

#[tokio::test]
async fn same_channel_concurrency_never_commits_two_first_turns() -> Result<()> {
    let hub = passive(&["a", "b"]).await?;
    let ch = hub.open(Consulting, ["a", "b"]).await?;
    let (a, b) = tokio::join!(ch.send("a", "left"), ch.send("a", "right"));
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(ch.state().await.turn_count, 1);
    let convo = hub.open(ConversationProtocol, ["a", "b"]).await?;
    let mut writes = tokio::task::JoinSet::new();
    for n in 0..50 {
        let c = convo.clone();
        writes.spawn(async move { c.send("a", n.to_string()).await });
    }
    while let Some(write) = writes.join_next().await {
        write??;
    }
    let log = convo.read_wal(0).await;
    assert_eq!(log.len(), 53);
    assert!(log.iter().enumerate().all(|(i, e)| i == e.sequence));
    Ok(())
}

#[tokio::test]
async fn slow_handler_does_not_hold_a_lock_or_post_after_reconnection() -> Result<()> {
    let hub = passive(&["a"]).await?;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let signals = (started.clone(), release.clone());
    hub.register("b", move |_| {
        let (start, go) = signals.clone();
        async move {
            start.notify_one();
            go.notified().await;
            Ok(Reply::text("stale"))
        }
    })
    .await?;
    let ch = hub.open(Consulting, ["a", "b"]).await?;
    let pending = ch.clone();
    let task = tokio::spawn(async move { pending.ask("hello").await });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let duplicate = tokio::time::timeout(Duration::from_secs(2), ch.step(None)).await;
    assert!(matches!(duplicate, Ok(Err(NetworkError::Conflict))));
    hub.disconnect("b").await?;
    hub.reconnect("b").await?;
    let other = hub.open(ConversationProtocol, ["a", "b"]).await?;
    other.send("a", "available").await?;
    release.notify_one();
    assert!(matches!(task.await?, Err(NetworkError::Conflict)));
    assert_eq!(ch.state().await.turn_count, 1);
    ch.send("b", "fresh").await?;
    Ok(())
}

#[tokio::test]
async fn expires_idle_channels_and_releases_capacity() -> Result<()> {
    let hub = passive(&["a", "b"]).await?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let options = ChannelOptions {
        expires_at: Some(millis + 100),
        ..ChannelOptions::default()
    };
    let ch = hub
        .open_with(ConversationProtocol, ["a", "b"], options)
        .await?;
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(hub.expire_due().await?, 1);
    assert_eq!(hub.expire_due().await?, 0);
    assert_eq!(ch.info().await.state, ChannelState::Expired);
    assert!(ch.send("a", "late").await.is_err());
    Ok(())
}
