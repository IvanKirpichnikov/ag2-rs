//! A single typed slot per Responses index, from the first hint to completion.
//! Only the terminal response can release tool calls for dispatch.
use super::item::{Item, identify};
use crate::Settings;
use ag2_core::{DeltaSink, Error, Input, ModelResponse};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

struct Slot {
    id: String,
    item: Item,
}

#[derive(Default)]
pub(super) struct Output {
    slots: BTreeMap<u64, Slot>,
    /// Indices with a new part or an image awaiting completion.
    pending: BTreeSet<u64>,
}

fn image(item: &Value, config: &Settings) -> Result<Input, Error> {
    if item["status"].as_str().is_some_and(|s| s != "completed") {
        return Err(config.error("incomplete generated image"));
    }
    let payload = item["result"]
        .as_str()
        .ok_or_else(|| config.error("missing image data"))?;
    let mime = match item["output_format"].as_str().unwrap_or("png") {
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    };
    let mut part = Input::from_base64(mime, payload)?;
    for (key, value) in item.as_object().into_iter().flatten() {
        if key != "result" {
            part.metadata.insert(key.clone(), value.clone());
        }
    }
    Ok(part)
}

fn position(value: &Value, config: &Settings) -> Result<u64, Error> {
    if value.is_null() {
        return Ok(0);
    }
    value
        .as_u64()
        .ok_or_else(|| config.error("invalid output index"))
}

impl Output {
    fn slot(
        &mut self,
        index: u64,
        kind: &str,
        id: &Value,
        config: &Settings,
    ) -> Result<&mut Item, Error> {
        let slot = self.slots.entry(index).or_insert_with(|| Slot {
            id: String::new(),
            item: Item::new(kind),
        });
        if slot.item.kind() != kind {
            return Err(config.error("conflicting output index"));
        }
        identify(&mut slot.id, id, config)?;
        Ok(&mut slot.item)
    }

    fn snapshot(
        &mut self,
        index: u64,
        item: &Value,
        done: bool,
        config: &Settings,
    ) -> Result<(), Error> {
        let kind = item["type"]
            .as_str()
            .ok_or_else(|| config.error("missing output type"))?;
        match self.slot(index, kind, &item["id"], config)? {
            Item::Function(call) => call.update(item, done, config)?,
            Item::Reasoning(saved) => *saved = item.clone(),
            Item::Image(saved) => {
                if !done && saved.is_some() {
                    return Ok(());
                }
                if done {
                    let part = image(item, config)?;
                    if let Some(first) = saved {
                        if first.part != part.part {
                            return Err(config.error("conflicting image data"));
                        }
                        // A terminal snapshot can add metadata to a delivered image.
                        *first = part;
                        return Ok(());
                    }
                    *saved = Some(part);
                }
                self.pending.insert(index);
            }
            Item::Message(texts) => {
                for (n, part) in item["content"].as_array().into_iter().flatten().enumerate() {
                    let Some(text) = part["text"].as_str().or_else(|| part["refusal"].as_str())
                    else {
                        continue;
                    };
                    let entry = texts.entry(n as u64).or_default();
                    entry.text.snapshot(text, done, config)?;
                    if let Some(annotations) =
                        part["annotations"].as_array().filter(|a| !a.is_empty())
                    {
                        entry.annotations = Some(Value::Array(annotations.clone()));
                    }
                }
                self.pending.insert(index);
            }
            Item::Hosted(_, saved) => saved.update(item, done, config)?,
            Item::Other(_) => {}
        }
        Ok(())
    }

