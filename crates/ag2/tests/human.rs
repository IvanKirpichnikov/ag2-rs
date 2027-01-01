use ag2::{
    Agent, Context, Error, HumanInbox, HumanInputError as H, HumanInputHandler, HumanQuestion,
    PendingInput, RegisteredTool, RunOptions, ToolCall, tool,
};
use ag2_testing::{Step, TestConfig};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::time::{Duration, timeout};

async fn next(inbox: &mut HumanInbox) -> PendingInput {
    timeout(Duration::from_secs(3), inbox.recv())
        .await
        .unwrap()
        .unwrap()
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Shipping {
    city: String,
    boxes: u8,
}

#[tool]
async fn request_details(ctx: Context) -> Result<String, Error> {
    let name = ctx.input("Name?").await?;
    let speed = ctx
        .ask(HumanQuestion::choice("Delivery?", ["normal", "fast"])?)
        .await?;
    let details = ctx
        .ask(
            HumanQuestion::<Shipping>::new("Destination?")
                .validate(|v| v.boxes > 0 && !v.city.trim().is_empty())
                .timeout(Duration::from_secs(30)),
        )
        .await?;
    Ok(format!("{name}/{speed}/{}/{}", details.city, details.boxes))
}

#[tool]
async fn ask_text(ctx: Context) -> Result<String, H> {
    ctx.input("Contact?").await
}
fn model(name: &str) -> TestConfig {
    TestConfig::new([
        Step::from(ToolCall::new(name, json!({}))),
        Step::from("done"),
    ])
}

#[tokio::test]
async fn client_receives_schema_and_can_correct_rejected_answers_without_repeating_the_tool() {
    let (handler, mut inbox) = HumanInputHandler::channel(2).unwrap();
    let script = model("request_details");
    let chat = Agent::new("desk", script.clone())
        .human_input(handler)
        .tool(request_details)
        .conversation_with_id("shipping")
        .unwrap();
    let mut run = chat.run("go");
    run.start();
    let text = next(&mut inbox).await;
    let question = text.request();
    assert_eq!(question.content, "Name?");
    assert_eq!(question.schema["type"], "string");
    assert_eq!(question.conversation_id, "shipping");
    assert!(question.tool_call_id.is_some());
    assert_eq!(
        text.answer("shipping", &question.id, true),
        Err(H::InvalidAnswer)
    );
    text.answer("shipping", &question.id, "Ada").unwrap();
    assert_eq!(
        text.answer("shipping", &question.id, "Bob"),
        Err(H::Expired)
    );
    let choice = next(&mut inbox).await;
    let request = choice.request();
    assert_eq!(request.schema["enum"], json!(["normal", "fast"]));
    assert_ne!(question.id, request.id);
    assert_eq!(question.tool_call_id, request.tool_call_id);
    assert_eq!(
        choice.answer("shipping", &question.id, "normal"),
        Err(H::Mismatched)
    );
    assert_eq!(
        choice.answer("shipping", &request.id, "slow"),
        Err(H::InvalidAnswer)
    );
    choice.answer("shipping", &request.id, "fast").unwrap();
    let form = next(&mut inbox).await;
    let info = serde_json::to_value(form.request()).unwrap();
    assert_eq!(info["schema"]["properties"]["boxes"]["type"], "integer");
    assert_eq!(info["timeout"], 30.0);
    let id = &form.request().id;
    for invalid in [
        json!({"city":"London"}),
        json!({"city":"London","boxes":"3"}),
        json!({"city":"London","boxes":0}),
        json!({"city":"London","boxes":3,"private":true}),
    ] {
        assert_eq!(form.answer("shipping", id, invalid), Err(H::InvalidAnswer));
        assert!(form.is_pending());
    }
    form.answer("shipping", id, json!({"city":"London","boxes":3}))
        .unwrap();
    let reply = run.result().await.unwrap();
    assert_eq!(reply.content, "done");
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages.last().unwrap().content,
        "Ada/fast/London/3"
    );
    let history = serde_json::to_string(&reply.history().await.unwrap()).unwrap();
    assert!(!history.contains("Destination?") && !history.contains(id));
}

