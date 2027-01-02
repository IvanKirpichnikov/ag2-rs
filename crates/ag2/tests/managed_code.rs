#![cfg(feature = "openai")]
#[path = "support/http.rs"]
#[allow(dead_code)]
mod http;
use ag2::{
    builtin::*,
    config::{containers::*, *},
    *,
};
use http::{Reply, Server};
use serde_json::{Value, json};

fn local() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}
fn model(s: &Server) -> OpenAIResponsesConfig {
    OpenAIResponsesConfig::new("example")
        .http_client(local())
        .base_url(&s.url)
        .api_key("private-api-key")
}
fn stream(events: Vec<Value>) -> Reply {
    Reply::bytes(
        "text/event-stream",
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>(),
    )
}

fn active() -> Value {
    json!({"id":"cntr_1","status":"active","name":"desk","object":"container",
    "last_active_at":4102444800_u64,"expires_after":{"anchor":"last_active_at","minutes":20}})
}

fn text(s: &str) -> Value {
    json!({"type":"message","content":[{"type":"output_text","text":s}]})
}

#[tokio::test]
async fn create_reuse_and_release_only_owned_resources() -> Result<(), Error> {
    let server=Server::new([
        Reply::json(active()),Reply::json(active()),
        Reply::json(json!({"status":"completed","output":[
            {"type":"code_interpreter_call","id":"ci_1","container_id":"cntr_1","code":"print(6 * 7)","status":"completed",
                "outputs":[{"type":"logs","logs":"42\n"},{"type":"image","url":"https://files.example/plot"}]},
            {"type":"message","content":[{"type":"output_text","text":"report","annotations":[
                {"type":"container_file_citation","container_id":"cntr_1","file_id":"f_1","filename":"report.bin"}]}]}]})),
        Reply::json(json!({"data":[{"id":"f_1","container_id":"cntr_1","path":"/mnt/data/report.bin","bytes":3,"source":"assistant"}],"last_id":"f_1","has_more":true})),
        Reply::json(json!({"data":[{"id":"f_2","container_id":"cntr_1","path":"/mnt/data/notes.txt","bytes":6}],"has_more":false})),
        Reply::bytes("application/octet-stream",[0xff,0x00,0x01]),
        Reply::json(json!({"message":"private-api-key"})).status("503 Service Unavailable"),
        Reply::bytes("text/plain",[]).status("204 No Content")
    ]).await;
    let provider = model(&server).extra_body(json!({"store":false}));
    let manager = provider.containers();
    let mut owned = manager
        .create(CreateContainer {
            expires_after: Some(ExpiresAfter { minutes: 20 }),
            memory_limit: Some(MemoryLimit::Gb4),
            file_ids: vec!["file_1".into()],
            allowed_domains: vec!["docs.rs".into()],
            ..CreateContainer::new("desk")
        })
        .await?;
    assert_eq!(owned.info().expires_at(), Some(4102446000));
    assert!(owned.info().expired_at(4102446000));
    assert!(!owned.info().expired_at(4102445999));
    let borrowed = manager.select(&owned.info().id).await?;
    let provider = provider.builtin(borrowed.code_interpreter()?)?;
    let reply = Agent::new("desk", provider).ask("calculate").await?;
    assert_eq!(reply.body, "report");
    assert_eq!(reply.builtin_results.len(), 1);
    let r = &reply.builtin_results[0];
    assert_eq!(r.arguments, json!({"code":"print(6 * 7)"}));
    assert_eq!(r.result.metadata["container_id"], "cntr_1");
    assert_eq!(
        r.result.parts,
        vec![
            Input::text("42\n"),
            Input::image_url("https://files.example/plot")
        ]
    );
    let history = reply.history().await?;
    assert!(!serde_json::to_string(&history)?.contains("private-api-key"));
    let cited = ContainerFile::citations(&reply.parts)?;
    let listing = borrowed.files().await?;
    assert_eq!(listing.len(), 2);
    assert_eq!(listing[0].id, cited[0].id);
    let mut wrong = cited[0].clone();
    wrong.container_id = "cntr_other".into();
    assert!(matches!(
        borrowed.download(&wrong).await,
        Err(Error::Config(_))
    ));
    assert_eq!(owned.download(&cited[0]).await?.data, [0xff, 0, 1]);
    let error = owned.release().await.unwrap_err();
    assert!(error.to_string().contains("503"));
    assert!(!format!("{error:?}").contains("private-api-key"));
    owned.release().await?;
    owned.release().await?;
    assert!(matches!(owned.shell(), Err(Error::Config(_))));
    let sent = server.finish().await;
    sent[0].check("POST /containers ");
    assert_eq!(
        sent[0].json(),
        json!({"name":"desk","memory_limit":"4g","file_ids":["file_1"],
        "expires_after":{"minutes":20,"anchor":"last_active_at"},
        "network_policy":{"type":"allowlist","allowed_domains":["docs.rs"]}})
    );
    sent[1].check("GET /containers/cntr_1 ");
    sent[2].check("POST /responses ");
    assert_eq!(
        sent[2].json()["tools"],
        json!([{"type":"code_interpreter","container":"cntr_1"}])
    );
    assert_eq!(
        sent[2].json()["include"],
        json!([
            "reasoning.encrypted_content",
            "code_interpreter_call.outputs"
        ])
    );
    sent[3].check("GET /containers/cntr_1/files ");
    sent[4].check("GET /containers/cntr_1/files?after=f_1 ");
    sent[5].check("GET /containers/cntr_1/files/f_1/content ");
    sent[6].check("DELETE /containers/cntr_1 ");
    sent[7].check("DELETE /containers/cntr_1 ");
    assert!(
        sent.iter()
            .all(|r| r.headers.contains("authorization: Bearer private-api-key"))
    );
    Ok(())
}

