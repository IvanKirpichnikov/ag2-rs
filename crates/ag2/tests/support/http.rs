//! Local HTTP fixture with ordered replies, raw binary requests and no keep-alive.
use serde_json::Value;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};

pub struct Reply {
    pub status: &'static str,
    pub headers: String,
    pub data: Vec<u8>,
}
impl Reply {
    pub fn json(value: Value) -> Self {
        Self::bytes("application/json", value.to_string())
    }
    pub fn bytes(media: &str, data: impl Into<Vec<u8>>) -> Self {
        Self {
            status: "200 OK",
            headers: format!("Content-Type: {media}\r\n"),
            data: data.into(),
        }
    }
    pub fn status(mut self, status: &'static str) -> Self {
        self.status = status;
        self
    }
    pub fn header(mut self, key: &str, value: &str) -> Self {
        self.headers.push_str(&format!("{key}: {value}\r\n"));
        self
    }
}

pub struct Request {
    pub headers: String,
    pub body: Vec<u8>,
}
impl Request {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    pub fn check(&self, prefix: &str) {
        assert!(
            self.headers.starts_with(prefix),
            "expected {prefix}, got {}",
            self.headers.lines().next().unwrap()
        );
    }
}

pub struct Server {
    pub url: String,
    task: JoinHandle<Vec<Request>>,
}
impl Server {
    /// URLs in a fixture can use {{origin}} to refer to this ephemeral port.
    pub async fn new(script: impl IntoIterator<Item = Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let root = url.clone();
        let replies: Vec<_> = script.into_iter().collect();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in replies {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
                }
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                requests.push(Request { headers, body });
                let headers = reply.headers.replace("{{origin}}", &root);
                let bytes = match String::from_utf8(reply.data) {
                    Ok(text) => text.replace("{{origin}}", &root).into_bytes(),
                    Err(raw) => raw.into_bytes(),
                };
                let head = format!(
                    "HTTP/1.1 {}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.status,
                    bytes.len()
                );
                let mut socket = socket.into_inner();
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(&bytes).await.unwrap();
            }
            requests
        });
        Self { url, task }
    }

    pub async fn finish(self) -> Vec<Request> {
        timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap()
    }
}
