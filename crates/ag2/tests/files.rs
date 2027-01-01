#![cfg(all(
    feature = "openai",
    feature = "anthropic",
    feature = "gemini",
    feature = "mistral",
    feature = "xai",
    feature = "zai"
))]
#[path = "support/http.rs"]
mod http;
use ag2::{config::*, *};
use http::{Reply, Server};
use serde_json::json;

fn local() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn completed() -> Reply {
    Reply::json(
        json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"read"}]}]}),
    )
}

#[tokio::test]
async fn openai_upload_paginate_download_send_cleanup_and_reject_expired_id() -> Result<(), Error> {
    let meta = json!({"id":"file-1","filename":"report.pdf","purpose":"user_data","bytes":4,"created_at":123});
    let server = Server::new([
        Reply::json(meta.clone()),
        Reply::json(json!({"data":[meta],"has_more":true,"last_id":"file-1"})),
        Reply::json(json!({"data":[{"id":"old","expires_at":1}],"has_more":false})),
        Reply::json(meta),
        Reply::bytes("application/octet-stream", [0xff, 0, 1, 2]),
        completed(),
        Reply::json(json!({"id":"file-1","deleted":true})),
        Reply::json(json!({"error":"expired"})).status("410 Gone"),
    ])
    .await;
    let model = OpenAIResponsesConfig::new("test")
        .api_key("local")
        .http_client(local())
        .base_url(format!("{}/v1", server.url));
    let api = FilesApi::new(&DynProvider::new(model.clone()));
    assert_eq!(
        api.capabilities(),
        OpenAICompletionsConfig::new("test").files().capabilities()
    );
    let file = api
        .upload(FileUpload::new("report.pdf", [0xff, 0, 1, 2]).purpose("user_data"))
        .await?;
    assert_eq!(file.media_type.as_deref(), Some("application/pdf"));
    let files = api.list().await?;
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].file_id, file.file_id);
    assert!(files[1].is_expired());
    assert!(matches!(files[1].input(),Err(Error::Provider(s)) if s.contains("expired")));
    assert!(files[1].read(&api).await.is_err());
    let data = file.read(&api).await?;
    assert_eq!(data.data, [0xff, 0, 1, 2]);
    assert_eq!(data.media_type, file.media_type);
    assert_eq!(data.name, file.filename);
    let input = file.input()?;
    let request = Event::request(input.clone());
    assert_eq!(Event::messages(&[request])?[0].parts[0], input);
    let reply = Agent::new("desk", model)
        .ask([input, Input::text("Read this")])
        .await?;
    assert_eq!(reply.body, "read");
    file.delete(&api).await?;
    assert!(matches!(api.read(&file.file_id).await,Err(Error::Provider(s)) if s.contains("410")));
    let req = server.finish().await;
    assert!(
        req.iter()
            .all(|r| r.headers.contains("authorization: Bearer local"))
    );
    req[0].check("POST /v1/files ");
    let multipart = String::from_utf8_lossy(&req[0].body);
    assert!(multipart.contains("filename=\"report.pdf\"") && multipart.contains("user_data"));
    assert!(
        multipart
            .to_lowercase()
            .contains("content-type: application/pdf")
    );
    assert!(req[0].body.windows(4).any(|p| p == [255, 0, 1, 2]));
    req[1].check("GET /v1/files ");
    req[2].check("GET /v1/files?after=file-1 ");
    req[3].check("GET /v1/files/file-1 ");
    req[4].check("GET /v1/files/file-1/content ");
    req[5].check("POST /v1/responses ");
    assert_eq!(
        req[5].json()["input"][0]["content"][0],
        json!({"type":"input_file","file_id":"file-1"})
    );
    req[6].check("DELETE /v1/files/file-1 ");
    Ok(())
}