#[tokio::test]
async fn expired_containers_bad_ids_and_remote_errors_are_safe() -> Result<(), Error> {
    let server=Server::new([
        Reply::json(json!({"id":"stale","created_at":1,"expires_after":{"anchor":"last_active_at","minutes":5}})),
        Reply::json(json!({"id":"expired","status":"expired"})),
        Reply::json(json!({"error":"private-api-key"})).status("410 Gone"),
        Reply::json(json!({"error":"private-api-key"})).status("403 Forbidden"),
        Reply::json(active()),
        Reply::json(json!({"has_more":true,"data":[]}))
    ]).await;
    let provider = model(&server);
    let manager = provider.containers();
    for invalid in ["", "..", "id/other", "id?x", "id%2Fetc"] {
        assert!(manager.select(invalid).await.is_err());
        assert!(
            provider
                .clone()
                .builtin(ShellTool::Container(invalid.into()))
                .is_err()
        );
    }
    assert!(manager.create(CreateContainer::default()).await.is_err());
    assert!(
        manager
            .create(CreateContainer {
                expires_after: Some(ExpiresAfter { minutes: 0 }),
                ..CreateContainer::new("x")
            })
            .await
            .is_err()
    );
    for id in ["stale", "expired", "gone"] {
        let Err(err) = manager.select(id).await else {
            panic!()
        };
        assert!(err.to_string().contains("expired"));
        assert!(!format!("{err:?}").contains("private-api-key"));
    }
    let Err(err) = manager.create(CreateContainer::new("private")).await else {
        panic!()
    };
    assert!(err.to_string().contains("403"));
    assert!(!format!("{err:?}").contains("private-api-key"));
    let selected = manager.select("cntr_1").await?;
    assert!(matches!(selected.files().await, Err(Error::Provider(_))));
    drop(selected);
    let sent = server.finish().await;
    assert!(!sent.iter().any(|r| r.headers.starts_with("DELETE ")));
    Ok(())
}
fn command(id: &str) -> Value {
    json!({"type":"shell_call","id":format!("sh_{id}"),"call_id":id,"action":{"commands":[format!("echo {id}")]},
        "environment":{"type":"container_reference","container_id":"cntr_1"},"status":"completed","created_by":"provider"})
}

fn result(id: &str) -> Value {
    json!({"type":"shell_call_output","id":format!("out_{id}"),"call_id":id,"status":"completed",
        "output":[{"stdout":id,"stderr":"warning","outcome":{"type":"exit","exit_code":0}}]})
}

