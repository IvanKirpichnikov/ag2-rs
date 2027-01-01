//! Reconcile streaming deltas with the terminal Responses snapshot by
//! output item and content index. Partial images are previews, never results.
use ag2_core::{DeltaSink, Error, Input, ModelResponse};
use ag2_http::Settings;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

type Index = (u64, u64);
#[derive(Default)]
pub(super) struct Output {
    texts: BTreeMap<Index, String>,
    images: BTreeMap<u64, Input>,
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

impl Output {
    pub async fn delta(
        &mut self,
        index: u64,
        event: &Value,
        sink: &DeltaSink,
    ) -> Result<(), Error> {
        let content = event["content_index"].as_u64().unwrap_or_default();
        if let Some(text) = event["delta"].as_str().filter(|s| !s.is_empty()) {
            self.texts
                .entry((index, content))
                .or_default()
                .push_str(text);
            sink.text(text).await?;
        }
        Ok(())
    }
    pub fn preview(&mut self, index: u64) {
        if !self.images.contains_key(&index) {
            self.pending.insert(index);
        }
    }

    pub async fn image_done(
        &mut self,
        index: u64,
        item: &Value,
        config: &Settings,
        sink: &DeltaSink,
    ) -> Result<(), Error> {
        let part = image(item, config)?;
        if let Some(first) = self.images.get(&index) {
            if first.part != part.part {
                return Err(config.error("conflicting image data"));
            }
        } else if config.streaming {
            sink.part(part.clone()).await?;
        }
        self.pending.remove(&index);
        self.images.insert(index, part);
        Ok(())
    }

    pub async fn finish(
        mut self,
        items: BTreeMap<u64, Value>,
        config: &Settings,
        sink: &DeltaSink,
        out: &mut ModelResponse,
    ) -> Result<(), Error> {
        let mut parts = BTreeMap::new();
        let mut reasoning = vec![];
        for (index, item) in items {
            match item["type"].as_str() {
                Some("message") => {
                    for (n, part) in item["content"].as_array().into_iter().flatten().enumerate() {
                        let Some(text) = part["text"].as_str().or_else(|| part["refusal"].as_str())
                        else {
                            continue;
                        };
                        let key = (index, n as u64);
                        let sent = self.texts.remove(&key).unwrap_or_default();
                        let tail = text
                            .strip_prefix(&sent)
                            .ok_or_else(|| config.error("inconsistent text stream"))?;
                        if config.streaming && !tail.is_empty() {
                            sink.text(tail).await?;
                        }
                        let mut input = Input::text(text);
                        if let Some(annotations) =
                            part["annotations"].as_array().filter(|a| !a.is_empty())
                        {
                            input
                                .metadata
                                .insert("annotations".into(), Value::Array(annotations.clone()));
                        }
                        parts.insert(key, input);
                    }
                }
                Some("image_generation_call") => {
                    self.image_done(index, &item, config, sink).await?
                }
                Some("reasoning") => reasoning.push(item),
                _ => {}
            }
        }
        if !self.pending.is_empty() {
            return Err(config.error("incomplete image stream"));
        }
        if !reasoning.is_empty() {
            out.metadata["openai_reasoning"] = Value::Array(reasoning);
        }
        for (key, text) in self.texts {
            parts.insert(key, Input::text(text));
        }
        for (index, input) in self.images {
            if parts.insert((index, 0), input).is_some() {
                return Err(config.error("conflicting output index"));
            }
        }
        for input in parts.into_values() {
            out.push_part(input);
        }
        Ok(())
    }
}