#[tokio::test]
async fn gemini_resumable_upload_and_only_generated_downloads() -> Result<(), Error> {
    let meta = json!({"name":"files/doc","displayName":"doc.bin","mimeType":"application/pdf","sizeBytes":"3","createTime":"2026-03-01T10:00:00Z","expirationTime":"2099-01-01T00:00:00Z"});
    let server=Server::new([
        Reply::bytes("text/plain","").header("X-Goog-Upload-URL","{{origin}}/session?token=abc"),
        Reply::json(json!({"file":meta})),
        Reply::json(json!({"files":[meta],"nextPageToken":"a b"})),
        Reply::json(json!({})),
        Reply::json(meta),
        Reply::json(json!({"name":"files/out","downloadUri":"{{origin}}/download/out","mimeType":"image/webp"})),
        Reply::bytes("application/octet-stream",[0xff,0]),
        Reply::json(json!({"candidates":[{"content":{"parts":[{"text":"read"}]},"finishReason":"STOP"}]})),
        Reply::json(json!({})),
    ]).await;
    let model = GeminiConfig::new("test")
        .api_key("local")
        .http_client(local())
        .base_url(format!("{}/v1beta", server.url));
    let files = model.files();
    let file = files
        .upload(FileUpload::new("doc.bin", [0, 1, 255]).media_type("application/pdf"))
        .await?;
    assert_eq!(file.bytes_count, Some(3));
    assert!(file.created_at.is_some() && file.expires_at.is_some());
    assert_eq!(files.list().await?.as_slice(), std::slice::from_ref(&file));
    assert!(matches!(file.read(&files).await,Err(Error::Provider(s)) if s.contains("downloadUri")));
    let generated = files.read("files/out").await?;
    assert_eq!(generated.data, [255, 0]);
    assert_eq!(generated.media_type.as_deref(), Some("image/webp"));
    assert_eq!(
        Agent::new("desk", model).ask(file.input()?).await?.body,
        "read"
    );
    file.delete(&files).await?;
    let req = server.finish().await;
    req[0].check("POST /upload/v1beta/files ");
    assert_eq!(req[0].json()["file"]["displayName"], "doc.bin");
    assert!(
        req[0]
            .headers
            .contains("x-goog-upload-header-content-type: application/pdf")
    );
    req[1].check("POST /session?token=abc ");
    assert_eq!(req[1].body, [0, 1, 255]);
    assert!(
        req[1]
            .headers
            .contains("x-goog-upload-command: upload, finalize")
    );
    req[3].check("GET /v1beta/files?pageToken=a+b ");
    req[6].check("GET /download/out ");
    let body = req[7].json();
    let part = &body["contents"][0]["parts"][0]["fileData"];
    assert_eq!(part["mimeType"], "application/pdf");
    assert!(part["fileUri"].as_str().unwrap().ends_with("/files/doc"));
    req[8].check("DELETE /v1beta/files/doc ");
    Ok(())
}
#[tokio::test]
async fn anthropic_file_types_pagination_and_generated_downloads() -> Result<(), Error> {
    let photo = json!({"id":"file_img","filename":"blob","size_bytes":2,"mime_type":"image/png","downloadable":false});
    let generated =
        json!({"id":"file_gen","filename":"out.txt","mime_type":"text/plain","downloadable":true});
    let server = Server::new([
        Reply::json(photo.clone()),
        Reply::json(json!({"data":[photo],"has_more":true,"last_id":"file_img"})),
        Reply::json(json!({"data":[generated],"has_more":false})),
        Reply::json(photo),
        Reply::json(generated),
        Reply::bytes("application/octet-stream","example"),
        Reply::json(json!({"id":"msg","type":"message","content":[{"type":"text","text":"read"}],"stop_reason":"end_turn"})),
        Reply::json(json!({"id":"file_img","type":"file_deleted"})),
    ]).await;
    let model = AnthropicConfig::new("test")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url);
    let api = model.files();
    let file = api
        .upload(FileUpload::new("blob", [1, 2]).media_type("image/png"))
        .await?;
    assert_eq!(api.list().await?.len(), 2);
    assert!(matches!(file.read(&api).await,Err(Error::Provider(s)) if s.contains("downloadable")));
    let data = api.read("file_gen").await?;
    assert_eq!(data.media_type.as_deref(), Some("text/plain"));
    assert_eq!(data.data, b"example");
    Agent::new("desk", model).ask(file.input()?).await?;
    file.delete(&api).await?;
    let req = server.finish().await;
    assert!(req.iter().all(|r| r.headers.contains("x-api-key: local")
        && r.headers.contains("anthropic-beta: files-api-2025-04-14")));
    req[0].check("POST /v1/files ");
    req[2].check("GET /v1/files?after_id=file_img ");
    req[6].check("POST /v1/messages ");
    assert_eq!(
        req[6].json()["messages"][0]["content"][0],
        json!({"type":"image","source":{"type":"file","file_id":"file_img"}})
    );
    Ok(())
}