#[tokio::test]
async fn shell_pairs_by_id_and_only_streams_commands_to_event_subscribers() -> Result<(), Error> {
    let server=Server::new([Reply::json(active()),stream(vec![
        json!({"type":"response.shell_call_command.delta","output_index":0,"command_index":0,"delta":"echo "}),
        json!({"type":"response.output_item.done","item":command("one"),"output_index":0}),
        json!({"type":"response.shell_call_output_content.delta","item_id":"out_two","output_index":2,"command_index":0,"delta":{"stdout":"two"}}),
        json!({"type":"response.completed","response":{"status":"completed","output":[command("one"),command("two"),result("two"),result("one"),text("done")]}})
    ]),stream(vec![json!({"type":"response.completed","response":{"status":"completed","output":[text("again")]}})])]).await;
    let provider = model(&server);
    let selected = provider.containers().select("cntr_1").await?;
    let provider = provider.streaming(true).builtin(selected.shell()?)?;
    let chat = Agent::new("desk", provider).conversation()?;
    let run = chat.run("calculate");
    let mut rx = run.subscribe(32, OverflowPolicy::Wait).await?;
    let reply = run.result().await?;
    let mut stream = Vec::new();
    while let Some(event) = rx.recv().await {
        if event.is_transient() {
            stream.push(event);
        }
    }
    assert!(
        matches!(&stream[0],Event::Observation(o) if matches!(o.as_ref(), Observation::ShellCommandChunk(chunk) if chunk.fields["content"]=="echo "))
    );
    assert!(
        matches!(&stream[1],Event::Observation(o) if matches!(o.as_ref(), Observation::ShellOutputChunk(chunk) if chunk.fields["stdout"]=="two"))
    );
    assert_eq!(stream[2], Event::TextDelta("done".into()));
    assert_eq!(serde_json::from_value::<Vec<Event>>(json!(stream))?, stream);
    assert_eq!(reply.body, "done");
    assert_eq!(reply.builtin_results.len(), 2);
    for (r, id) in reply.builtin_results.iter().zip(["one", "two"]) {
        assert_eq!(
            r.result.parts,
            vec![Input::text(id), Input::text("warning")]
        );
        assert_eq!(r.result.metadata["outputs"][0]["outcome"]["exit_code"], 0);
        assert_eq!(r.arguments["commands"][0], format!("echo {id}"));
    }
    let history = reply.history().await?;
    assert!(!history.iter().any(Event::is_transient));
    assert!(Replay::inspect(&history)?.actions()?.is_empty());
    chat.ask("more").await?;
    let sent = server.finish().await;
    assert_eq!(
        sent[1].json()["tools"],
        json!([{"type":"shell","environment":{"type":"container_reference","container_id":"cntr_1"}}])
    );
    let next = sent[2].json();
    assert_eq!(next["input"][1]["type"], "shell_call");
    assert_eq!(next["input"][4]["type"], "shell_call_output");
    assert_eq!(next["input"][4]["call_id"], "one");
    assert!(!next.to_string().contains("created_by"));
    Ok(())
}

