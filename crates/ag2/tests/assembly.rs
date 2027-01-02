use ag2::{
    froodi::{DefaultScope::Request, registry},
    *,
};
use ag2_testing::{Step, TestConfig};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn empty_and_exact_targets_do_not_add_notes() -> Result<(), Error> {
    let events = [
        Event::request("абвг"),
        Event::response(&ModelResponse::text("12345678")),
    ];
    let pipeline = Assembler::new()
        .policy(ConversationPolicy)
        .policy(SlidingWindowPolicy::new(2).transparent(true))
        .policy(TokenBudgetPolicy::new(3).transparent(true));
    let empty = pipeline.assemble(&[], &[]).await?;
    assert_eq!(empty, Assembly::default());
    assert!(empty.messages()?.is_empty());
    let view = pipeline.assemble(&["system".into()], &events).await?;
    assert_eq!(view.events, events);
    assert_eq!(view.prompts, ["system"]);
    let one = Assembler::new()
        .policy(TokenBudgetPolicy::new(2))
        .assemble(&[], &events)
        .await?;
    assert_eq!(one.events, events[1..]);
    let wide = Assembler::new()
        .policy(TokenBudgetPolicy::new(0))
        .assemble(&[], &events)
        .await?;
    assert_eq!(one, wide);
    assert_eq!(
        TokenBudgetPolicy::new(7)
            .chars_per_token(2)?
            .estimate(&events[0])?,
        2
    );
    assert!(TokenBudgetPolicy::new(7).chars_per_token(0).is_err());
    Ok(())
}

#[test]
fn media_and_each_text_piece_have_separate_costs() -> Result<(), Error> {
    let event = Event::request([
        Input::binary(BinaryType::Document, [7, 8], "application/pdf"),
        Input::url(BinaryType::Video, "https://example.test/clip"),
        Input::file_id("video", None),
        Input::text("abc"),
        Input::text("xyz"),
        Input::data(json!({"x":42})),
    ]);
    assert_eq!(event.estimated_tokens()?, 5002);
    assert_eq!(Event::TextDelta("hidden".into()).estimated_tokens()?, 0);
    assert_eq!(Event::request("a".repeat(9000)).estimated_tokens()?, 2250);
    Ok(())
}

#[tokio::test]
async fn trimming_only_affects_the_model_view_and_obeys_policy_order() -> Result<(), Error> {
    let log = vec![
        Event::request("first"),
        Event::response(&ModelResponse::text("ok")),
        Event::request("second"),
        Event::TextDelta("stream".into()),
    ];
    let copy = log.clone();
    let filter = Assembler::new()
        .policy(ConversationPolicy)
        .policy(SlidingWindowPolicy::new(2));
    let window = Assembler::new()
        .policy(SlidingWindowPolicy::new(2))
        .policy(ConversationPolicy);
    assert_eq!(filter.assemble(&[], &log).await?.events, log[1..3]);
    assert_eq!(window.assemble(&[], &log).await?.events, log[2..3]);
    assert_eq!(log, copy);
    Ok(())
}

fn tool_round() -> Vec<Event> {
    let a = ToolCall::new("one", json!({}));
    let b = ToolCall::new("two", json!({}));
    let reply = Event::response(&ModelResponse::calls(vec![a.clone(), b.clone()]));
    let Event::ModelResponse(v) = &reply else {
        unreachable!()
    };
    let raw = &v["tool_calls"]["calls"];
    let left = Event::result(&a, json!("left"));
    let right = Event::result(&b, json!("right"));
    vec![
        Event::request("begin"),
        reply.clone(),
        Event::ToolCalls(v["tool_calls"].clone()),
        Event::ToolCall(raw[0].clone()),
        Event::ToolCall(raw[1].clone()),
        right.clone(),
        left.clone(),
        Event::results(&[left, right]),
    ]
}

#[tokio::test]
async fn every_cut_of_an_active_round_keeps_calls_and_results_in_model_order() -> Result<(), Error>
{
    let round = tool_round();
    let original = Event::messages(&round)?;
    for cutoff in 0..round.len() {
        let view = Assembler::new()
            .policy(SlidingWindowPolicy::new(cutoff))
            .assemble(&[], &round)
            .await?;
        assert_eq!(view.events, round[1..]);
        assert_eq!(view.messages()?, original[1..]);
    }
    let mut previous = round.clone();
    previous.push(Event::response(&ModelResponse::text("answer")));
    previous.push(Event::request("follow up"));
    for n in 2..previous.len() - 1 {
        let view = Assembler::new()
            .policy(SlidingWindowPolicy::new(n))
            .assemble(&[], &previous)
            .await?;
        assert_eq!(view.events, previous[round.len()..]);
    }
    Ok(())
}

#[tokio::test]
async fn separate_local_and_client_batches_stay_together_with_service_input() -> Result<(), Error> {
    let mut events = tool_round();
    events.pop();
    let left = events.pop().unwrap();
    let right = events.pop().unwrap();
    events.push(Event::results(&[left]));
    events.push(Event::results(&[right]));
    let mut drain = Event::request("reminder");
    if let Event::ModelRequest(v) = &mut drain {
        v["__event__"] = json!("ag2.events.input_events.DrainedModelRequest");
        v["starts_turn"] = json!(false);
    }
    events.push(drain.clone());
    let view = Assembler::new()
        .policy(SlidingWindowPolicy::new(1))
        .assemble(&[], &events)
        .await?;
    assert_eq!(view.events, events[1..]);
    assert_eq!(
        view.messages()?
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["", "left", "right", "reminder"]
    );
    let tokens = Assembler::new()
        .policy(TokenBudgetPolicy::new(0))
        .assemble(&[], &events)
        .await?;
    assert_eq!(tokens.events, [drain]);
    let model = TestConfig::new(["done"]);
    let chat = Agent::new("desk", model.clone())
        .policy(SlidingWindowPolicy::new(1))
        .conversation()?;
    chat.resume(events).await?;
    assert_eq!(model.requests()[0].messages, view.messages()?);
    Ok(())
}