#[tokio::test]
async fn mistral_defaults_to_ocr_and_uses_numeric_pages() -> Result<(), Error> {
    let all: Vec<_> = (0..100)
        .map(|id| json!({"id":format!("id-{id}"),"purpose":"ocr"}))
        .collect();
    let meta =
        json!({"id":"id-1","mimetype":"application/pdf","size_bytes":3,"filename":"book.pdf"});
    let server = Server::new([
        Reply::json(meta.clone()),
        Reply::json(json!({"data":all})),
        Reply::json(json!({"data":[{"id":"ft","purpose":"fine-tune"}]})),
        Reply::json(meta),
        Reply::bytes("application/octet-stream", "123"),
        Reply::json(json!({"choices":[{"message":{"role":"assistant","content":"read"}}]})),
        Reply::bytes("text/plain", "").status("204 No Content"),
    ])
    .await;
    let model = MistralConfig::new("test")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url);
    let api = model.files();
    let file = api.upload(FileUpload::new("book.pdf", b"123")).await?;
    assert_eq!(file.purpose.as_deref(), Some("ocr"));
    let list = api.list().await?;
    assert_eq!(list.len(), 101);
    assert!(list.last().unwrap().input().is_err());
    assert_eq!(
        api.read("id-1").await?.media_type.as_deref(),
        Some("application/pdf")
    );
    Agent::new("desk", model).ask(file.input()?).await?;
    api.delete("id-1").await?;
    let req = server.finish().await;
    assert!(String::from_utf8_lossy(&req[0].body).contains("ocr"));
    req[1].check("GET /files?page=0&page_size=100 ");
    req[2].check("GET /files?page=1&page_size=100 ");
    assert_eq!(
        req[5].json()["messages"][0]["content"][0],
        json!({"type":"file","file_id":"id-1"})
    );
    Ok(())
}