#[tokio::test]
async fn incomplete_shell_has_no_replayed_command_or_local_fallback() -> Result<(), Error> {
    let server = Server::new([
        Reply::json(
            json!({"status":"incomplete","output":[command("unanswered"),text("partial")]}),
        ),
        Reply::json(json!({"status":"completed","output":[text("ok")]})),
        Reply::json(json!({"status":"completed","output":[command("first"),result("wrong")]})),
        Reply::json(json!({"error":{"message":"private-api-key"}})).status("400 Bad Request"),
    ])
    .await;
    let provider = model(&server).builtin(ShellTool::Auto {
        allowed_domains: vec!["docs.rs".into()],
    })?;
    let chat = Agent::new("desk", provider).conversation()?;
    let reply = chat.ask("go").await?;
    assert_eq!(
        reply.builtin_results[0].result.metadata["status"],
        "incomplete"
    );
    chat.ask("continue").await?;
    assert!(matches!(
        chat.ask("broken pair").await,
        Err(Error::Provider(_))
    ));
    let Err(err) = chat.recover().await else {
        panic!()
    };
    assert!(err.to_string().contains("400"));
    assert!(!format!("{err:?}").contains("private-api-key"));
    assert!(!serde_json::to_string(&chat.history().await?)?.contains("private-api-key"));
    let sent = server.finish().await;
    assert_eq!(
        sent[0].json()["tools"][0]["environment"],
        json!({"type":"container_auto","network_policy":{"type":"allowlist","allowed_domains":["docs.rs"]}})
    );
    assert!(!sent[1].json()["input"].to_string().contains("shell_call"));
    Ok(())
}
#[cfg(all(
    feature = "anthropic",
    feature = "xai",
    feature = "gemini",
    feature = "vertexai"
))]
#[tokio::test]
async fn interpreters_have_distinct_wire_formats_and_keep_artifact_references() -> Result<(), Error>
{
    let google = json!({"candidates":[{"content":{"parts":[{"executableCode":{"language":"PYTHON","code":"print(6 * 7)"},"thoughtSignature":"s"},
        {"codeExecutionResult":{"outcome":"OUTCOME_OK","output":"42"}},{"text":"the answer"}]},"finishReason":"STOP"}]});
    let server=Server::new([
        Reply::json(json!({"status":"completed","output":[{"type":"code_interpreter_call","code":"print(6 * 7)","status":"completed",
            "container_id":"cntr_auto","id":"ci_1","outputs":[{"type":"logs","logs":"42"}]},text("the answer")]})),
        Reply::json(json!({"status":"completed","output":[{"type":"code_interpreter_call","code":"print(6 * 7)","id":"x",
            "status":"completed","outputs":[{"type":"logs","logs":"42"}]},text("the answer")]})),
        Reply::json(google.clone()),Reply::json(google.clone()),Reply::json(google),
        Reply::json(json!({"content":[
            {"type":"server_tool_use","id":"run","name":"bash_code_execution","input":{"command":"echo 42"}},
            {"type":"bash_code_execution_tool_result","tool_use_id":"run","content":{"type":"bash_code_execution_result","return_code":0,
                "stdout":"42","stderr":"","content":[{"type":"bash_code_execution_output","file_id":"file_2"}]}},
            {"type":"text","text":"the answer"}],"container":{"id":"container_1","expires_at":"2030-01-01T00:00:00Z","headers":{"Authorization":"hidden"}}})),
        Reply::json(json!({"content":[{"type":"server_tool_use","id":"b","name":"code_execution","input":{}},
            {"type":"code_execution_tool_result","tool_use_id":"b","content":{"type":"code_execution_tool_result_error","error_code":"container_expired"}},
            {"type":"text","text":"expired"}]}))
    ]).await;
    assert!(
        AnthropicConfig::new("m")
            .builtin(ShellTool::default())
            .is_err()
    );
    assert!(
        OpenAICompletionsConfig::new("m")
            .builtin(CodeExecutionTool::Auto)
            .is_err()
    );
    assert!(
        GeminiConfig::new("m")
            .builtin(CodeExecutionTool::Container("test".into()))
            .is_err()
    );
    let openai = model(&server).builtin(CodeExecutionTool::Auto)?;
    let xai = XAIConfig::new("m")
        .base_url(&server.url)
        .http_client(local())
        .api_key("local")
        .builtin(CodeExecutionTool::Auto)?;
    let google = GeminiConfig::new("m")
        .base_url(&server.url)
        .http_client(local())
        .api_key("local")
        .builtin(CodeExecutionTool::Auto)?;
    let vertex = VertexAIConfig::new("m")
        .project("p")
        .location("global")
        .base_url(&server.url)
        .http_client(local())
        .access_token("local")
        .builtin(CodeExecutionTool::Auto)?;
    let claude = AnthropicConfig::new("m")
        .base_url(&server.url)
        .http_client(local())
        .api_key("local")
        .builtin(CodeExecutionTool::Anthropic(
            CodeExecutionVersion::V20260120,
        ))?;
    for (n, provider) in [
        DynProvider::new(openai),
        DynProvider::new(xai),
        DynProvider::new(google),
        DynProvider::new(vertex),
        DynProvider::new(claude),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = Agent::new("desk", provider).ask("math").await?;
        assert_eq!(reply.body, "the answer");
        assert_eq!(reply.builtin_results.len(), 1);
        let r = &reply.builtin_results[0];
        assert_eq!(r.name, "code_execution");
        assert_eq!(r.result.parts[0], Input::text("42"));
        match n {
            0 => assert_eq!(r.result.metadata["container_id"], "cntr_auto"),
            2 => {
                reply.ask("again").await?;
            }
            4 => {
                assert_eq!(r.result.parts[1], Input::file_id("file_2", None));
                assert_eq!(r.result.metadata["return_code"], 0);
                assert_eq!(reply.metadata["container"]["id"], "container_1");
                assert!(!serde_json::to_string(&reply.history().await?)?.contains("hidden"));
                let expired = reply.ask("again").await?;
                assert_eq!(
                    expired.builtin_results[0].result.metadata["error_code"],
                    "container_expired"
                );
            }
            _ => {}
        }
    }
    let sent = server.finish().await;
    assert_eq!(
        sent[0].json()["tools"],
        json!([{"type":"code_interpreter","container":{"type":"auto"}}])
    );
    assert_eq!(
        sent[1].json()["tools"],
        json!([{"type":"code_interpreter"}])
    );
    for r in &sent[2..5] {
        assert_eq!(r.json()["tools"], json!([{"codeExecution":{}}]));
    }
    let parts = &sent[3].json()["contents"][1]["parts"];
    assert_eq!(parts[0]["thoughtSignature"], "s");
    assert_eq!(parts[1]["codeExecutionResult"]["output"], "42");
    assert_eq!(
        sent[5].json()["tools"],
        json!([{"type":"code_execution_20260120","name":"code_execution"}])
    );
    assert_eq!(
        sent[6].json()["messages"][1]["content"][1]["tool_use_id"],
        "run"
    );
    Ok(())
}
#[tokio::test]
async fn contradictory_completed_commands_leave_no_replayable_server_pair() -> Result<(), Error> {
    for field in ["call_id", "action", "output"] {
        let mut call = command("one");
        let mut output = result("one");
        match field {
            "call_id" => {
                call["call_id"] = json!("two");
                output["call_id"] = json!("two");
            }
            "action" => call["action"]["commands"][0] = json!("changed"),
            _ => output["output"][0]["stdout"] = json!("changed"),
        }
        let server=Server::new([stream(vec![
            json!({"type":"response.output_item.done","item":command("one"),"output_index":0}),
            json!({"type":"response.output_item.done","item":result("one"),"output_index":1}),
            json!({"type":"response.completed","response":{"status":"completed","output":[call,output,text("done")]}})
        ])]).await;
        let chat = Agent::new(
            "desk",
            model(&server)
                .streaming(true)
                .builtin(ShellTool::default())?,
        )
        .conversation()?;
        assert!(
            matches!(chat.ask("go").await, Err(Error::Provider(_))),
            "{field}"
        );
        let history = chat.history().await?;
        assert_eq!(Replay::inspect(&history)?.point(), &ReplayPoint::Model);
        assert!(
            history
                .iter()
                .all(|e| !matches!(e,Event::Observation(o) if o.builtin_result().is_some()))
        );
        server.finish().await;
    }
    Ok(())
}
#[tokio::test]
async fn metadata_refresh_and_lost_deletion_acknowledgement_preserve_ownership() -> Result<(), Error>
{
    let mut latest = active();
    latest["last_active_at"] = json!(4102445400_u64);
    let server = Server::new([
        Reply::json(active()),
        Reply::json(latest),
        Reply::json(json!({"id":"cntr_different","status":"active"})),
        Reply::json(json!({"id":"cntr_1","status":"expired"})),
        Reply::json(json!({"error":"absent"})).status("404 Not Found"),
    ])
    .await;
    let mut owned = model(&server)
        .containers()
        .create(CreateContainer::new("desk"))
        .await?;
    owned.refresh().await?;
    assert_eq!(owned.info().expires_at(), Some(4102446600));
    assert!(owned.refresh().await.is_err());
    assert_eq!(owned.info().id, "cntr_1");
    assert!(owned.refresh().await.is_err());
    assert!(owned.code_interpreter().is_err());
    owned.release().await?;
    owned.release().await?;
    assert!(owned.refresh().await.is_err());
    server.finish().await[4].check("DELETE /containers/cntr_1 ");
    Ok(())
}