#[tokio::test]
async fn two_conversations_share_transport_but_reject_crossed_or_duplicate_answers() {
    let (handler, mut inbox) = HumanInputHandler::channel(2).unwrap();
    let agent = Agent::new("desk", model("ask_text"))
        .human_input(handler)
        .tool(ask_text);
    let mut a = agent.conversation_with_id("a").unwrap().run("first");
    let mut b = agent.conversation_with_id("b").unwrap().run("second");
    a.start();
    b.start();
    let left = next(&mut inbox).await;
    let right = next(&mut inbox).await;
    let l = left.request();
    let r = right.request();
    assert_ne!(l.conversation_id, r.conversation_id);
    assert_ne!(l.id, r.id);
    assert_eq!(
        left.answer(&r.conversation_id, &l.id, "other"),
        Err(H::Mismatched)
    );
    assert_eq!(right.decline(&r.conversation_id, &l.id), Err(H::Mismatched));
    right
        .answer(
            &r.conversation_id,
            &r.id,
            format!("ok-{}", r.conversation_id),
        )
        .unwrap();
    let second = left.clone();
    left.answer(
        &l.conversation_id,
        &l.id,
        format!("ok-{}", l.conversation_id),
    )
    .unwrap();
    assert_eq!(second.decline(&l.conversation_id, &l.id), Err(H::Expired));
    for (run, id, other) in [(a, "a", "b"), (b, "b", "a")] {
        let reply = run.result().await.unwrap();
        let data = serde_json::to_string(&reply.history().await.unwrap()).unwrap();
        assert!(data.contains(&format!("ok-{id}")));
        assert!(!data.contains(&format!("ok-{other}")));
    }
}

#[tokio::test]
async fn absence_and_decline_are_not_model_retries_even_with_nested_tool_errors() {
    let config = model("request_details");
    let agent = Agent::new("desk", config.clone()).tool(request_details);
    assert!(matches!(
        agent.ask("go").await,
        Err(Error::HumanInput(H::NoHandler))
    ));
    assert_eq!(config.requests().len(), 1);
    let (handler, mut inbox) = HumanInputHandler::channel(1).unwrap();
    let mut run = agent
        .run("decline")
        .unwrap()
        .options(RunOptions::new().human_input(handler))
        .unwrap();
    run.start();
    let p = next(&mut inbox).await;
    p.decline(&p.request().conversation_id, &p.request().id)
        .unwrap();
    assert!(matches!(
        run.result().await,
        Err(Error::HumanInput(H::Declined))
    ));
    assert_eq!(config.requests().len(), 2);
}

#[tokio::test]
async fn cancellation_withdraws_the_capability_and_rejects_late_answers() {
    let (handler, mut inbox) = HumanInputHandler::channel(1).unwrap();
    let script = model("ask_text");
    let agent = Agent::new("desk", script.clone())
        .human_input(handler)
        .tool(ask_text);
    let mut run = agent.run("one").unwrap();
    run.start();
    let pending = next(&mut inbox).await;
    run.cancel().await.unwrap();
    let req = pending.request();
    assert!(!pending.is_pending());
    assert_eq!(
        pending.answer(&req.conversation_id, &req.id, "late"),
        Err(H::Expired)
    );
    assert_eq!(script.requests().len(), 1);
}

#[tokio::test]
async fn direct_requests_use_no_model_and_expire_on_close() {
    let (handler, mut inbox) = HumanInputHandler::channel(1).unwrap();
    let script = TestConfig::default();
    let chat = Agent::new("desk", script.clone())
        .human_input(handler)
        .conversation()
        .unwrap();
    let client = chat.human();
    let waiter = tokio::spawn(async move { client.input("Color?").await });
    let pending = next(&mut inbox).await;
    assert!(pending.request().tool_call_id.is_none());
    chat.close().await;
    assert_eq!(waiter.await.unwrap(), Err(H::Expired));
    assert!(!pending.is_pending());
    assert_eq!(chat.human().input("again").await, Err(H::Expired));
    assert!(script.requests().is_empty());
}