#[tokio::test]
async fn xai_uses_responses_for_filenames_and_keeps_bytes_from_disk() -> Result<(), Error> {
    let meta = json!({"id":"file_id","filename":"notes.txt","size":3});
    let server = Server::new([
        Reply::json(meta.clone()),
        Reply::json(json!({"data":[meta],"pagination_token":"a/b"})),
        Reply::json(json!({"data":[]})),
        Reply::json(meta),
        Reply::bytes("text/plain; charset=UTF-8", "abc"),
        completed(),
        Reply::json(json!({"deleted":true})),
    ])
    .await;
    let model = XAIConfig::new("test")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "abc").unwrap();
    let api = model.files();
    let file = api.upload(FileUpload::from_path(&path).await?).await?;
    assert_eq!(api.list().await?.len(), 1);
    let data = file.read(&api).await?;
    assert_eq!(data.data, b"abc");
    assert_eq!(data.media_type.as_deref(), Some("text/plain"));
    Agent::new("desk", model).ask(file.input()?).await?;
    api.delete("file_id").await?;
    let req = server.finish().await;
    assert!(String::from_utf8_lossy(&req[0].body).contains("filename=\"notes.txt\""));
    req[2].check("GET /files?pagination_token=a%2Fb ");
    req[5].check("POST /responses ");
    assert_eq!(
        req[5].json()["input"][0]["content"][0],
        json!({"type":"input_file","file_id":"file_id"})
    );
    Ok(())
}
#[tokio::test]
async fn zai_retrieval_options_purpose_bound_listing_and_partial_errors() -> Result<(), Error> {
    let server = Server::new([
        Reply::json(json!({"id":"batch-id"})),
        Reply::json(json!({"id":"doc-id"})),
        Reply::json(json!({"data":[{"id":"batch-id"}]})),
        Reply::json(json!({"error":"denied"})).status("403 Forbidden"),
        Reply::json(json!({"data":[]})),
        Reply::bytes("application/jsonl", b"{}"),
        Reply::json(json!({"deleted":true})),
        Reply::json(json!({"error":"first"})).status("401 Unauthorized"),
        Reply::json(json!({"error":"second"})).status("403 Forbidden"),
        Reply::json(json!({"error":"third"})).status("400 Bad Request"),
    ])
    .await;
    let api = ZAIConfig::new("test")
        .http_client(local())
        .api_key("local")
        .base_url(&server.url)
        .files();
    assert_eq!(api.capabilities().read, FileRead::BatchOnly);
    let batch = api
        .upload(FileUpload::new("data.jsonl", b"{}").media_type("application/jsonl"))
        .await?;
    assert!(!api.capabilities().reference);
    assert!(batch.input().is_err());
    let retrieval = || FileUpload::new("doc.pdf", b"pdf").purpose("retrieval");
    assert!(matches!(
        api.upload(retrieval()).await,
        Err(Error::Config(_))
    ));
    let doc = api.upload(retrieval().knowledge_id("book")).await?;
    assert!(matches!(doc.read(&api).await,Err(Error::Provider(s)) if s.contains("batch")));
    let listed = api.list().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].purpose.as_deref(), Some("batch"));
    assert_eq!(batch.read(&api).await?.data, b"{}");
    batch.delete(&api).await?;
    assert!(matches!(api.list().await, Err(Error::Provider(s)) if s.contains("401")));
    let req = server.finish().await;
    assert!(String::from_utf8_lossy(&req[0].body).contains("batch"));
    let body = String::from_utf8_lossy(&req[1].body);
    assert!(body.contains("knowledge_id") && body.contains("book"));
    req[2].check("GET /files?purpose=batch ");
    req[3].check("GET /files?purpose=fine-tune ");
    req[4].check("GET /files?purpose=voice-clone-input ");
    req[5].check("GET /files/batch-id/content ");
    Ok(())
}

#[tokio::test]
async fn api_denials_malformed_or_repeated_pages_and_foreign_session_urls_fail_closed()
-> Result<(), Error> {
    let denied = Reply::json(json!({"error":"private body"})).status("403 Forbidden");
    let page = || Reply::json(json!({"data":[{"id":"item"}],"last_id":"item","has_more":true}));
    let server = Server::new([
        denied,
        Reply::json(json!({"filename":"missing-id"})),
        page(),
        page(),
        Reply::json(json!({"deleted":false})),
        Reply::bytes("text/plain", "")
            .header("X-Goog-Upload-URL", "https://invalid.example/upload"),
        Reply::json(json!({"name":"files/doc","downloadUri":"https://invalid.example/content"})),
    ])
    .await;
    let files = OpenAICompletionsConfig::new("test")
        .api_key("private token")
        .http_client(local())
        .base_url(&server.url)
        .files();
    let upload = || FileUpload::new("a.pdf", b"private bytes");
    let error = files.upload(upload()).await.unwrap_err();
    assert!(error.to_string().contains("403"));
    assert!(!format!("{error:?}").contains("private"));
    assert!(files.upload(upload()).await.is_err());
    assert!(matches!(files.list().await,Err(Error::Provider(s)) if s.contains("repeated")));
    assert!(files.delete("item").await.is_err());
    for id in ["", ".", "..", "../escape", "a/b", "a?b", "a#b", "%2fother"] {
        assert!(matches!(files.delete(id).await, Err(Error::Config(_))));
    }
    assert!(matches!(
        files.upload(FileUpload::new("name\r\nmore", b"")).await,
        Err(Error::Config(_))
    ));
    let google = GeminiConfig::new("test")
        .api_key("private token")
        .http_client(local())
        .base_url(&server.url)
        .files();
    assert!(
        matches!(google.upload(upload()).await,Err(Error::Provider(s)) if s.contains("untrusted"))
    );
    assert!(
        matches!(google.read("files/doc").await,Err(Error::Provider(s)) if s.contains("untrusted"))
    );
    server.finish().await;
    Ok(())
}

