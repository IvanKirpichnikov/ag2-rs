//! Compare a prompted default, a one-turn parser and native JSON.
use ag2::{Agent, PromptedSchema, ResponseSchema, Role};
use ag2_testing::TestConfig;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = TestConfig::new([r#"{"data":1}"#, "items=2", r#"{"data":3}"#, r#"{"data":4}"#]);
    let agent = Agent::new("desk", model.clone()).response(PromptedSchema::<u32>::new());
    let first = agent.ask("first").await?;
    let parser = ResponseSchema::<String>::new().map(|text| {
        text.strip_prefix("items=")
            .and_then(|value| value.parse::<u32>().ok())
            .ok_or(())
    });
    let second = first.ask_with("second", parser).await?;
    let third = second.ask_as::<u32>("third").await?;
    let fourth = third.ask("fourth").await?;
    let requests = model.requests();
    assert!(requests[0].response_schema.is_none());
    assert_eq!(requests[0].messages[0].role, Role::System);
    assert!(requests[1].response_schema.is_none());
    assert_eq!(requests[1].messages[0].role, Role::User);
    assert!(requests[2].response_schema.is_some());
    assert_eq!(requests[3].messages[0], requests[0].messages[0]);
    println!(
        "{}",
        json!({"values":[first.content,second.content,third.content,fourth.content],
        "raw":[first.body,second.body,third.body,fourth.body]})
    );
    Ok(())
}
