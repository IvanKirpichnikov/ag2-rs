//! Bedrock uses binary AWS EventStream frames. HTTP chunks can split any frame.
use super::mapping;
use ag2_core::{DeltaSink, Error, ModelResponse};
use ag2_http::Settings;
use aws_smithy_eventstream::frame::read_message_from;
use aws_smithy_types::event_stream::Message;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::{Buf, BytesMut};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const MAX_FRAME: usize = 26 * 1024 * 1024;

#[derive(Default)]
enum Block {
    #[default]
    Empty,
    Text(String),
    Tool {
        header: Value,
        arguments: String,
    },
    Reasoning {
        text: String,
        signature: String,
    },
    Redacted(Vec<u8>),
    Closed(Value),
}

fn invalid() -> Error {
    Error::Provider("Amazon Bedrock: invalid or incomplete response stream".into())
}

impl Block {
    async fn push(&mut self, delta: &Value, sink: &DeltaSink) -> Result<(), Error> {
        if delta.as_object().is_none_or(|v| v.len() != 1) {
            return Err(invalid());
        }
        if let Some(text) = delta["text"].as_str() {
            if matches!(self, Self::Empty) {
                *self = Self::Text(String::new())
            }
            let Self::Text(full) = self else {
                return Err(invalid());
            };
            full.push_str(text);
            if !text.is_empty() {
                sink.text(text).await?;
            }
        } else if let Some(fragment) = delta["toolUse"]["input"].as_str() {
            let Self::Tool { arguments, .. } = self else {
                return Err(invalid());
            };
            arguments.push_str(fragment);
        } else if let Some(r) = delta.get("reasoningContent") {
            if let Some(bytes) = r["redactedContent"].as_str() {
                if r.get("text").is_some() || r.get("signature").is_some() {
                    return Err(invalid());
                }
                if matches!(self, Self::Empty) {
                    *self = Self::Redacted(Vec::new())
                }
                let Self::Redacted(full) = self else {
                    return Err(invalid());
                };
                full.extend(STANDARD.decode(bytes).map_err(|_| invalid())?);
            } else {
                if matches!(self, Self::Empty) {
                    *self = Self::Reasoning {
                        text: String::new(),
                        signature: String::new(),
                    }
                }
                let Self::Reasoning { text, signature } = self else {
                    return Err(invalid());
                };
                if let Some(val) = r["text"].as_str() {
                    text.push_str(val);
                }
                if let Some(val) = r["signature"].as_str() {
                    signature.push_str(val);
                }
            }
        } else {
            return Err(invalid());
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        let value = match std::mem::take(self) {
            Self::Text(text) => json!({"text":text}),
            Self::Tool {
                mut header,
                arguments,
            } => {
                header["input"] = serde_json::from_str(&arguments).map_err(|_| invalid())?;
                if !header["input"].is_object() {
                    return Err(invalid());
                }
                json!({"toolUse":header})
            }
            Self::Reasoning { text, signature } => {
                let mut data = json!({"text":text});
                if !signature.is_empty() {
                    data["signature"] = json!(signature);
                }
                json!({"reasoningContent":{"reasoningText":data}})
            }
            Self::Redacted(bytes) => {
                json!({"reasoningContent":{"redactedContent":STANDARD.encode(bytes)}})
            }
            Self::Empty | Self::Closed(_) => return Err(invalid()),
        };
        *self = Self::Closed(value);
        Ok(())
    }
}

#[derive(Default)]
struct Stream {
    started: bool,
    blocks: BTreeMap<u64, Block>,
    stop: Option<Value>,
    usage: Value,
}

fn header<'a>(message: &'a Message, name: &str) -> Option<&'a str> {
    message
        .headers()
        .iter()
        .find(|h| h.name().as_str() == name)?
        .value()
        .as_string()
        .ok()
        .map(|s| s.as_str())
}

impl Stream {
    async fn frame(&mut self, message: Message, sink: &DeltaSink) -> Result<(), Error> {
        if header(&message, ":message-type") != Some("event") {
            return Err(Error::Provider(
                "Amazon Bedrock: exception in response stream".into(),
            ));
        }
        let event = header(&message, ":event-type").ok_or_else(invalid)?;
        let payload: Value = serde_json::from_slice(message.payload()).map_err(|_| invalid())?;
        let index = || payload["contentBlockIndex"].as_u64().ok_or_else(invalid);
        let active = self.started && self.stop.is_none();
        match event {
            "messageStart" if !self.started && payload["role"] == "assistant" => {
                self.started = true
            }
            "contentBlockStart" if active => {
                let start = &payload["start"];
                let block = if let Some(header) = start.get("toolUse").filter(|h| h.is_object()) {
                    Block::Tool {
                        header: header.clone(),
                        arguments: String::new(),
                    }
                } else if start == &json!({}) {
                    Block::Empty
                } else {
                    return Err(invalid());
                };
                if self.blocks.insert(index()?, block).is_some() {
                    return Err(invalid());
                }
            }
            "contentBlockDelta" if active => {
                self.blocks
                    .entry(index()?)
                    .or_default()
                    .push(&payload["delta"], sink)
                    .await?;
            }
            "contentBlockStop" if active => self
                .blocks
                .get_mut(&index()?)
                .ok_or_else(invalid)?
                .close()?,
            "messageStop" if active && payload["stopReason"].is_string() => {
                self.stop = Some(payload["stopReason"].clone())
            }
            "metadata" if self.started => self.usage = payload["usage"].clone(),
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn finish(self, config: &Settings) -> Result<ModelResponse, Error> {
        let reason = self.stop.ok_or_else(invalid)?;
        let content = self
            .blocks
            .into_values()
            .map(|b| match b {
                Block::Closed(value) => Ok(value),
                _ => Err(invalid()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        mapping::response(config, &Value::Array(content), &self.usage, &reason)
    }
}

pub(super) async fn read(
    config: &Settings,
    mut response: reqwest::Response,
    sink: DeltaSink,
) -> Result<ModelResponse, Error> {
    let mut buffer = BytesMut::new();
    let mut stream = Stream::default();
    while let Some(bytes) = response.chunk().await.map_err(|_| invalid())? {
        buffer.extend_from_slice(&bytes);
        while buffer.len() >= 4 {
            let len = (&buffer[..]).get_u32() as usize;
            if !(16..=MAX_FRAME).contains(&len) {
                return Err(invalid());
            }
            if buffer.len() < len {
                break;
            }
            let message =
                read_message_from(buffer.split_to(len).freeze()).map_err(|_| invalid())?;
            stream.frame(message, &sink).await?;
        }
    }
    if !buffer.is_empty() {
        return Err(invalid());
    }
    stream.finish(config)
}
