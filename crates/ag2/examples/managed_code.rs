//! Offline example. The local fixture supplies a hosted shell result.
//! No commands run on this machine and no external API key is needed.
#[path = "../tests/support/http.rs"]
#[allow(dead_code)]
mod http;
use ag2::{
    Agent, Error, Provider,
    config::{OpenAIResponsesConfig, containers::*},
};
use serde_json::{Value, json};

async fn work(provider: OpenAIResponsesConfig, container: &Container) -> Result<Value, Error> {
    let model = provider.builtin(container.shell()?)?;
    let reply = Agent::new("desk", model).ask("Report the greeting").await?;
    let result = &reply.builtin_results[0];
    Ok(json!({"name":result.name,"arguments":result.arguments,
        "parts":result.result.parts.iter().filter_map(|i|i.as_text()).collect::<Vec<_>>(),
        "metadata":result.result.metadata,"body":reply.body}))
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let shell = json!({"id":"sh_1","type":"shell_call","call_id":"c","status":"completed","action":{"commands":["echo hi"]}});
    let output = json!({"id":"out_1","type":"shell_call_output","call_id":"c","status":"completed",
        "output":[{"stdout":"hi\n","stderr":"","outcome":{"type":"exit","exit_code":0}}]});
    let server = http::Server::new([
        http::Reply::json(
            json!({"id":"cntr_1","object":"container","status":"active","name":"workspace"}),
        ),
        http::Reply::json(json!({"status":"completed","output":[shell,output,
            {"type":"message","content":[{"type":"output_text","text":"hi"}]}]})),
        http::Reply::bytes("text/plain", []).status("204 No Content"),
    ])
    .await;
    let provider = OpenAIResponsesConfig::new("example")
        .http_client(reqwest::Client::builder().no_proxy().build().unwrap())
        .base_url(&server.url)
        .api_key("local");
    let mut owned = provider
        .containers()
        .create(CreateContainer {
            memory_limit: Some(MemoryLimit::Gb4),
            expires_after: Some(ExpiresAfter { minutes: 20 }),
            ..CreateContainer::new("workspace")
        })
        .await?;
    let result = work(provider, &owned).await;
    owned.release().await?;
    let answer = result?;
    let requests = server.finish().await;
    requests[0].check("POST /containers ");
    requests[2].check("DELETE /containers/cntr_1 ");
    println!(
        "{}",
        json!({"create":requests[0].json(),"tools":requests[1].json()["tools"],
        "items":[shell,output],"answer":answer})
    );
    Ok(())
}