struct Append(&'static str);
#[async_trait]
impl AssemblyPolicy for Append {
    fn name(&self) -> &str {
        self.0
    }
    async fn apply(&self, view: &mut Assembly, ctx: &AssemblyContext<'_>) -> Result<(), Error> {
        assert_eq!(ctx.agent, Some("demo"));
        assert!(ctx.conversation_id.is_some());
        view.prompts
            .push(format!("{}/{}", self.0, ctx.get::<u32>().await?));
        Ok(())
    }
}
#[tool]
fn lookup() -> String {
    "value".into()
}

#[tokio::test]
async fn every_call_rebuilds_instructions_in_order_with_the_request_scope() -> Result<(), Error> {
    let app = Container::new(registry! {provide(Request,||Ok(42u32))});
    let config = TestConfig::new([
        Step::from(ToolCall::new("lookup", json!({}))),
        "ok".into(),
        "more".into(),
    ]);
    let pipeline = Assembler::new()
        .policy(SlidingWindowPolicy::new(1))
        .policy(Append("working_memory"));
    assert_eq!(pipeline.validate_order().len(), 1);
    let agent = Agent::new("demo", config.clone())
        .container(app.clone())
        .prompt("base")
        .assembler(pipeline)
        .tool(lookup);
    let chat = agent
        .conversation()?
        .options(RunOptions::new().policy(Append("chat")));
    let req = RunOptions::new()
        .policy(Append("turn"))
        .plugin(Plugin::new("extra", |_| async {
            Ok(Some(PluginSession::new().policy(Append("plugin"))))
        }));
    chat.run("start").options(req)?.result().await?;
    let history = chat.history().await?;
    chat.ask("again").await?;
    let requests = config.requests();
    for req in &requests[..2] {
        assert_eq!(
            req.messages[0],
            Message::new(
                Role::System,
                "base\nworking_memory/42\nchat/42\nturn/42\nplugin/42"
            )
        );
    }
    assert_eq!(requests[1].messages.len(), 3);
    assert_eq!(requests[1].messages[2].content, "value");
    assert_eq!(
        requests[2].messages,
        [
            Message::new(Role::System, "base\nworking_memory/42\nchat/42"),
            Message::new(Role::User, "again")
        ]
    );
    let after = chat.history().await?;
    assert_eq!(after[..history.len()], history);
    assert_eq!(after.len(), 9);
    assert!(!serde_json::to_string(&after)?.contains("working_memory"));
    chat.close().await;
    app.close().await;
    Ok(())
}

struct Orphan;
#[async_trait]
impl AssemblyPolicy for Orphan {
    fn name(&self) -> &str {
        "orphan"
    }
    async fn apply(&self, view: &mut Assembly, _: &AssemblyContext<'_>) -> Result<(), Error> {
        view.events
            .retain(|e| !matches!(e, Event::ModelResponse(_)));
        Ok(())
    }
}
#[tokio::test]
async fn a_broken_transform_cannot_send_orphan_results_or_change_recovery() -> Result<(), Error> {
    let history = Arc::new(MemoryHistory::default());
    let config = TestConfig::new(["recovered"]);
    let chat = Agent::new("demo", config.clone())
        .history(history.clone())
        .conversation()?;
    let before = tool_round();
    history.append(chat.id(), &before).await?;
    let result = chat
        .recover_run()
        .options(RunOptions::new().policy(Orphan))?
        .result()
        .await;
    assert!(matches!(result, Err(Error::Config(_))));
    assert_eq!(chat.history().await?, before);
    assert!(config.requests().is_empty());
    assert_eq!(chat.recover().await?.body, "recovered");
    assert_eq!(config.requests()[0].messages, Event::messages(&before)?);
    Ok(())
}
#[tokio::test]
async fn multipart_size_is_used_by_both_window_and_compaction() -> Result<(), Error> {
    let mut annotated = Input::text("12345678");
    annotated
        .metadata
        .insert("source".into(), json!("provider"));
    let event = Event::response(&ModelResponse::from_parts([
        annotated.clone(),
        Input::text("abcdefgh"),
    ]));
    assert_eq!(
        Event::response(&ModelResponse::from_parts([annotated])).estimated_tokens()?,
        2
    );
    assert_eq!(event.estimated_tokens()?, 4);
    let list = [Event::request("1234"), event.clone()];
    let cut = Assembler::new()
        .policy(TokenBudgetPolicy::new(4))
        .assemble(&[], &list)
        .await?;
    assert_eq!(cut.events, vec![event]);
    assert!(CompactTrigger::tokens(4).exceeded(&list)?);
    let mixed = Event::response(&ModelResponse::from_parts([
        Input::image_url("https://cdn.example/image.png"),
        Input::data(json!({"ok":true})),
        Input::video(vec![1], "video/mp4"),
    ]));
    assert_eq!(
        mixed.estimated_tokens()?,
        2000 + Event::request(Input::data(json!({"ok":true}))).estimated_tokens()?
    );
    Ok(())
}
