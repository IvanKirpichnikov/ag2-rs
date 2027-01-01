//! Loopback HTTP test fixture shared by provider integration tests.

use ag2_core::{
    DeltaSink, Message, ModelRequest, ModelResponse, Provider, Role, ToolCall, ToolSchema,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

pub struct Request {
    pub headers: String,
    pub body: Value,
}

pub struct Server {
    pub url: String,
    gate: oneshot::Sender<()>,
    task: JoinHandle<Request>,
}

impl Server {
    pub fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    pub async fn json(body: Value) -> Self {
        Self::start(
            "200 OK",
            "application/json",
            body.to_string(),
            String::new(),
        )
        .await
    }

    pub async fn stream(first: &str, rest: &str) -> Self {
        let mime = if first.starts_with('{') {
            "application/x-ndjson"
        } else {
            "text/event-stream"
        };
        Self::start("200 OK", mime, first.to_owned(), rest.to_owned()).await
    }

    pub async fn start(
        status: &'static str,
        mime: &'static str,
        first: String,
        rest: String,
    ) -> Self {
        Self::bytes(status, mime, first.into_bytes(), rest.into_bytes()).await
    }

    pub async fn bytes(
        status: &'static str,
        mime: &'static str,
        first: Vec<u8>,
        rest: Vec<u8>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (gate, release) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
            }
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await.unwrap();
            let mut socket = socket.into_inner();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                first.len() + rest.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(&first).await.unwrap();
            if !rest.is_empty() {
                release.await.unwrap();
                socket.write_all(&rest).await.unwrap();
            }
            Request {
                headers,
                body: serde_json::from_slice(&body).unwrap(),
            }
        });
        Self { url, gate, task }
    }

    pub async fn finish(self) -> Request {
        let _ = self.gate.send(());
        timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap()
    }

    /// The server will not send the second chunk until the client delivers the first delta.
    pub async fn incremental(self, provider: impl Provider) -> (Request, ModelResponse) {
        let (sink, mut deltas) = DeltaSink::channel(8);
        let work = tokio::spawn(async move { provider.complete(history(), sink).await });
        let first = timeout(Duration::from_secs(5), deltas.recv())
            .await
            .expect("first delta buffered");
        assert_eq!(first.as_deref(), Some("Hi"));
        let request = self.finish().await;
        let result = timeout(Duration::from_secs(5), work)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(deltas.recv().await.as_deref(), Some(" 👋"));
        assert_eq!(deltas.recv().await, None);
        assert_eq!(result.content, "Hi 👋");
        (request, result)
    }
}

pub fn history() -> ModelRequest {
    let call = ToolCall {
        id: "old".into(),
        name: "weather".into(),
        arguments: json!({"city":"Lima"}),
    };
    let mut assistant = Message::new(Role::Assistant, "");
    assistant.tool_calls.push(call);
    let mut result = Message::new(Role::Tool, "sunny");
    result.name = Some("weather".into());
    result.tool_call_id = Some("old".into());
    ModelRequest {
        messages: vec![
            Message::new(Role::System, "Be brief"),
            Message::new(Role::User, "Weather?"),
            assistant,
            result,
        ],
        tools: vec![ToolSchema {
            name: "weather".into(),
            description: "Current weather".into(),
            parameters: json!({"type":"object","properties":{"city":{"type":"string"}},"additionalProperties":false}),
            output_schema: None,
        }],
        response_schema: Some(json!({"type":"object","properties":{
            "forecast":{"type":"array","items":{"type":"object","properties":{"day":{"type":"string"}}}}
        }})),
        max_output_tokens: Some(128),
    }
}

pub fn replay(response: ModelResponse) -> ModelRequest {
    let mut request = history();
    request.messages.truncate(2);
    let mut assistant = Message::new(Role::Assistant, response.content);
    assistant.tool_calls = response.tool_calls;
    assistant.metadata = response.metadata;
    let mut result = Message::new(Role::Tool, "rain");
    result.name = Some(assistant.tool_calls[0].name.clone());
    result.tool_call_id = Some(assistant.tool_calls[0].id.clone());
    request.messages.extend([assistant, result]);
    request
}
