//! Local typed example. The comparison script supplies recorded model answers on stdin.
use ag2_core::{Agent, Error, Output};
use ag2_http::testing::Server;
use ag2_openai::OpenAIDecisionsConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Team {
    /// Handles payments.
    Billing,
    /// Repairs devices.
    Support,
}
fn levels(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"integer","oneOf":[
        {"const":0,"title":"LOW"},
        {"const":1,"title":"NEEDS_HELP"},
        {"const":2,"title":"URGENT","description":"No workaround."}
    ]})
}
#[derive(JsonSchema, Serialize, Deserialize)]
#[serde(transparent)]
struct Rank(#[schemars(schema_with = "levels")] u8);

#[derive(JsonSchema, Serialize, Deserialize)]
struct Report {
    /// How urgent?
    rank: Rank,
    /// Which team?
    team: Team,
    /// Waiting?
    waiting: bool,
}

async fn ask<T: Output + Serialize>(fixture: Value) -> Result<Value, Error> {
    let mock = Server::json(fixture).await;
    let model = OpenAIDecisionsConfig::default()
        .http_client(Server::client())
        .base_url(format!("{}/v1", mock.url))
        .api_key("local")
        .safety_identifier("opaque")
        .boolean_threshold(0.7);
    let agent = Agent::new("desk", model).prompt("Classify.");
    let reply = agent.ask_as::<T>("Refund").await?;
    let request = mock.finish().await;
    assert!(request.headers.starts_with("POST /v1/decisions "));
    Ok(
        json!({"request":request.body,"value":reply.content,"answers":reply.metadata["answers"],
        "usage":reply.usage_report.total}),
    )
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let [predicate, choice, score, report]: [Value; 4] = serde_json::from_reader(std::io::stdin())?;
    let out = [
        ask::<bool>(predicate).await?,
        ask::<Team>(choice).await?,
        ask::<Rank>(score).await?,
        ask::<Report>(report).await?,
    ];
    println!("{}", json!(out));
    Ok(())
}