#[tokio::test]
async fn timeout_covers_inline_callbacks_and_a_busy_dispatch_queue() {
    let handler = HumanInputHandler::new(|_| async { std::future::pending().await });
    let chat = Agent::new("desk", TestConfig::default())
        .human_input(handler)
        .conversation()
        .unwrap();
    let timed = || HumanQuestion::text("answer?").timeout(Duration::from_millis(10));
    assert_eq!(chat.human().ask(timed()).await, Err(H::Timeout));
    let (handler, mut inbox) = HumanInputHandler::channel(1).unwrap();
    let chat = chat.options(RunOptions::new().human_input(handler));
    assert_eq!(chat.human().ask(timed()).await, Err(H::Timeout));
    assert_eq!(chat.human().ask(timed()).await, Err(H::Timeout));
    let client = chat.human();
    let waiter = tokio::spawn(async move { client.input("live").await });
    let p = next(&mut inbox).await;
    assert_eq!(p.request().content, "live");
    p.answer(chat.id(), &p.request().id, "ok").unwrap();
    assert_eq!(waiter.await.unwrap().unwrap(), "ok");
}

#[tokio::test]
async fn invalid_inline_answer_and_closed_channels_stop_with_a_typed_error() {
    let invalid = HumanInputHandler::new(|_| async { Ok(json!({"secret":"not text"})) });
    let config = model("ask_text");
    let agent = Agent::new("desk", config.clone())
        .human_input(invalid)
        .tool(ask_text);
    assert!(matches!(
        agent.ask("go").await,
        Err(Error::HumanInput(H::InvalidAnswer))
    ));
    let (handler, inbox) = HumanInputHandler::channel(1).unwrap();
    drop(inbox);
    assert!(matches!(
        agent.human_input(handler).ask("next").await,
        Err(Error::HumanInput(H::Closed))
    ));
    assert_eq!(config.requests().len(), 2);
    assert!(HumanInputHandler::channel(0).is_err());
    assert!(HumanQuestion::choice("select", ["a", "a"]).is_err());
    assert!(HumanQuestion::choice("select", [" "]).is_err());
}

#[tokio::test]
async fn human_answers_do_not_grant_tool_approval() {
    let (handler, mut inbox) = HumanInputHandler::channel(1).unwrap();
    let chat = Agent::new("desk", model("ask_text"))
        .tool(RegisteredTool::new(ask_text).approval_required())
        .human_input(handler)
        .conversation()
        .unwrap();
    let Err(Error::ApprovalRequired(approval)) = chat.ask("go").await else {
        panic!()
    };
    let mut run = chat.approve_run(*approval.clone(), true);
    run.start();
    let p = next(&mut inbox).await;
    assert_eq!(p.answer(chat.id(), &approval.id, "yes"), Err(H::Mismatched));
    p.answer(chat.id(), &p.request().id, "contact").unwrap();
    assert_eq!(run.result().await.unwrap().content, "done");
}

#[tokio::test]
async fn an_agent_can_ask_for_a_choice_before_calling_the_model() {
    let script = TestConfig::new(["done"]);
    let handler = HumanInputHandler::new(|request| async move {
        assert_eq!(request.content, "Language?");
        assert!(request.tool_call_id.is_none());
        Ok(json!("en"))
    });
    let agent = Agent::new("desk", script.clone())
        .human_input(handler)
        .dynamic_prompt(&[], |ctx| async move {
            let lang = ctx
                .human
                .ask(HumanQuestion::choice("Language?", ["fr", "en"])?)
                .await?;
            Ok(format!("Answer in {lang}"))
        });
    agent.ask("start").await.unwrap();
    assert_eq!(script.requests()[0].messages[0].content, "Answer in en");
}