#[tokio::test]
async fn foreign_and_expired_file_ids_are_rejected_when_replaying_a_model_request()
-> Result<(), Error> {
    let model = OpenAIResponsesConfig::new("test")
        .http_client(local())
        .base_url("http://127.0.0.1:1");
    for (provider, expires) in [("gemini", 4102444800.), ("openai", 1.)] {
        let mut input = Input::file_id("id", None);
        input
            .metadata
            .insert("file_provider".into(), json!(provider));
        input
            .metadata
            .insert("file_expires_at".into(), json!(expires));
        let req = ModelRequest {
            messages: Event::messages(&[Event::request(input)])?,
            ..Default::default()
        };
        let err = model.complete(req, DeltaSink::default()).await.unwrap_err();
        assert!(err.to_string().contains(if provider == "openai" {
            "expired"
        } else {
            "different provider"
        }));
    }
    Ok(())
}

#[cfg(all(
    feature = "ollama",
    feature = "vertexai",
    feature = "bedrock",
    feature = "dashscope",
    feature = "typesafe"
))]
#[tokio::test]
async fn unsupported_clients_report_each_operation_without_credentials() {
    for api in [
        OllamaConfig::new("test").files(),
        VertexAIConfig::new("test").files(),
        BedrockConfig::new("test").files(),
        DashScopeConfig::new("test").files(),
        TypeSafeConfig::new("test").files(),
    ] {
        assert_eq!(api.capabilities(), FileCapabilities::default());
        let errors = [
            ("list", api.list().await.err()),
            (
                "upload",
                api.upload(FileUpload::new("test", b"data")).await.err(),
            ),
            ("delete", api.delete("file").await.err()),
            ("read", api.read("file").await.err()),
        ];
        for (operation, error) in errors {
            assert!(
                matches!(error,Some(Error::Provider(s)) if s.contains(operation) && s.contains(api.provider()) && s.contains("unsupported"))
            );
        }
    }
}
#[tokio::test]
async fn gemini_processing_state_can_be_refreshed_and_broken_envelopes_fail() -> Result<(), Error> {
    let start = || Reply::bytes("text/plain", "").header("X-Goog-Upload-URL", "{{origin}}/session");
    let server = Server::new([
        start(),
        Reply::json(json!({"file":{"name":"files/doc","state":"PROCESSING"}})),
        Reply::json(json!({"files":[{"name":"files/doc","state":"ACTIVE"}]})),
        start(),
        Reply::json(json!("broken response")),
    ])
    .await;
    let files = GeminiConfig::new("test")
        .http_client(local())
        .api_key("local")
        .base_url(&server.url)
        .files();
    let pending = files.upload(FileUpload::new("a.pdf", b"data")).await?;
    assert!(matches!(pending.input(), Err(Error::Provider(s)) if s.contains("not ready")));
    let refreshed = files.list().await?;
    assert_eq!(refreshed[0].file_id, pending.file_id);
    assert!(refreshed[0].input().is_ok());
    assert!(
        files
            .upload(FileUpload::new("a.pdf", b"data"))
            .await
            .is_err()
    );
    server.finish().await;
    Ok(())
}