    pub async fn receive(
        &mut self,
        event: &Value,
        config: &Settings,
        sink: &DeltaSink,
    ) -> Result<(), Error> {
        let kind = event["type"].as_str().unwrap_or_default();
        let index = position(&event["output_index"], config)?;
        let id = &event["item_id"];
        match kind {
            "response.shell_call_command.delta" | "response.shell_call_output_content.delta" => {
                let command = kind == "response.shell_call_command.delta";
                self.slot(
                    index,
                    if command {
                        "shell_call"
                    } else {
                        "shell_call_output"
                    },
                    id,
                    config,
                )?;
                let command_index = position(&event["command_index"], config)?;
                let delta = &event["delta"];
                let mut chunk = ag2_core::ShellChunk::new(index, command_index);
                let observation = if command {
                    let content = delta
                        .as_str()
                        .ok_or_else(|| config.error("invalid shell command delta"))?;
                    chunk
                        .fields
                        .insert("content".into(), Value::String(content.into()));
                    ag2_core::Observation::ShellCommandChunk(chunk)
                } else {
                    if !id.is_string() || !delta.is_object() {
                        return Err(config.error("invalid shell output delta"));
                    }
                    chunk.fields.insert("item_id".into(), id.clone());
                    chunk
                        .fields
                        .extend(crate::builtin::select(delta, &["stdout", "stderr"]));
                    ag2_core::Observation::ShellOutputChunk(chunk)
                };
                sink.transient(observation).await?;
            }
            "response.output_item.added" | "response.output_item.done" => {
                self.snapshot(index, &event["item"], kind.ends_with(".done"), config)?;
                identify(&mut self.slots.get_mut(&index).unwrap().id, id, config)?;
            }
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.output_text.done"
            | "response.refusal.done" => {
                let Item::Message(texts) = self.slot(index, "message", id, config)? else {
                    unreachable!()
                };
                let content = position(&event["content_index"], config)?;
                let text = &mut texts.entry(content).or_default().text;
                if kind.ends_with(".delta") {
                    text.delta(&event["delta"], config)?;
                } else {
                    let value = event["text"]
                        .as_str()
                        .or_else(|| event["refusal"].as_str())
                        .ok_or_else(|| config.error("invalid completed text"))?;
                    text.snapshot(value, true, config)?;
                }
                self.pending.insert(index);
            }
            "response.image_generation_call.partial_image" => {
                if let Item::Image(None) = self.slot(index, "image_generation_call", id, config)? {
                    self.pending.insert(index);
                }
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let Item::Function(call) = self.slot(index, "function_call", id, config)? else {
                    unreachable!()
                };
                call.update(event, kind.ends_with(".done"), config)?;
            }
            _ => return Ok(()),
        }
        self.flush(sink).await
    }

    /// Keep streaming early text. When a preview has no final image yet,
    /// later text stays in its own slot until that image is available.
    async fn flush(&mut self, sink: &DeltaSink) -> Result<(), Error> {
        while let Some(&index) = self.pending.first() {
            match &mut self.slots.get_mut(&index).unwrap().item {
                Item::Image(None) => break,
                Item::Image(Some(part)) => sink.part(part.clone()).await?,
                Item::Message(texts) => {
                    for entry in texts.values_mut() {
                        let text = &entry.text.value;
                        if entry.sent < text.len() {
                            sink.text(&text[entry.sent..]).await?;
                            entry.sent = text.len();
                        }
                    }
                }
                _ => unreachable!(),
            }
            self.pending.remove(&index);
        }
        Ok(())
    }

    pub async fn finish(
        mut self,
        response: &Value,
        incomplete: bool,
        config: &Settings,
        sink: &DeltaSink,
        out: &mut ModelResponse,
    ) -> Result<(), Error> {
        match response.get("output") {
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    self.snapshot(index as u64, item, true, config)?;
                }
            }
            None if config.streaming => {}
            _ => return Err(config.error("missing response output")),
        }
        if config.streaming {
            self.flush(sink).await?;
        }
        let mut ids = HashSet::new();
        let mut calls = HashSet::new();
        let mut execution = super::execution::Execution::default();
        let mut reasoning = vec![];
        for slot in self.slots.into_values() {
            if !slot.id.is_empty() && !ids.insert(slot.id.clone()) {
                return Err(config.error("duplicate response item id"));
            }
            match slot.item {
                Item::Message(texts) => {
                    for entry in texts.into_values() {
                        out.push_part(entry.into_input());
                    }
                }
                Item::Image(Some(part)) => super::builtin::generated_image(part, out),
                Item::Hosted(_, snapshot) => {
                    let mut item = snapshot
                        .done
                        .ok_or_else(|| config.error("incomplete hosted tool output"))?;
                    if !slot.id.is_empty() && item["id"].is_null() {
                        item["id"] = Value::String(slot.id);
                    }
                    if item["type"] == "shell_call"
                        && let Some(id) = item["call_id"].as_str()
                        && !calls.insert(id.to_owned())
                    {
                        return Err(config.error("duplicate action id"));
                    }
                    execution.receive(&item, out, config)?;
                }
                Item::Image(None) => return Err(config.error("incomplete image stream")),
                Item::Function(call) => {
                    if incomplete {
                        return Err(config.error("incomplete function call"));
                    }
                    let call = call.finish(config)?;
                    if !calls.insert(call.id.clone()) {
                        return Err(config.error("duplicate function call id"));
                    }
                    out.tool_calls.push(call);
                }
                Item::Reasoning(item) => reasoning.push(item),
                Item::Other(_) => {}
            }
        }
        execution.finish(out, incomplete)?;
        if !reasoning.is_empty() {
            out.metadata["openai_reasoning"] = Value::Array(reasoning);
        }
        Ok(())
    }
}
