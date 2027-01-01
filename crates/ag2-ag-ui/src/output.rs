use crate::wire::{Content, Event, Part, Source, TokenUsage};
use ag2_core::{BinaryType, Event as AgentEvent, Input, Part as InputPart};
use tokio::sync::mpsc::Sender;
use uuid::Uuid;

fn id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn render(parts: Vec<Input>) -> Content {
    if parts.len() == 1
        && let Some(text) = parts[0].as_text()
    {
        return Content::Text(text.into_owned());
    }
    let mut result = Vec::new();
    for input in parts {
        if let Some(text) = input.as_text() {
            result.push(Part::Text {
                text: text.into_owned(),
            });
            continue;
        }
        let (kind, source) = match input.part {
            InputPart::Binary(b) => (
                b.kind,
                Source::Data {
                    value: b.base64(),
                    mime_type: b.media_type,
                },
            ),
            InputPart::Url { kind, url } => (kind, Source::Url { value: url }),
            InputPart::FileId { file_id, .. } => {
                (BinaryType::Document, Source::File { value: file_id })
            }
            _ => continue,
        };
        result.push(match kind {
            BinaryType::Image => Part::Image { source },
            BinaryType::Video => Part::Video { source },
            BinaryType::Audio => Part::Audio { source },
            BinaryType::Document | BinaryType::Binary => Part::Document { source },
        });
    }
    if result.is_empty() {
        Content::Text(String::new())
    } else {
        Content::Parts(result)
    }
}

pub(super) struct Output {
    pub sender: Sender<Event>,
    pub usage: Vec<TokenUsage>,
    message: Option<String>,
    charges: std::collections::HashSet<String>,
}

impl Output {
    pub fn new(sender: Sender<Event>) -> Self {
        Self {
            sender,
            message: None,
            charges: Default::default(),
            usage: Vec::new(),
        }
    }
    pub async fn send(&self, event: Event) -> Result<(), ()> {
        self.sender.send(event).await.map_err(|_| ())
    }

    async fn delta(&mut self, delta: String) -> Result<(), ()> {
        if delta.is_empty() {
            return Ok(());
        }
        let message_id = if let Some(current) = &self.message {
            current.clone()
        } else {
            let message_id = id();
            self.send(Event::TextMessageStart {
                message_id: message_id.clone(),
                role: "assistant".into(),
            })
            .await?;
            self.message = Some(message_id.clone());
            message_id
        };
        self.send(Event::TextMessageContent { message_id, delta })
            .await
    }

    pub async fn finish_message(&mut self) -> Result<(), ()> {
        if let Some(message_id) = self.message.take() {
            self.send(Event::TextMessageEnd { message_id }).await?;
        }
        Ok(())
    }

    pub async fn forward(&mut self, event: AgentEvent) -> Result<(), ()> {
        if let Some(record) = event.usage_record().map_err(|_| ())?
            && self.charges.insert(record.event_id)
        {
            let usage = record.usage.basic();
            self.usage.push(TokenUsage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                total_tokens: record.usage.total_tokens.unwrap_or_else(|| usage.total()),
                provider: record.provider,
                model: record.model,
            });
        }
        match event {
            AgentEvent::TextDelta(text) => self.delta(text).await?,
            AgentEvent::TextChunk(raw) => {
                self.delta(raw["content"].as_str().ok_or(())?.into())
                    .await?
            }
            AgentEvent::PartDelta(part) => {
                if let Some(text) = part.as_text() {
                    self.delta(text.into_owned()).await?;
                }
            }
            ref output @ AgentEvent::ModelResponse(_) => {
                if self.message.is_none() {
                    let content =
                        ag2_core::ModelResponse::text_of(&output.output_parts().map_err(|_| ())?);
                    if !content.is_empty() {
                        self.send(Event::TextMessageChunk {
                            message_id: id(),
                            delta: content,
                        })
                        .await?;
                    }
                }
                self.finish_message().await?;
            }
            AgentEvent::ToolCall(call) => {
                self.finish_message().await?;
                let tool_call_id = call["id"].as_str().ok_or(())?.to_owned();
                let tool_call_name = call["name"].as_str().ok_or(())?.to_owned();
                let delta = call["arguments"].as_str().ok_or(())?.to_owned();
                self.send(Event::ToolCallStart {
                    tool_call_id: tool_call_id.clone(),
                    tool_call_name,
                })
                .await?;
                self.send(Event::ToolCallArgs {
                    tool_call_id: tool_call_id.clone(),
                    delta,
                })
                .await?;
                self.send(Event::ToolCallEnd { tool_call_id }).await?;
            }
            AgentEvent::ToolResult(ref result) => {
                let tool_call_id = result["parent_id"].as_str().ok_or(())?.to_owned();
                let content = render(event.inputs().map_err(|_| ())?);
                self.send(Event::ToolCallResult {
                    tool_call_id,
                    message_id: id(),
                    content,
                    role: "tool".into(),
                })
                .await?;
            }
            _ => {}
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ag2_core::{ModelResponse, UsageDetails, UsageRecord};
    #[tokio::test]
    async fn deduplicates_forwarded_charges_and_ignores_response_rollups() {
        let (sender, _rx) = tokio::sync::mpsc::channel(8);
        let mut output = Output::new(sender);
        let counters = UsageDetails {
            prompt_tokens: Some(3),
            completion_tokens: Some(1),
            total_tokens: Some(4),
            ..Default::default()
        };
        let mut record = UsageRecord::new("model_call", counters);
        record.provider = Some("test".into());
        record.model = Some("child".into());
        record.task_id = Some("delegation".into());
        record.agent_name = Some("worker".into());
        output.forward(record.event()).await.unwrap();
        output.forward(record.event()).await.unwrap();
        output
            .forward(AgentEvent::response(
                &ModelResponse::text("answer").with_usage(counters),
            ))
            .await
            .unwrap();
        assert_eq!(output.usage.len(), 1);
        assert_eq!(output.usage[0].model.as_deref(), Some("child"));
        assert_eq!(output.usage[0].total_tokens, 4);
    }
}
