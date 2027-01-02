//! Local typed example. The comparison script supplies recorded model answers on stdin.
use ag2_core::{Agent, AgentSpec, Error, Output};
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

#[derive(JsonSchema, Serialize, Deserialize)]
struct EmbeddedReview {
    /// Is it valid?
    data: bool,
}

async fn ask<T: Output + Serialize>(fixture: Value) -> Result<Value, Error> {
    run(fixture, |model| {
        Agent::new("desk", model)
            .prompt("Classify.")
            .response_schema::<T>()
    })
    .await
}

async fn run<T: Output + Serialize>(
    fixture: Value,
    build: impl FnOnce(OpenAIDecisionsConfig) -> Agent<T, OpenAIDecisionsConfig>,
) -> Result<Value, Error> {
    let mock = Server::json(fixture).await;
    let model = OpenAIDecisionsConfig::default()
        .http_client(Server::client())
        .base_url(format!("{}/v1", mock.url))
        .api_key("local")
        .safety_identifier("opaque")
        .boolean_threshold(0.7);
    let agent = build(model);
    let reply = agent.ask("Refund").await?;
    let request = mock.finish().await;
    assert!(request.headers.starts_with("POST /v1/decisions "));
    Ok(
        json!({"request":request.body,"value":reply.content,"answers":reply.metadata["answers"],
        "usage":reply.usage_report.total}),
    )
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let ([predicate, choice, score, report, review, scalar], spec): ([Value; 6], AgentSpec) =
        serde_json::from_reader(std::io::stdin())?;
    let mut imported = run(scalar, |model| spec.to_agent(model, []).unwrap()).await?;
    imported["value"] = serde_json::from_str(imported["value"].as_str().unwrap())?;
    let out = [
        ask::<bool>(predicate).await?,
        ask::<Team>(choice).await?,
        ask::<Rank>(score).await?,
        ask::<Report>(report).await?,
        ask::<EmbeddedReview>(review).await?,
        imported,
    ];
    println!("{}", json!(out));
    Ok(())
}
