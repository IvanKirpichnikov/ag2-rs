//! Gemini Developer API. Uses `GEMINI_API_KEY` or `GOOGLE_API_KEY`.
//! A custom base URL should include the API version (e.g. `/v1beta`).
#![forbid(unsafe_code)]

use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider, Role};
use ag2_http::{
    Framing, append, new_call_id, object_schema, provider_config, tool_call, walk_schema,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;

provider_config!(
    /// Gemini generateContent and streamGenerateContent.
    GeminiConfig,
    "Gemini",
    "https://generativelanguage.googleapis.com/v1beta"
);

fn part(input: &ag2_core::Input, tool: bool) -> Result<Value, Error> {
    use ag2_core::{BinaryType as Kind, Part};
    if let Some(text) = input.as_text() {
        return Ok(json!({"text":text}));
    }
    let ok = |kind| !tool || matches!(kind, Kind::Image | Kind::Document);
    Ok(match &input.part {
        Part::Binary(b) if ok(b.kind) => {
            let mut item = json!({"inlineData":{"data":b.base64(),"mimeType":b.media_type}});
            if !tool && let Some(resolution) = b.vendor_metadata.get("media_resolution") {
                item["mediaResolution"] = resolution.clone();
            }
            item
        }
        Part::Url { url, kind } if ok(*kind) => {
            let mut data = json!({"fileUri":url});
            let path = url.split(['?', '#']).next().unwrap_or_default();
            if let Some((_, ext)) = path.rsplit_once('.') {
                let mime = match ext.to_ascii_lowercase().as_str() {
                    "jpg" | "jpeg" => Some("image/jpeg"),
                    "png" => Some("image/png"),
                    "gif" => Some("image/gif"),
                    "webp" => Some("image/webp"),
                    "pdf" => Some("application/pdf"),
                    "txt" => Some("text/plain"),
                    "mp4" => Some("video/mp4"),
                    "mp3" => Some("audio/mpeg"),
                    "wav" => Some("audio/wav"),
                    "csv" => Some("text/csv"),
                    _ => None,
                };
                if let Some(mime) = mime {
                    data["mimeType"] = mime.into();
                }
            }
            json!({"fileData":data})
        }
        Part::FileId { file_id, .. } if !tool => json!({"fileData":{"fileUri":
            format!("https://generativelanguage.googleapis.com/v1beta/{file_id}")}}),
        _ => return Err(input.unsupported("Gemini")),
    })
}

fn tool_response(message: &ag2_core::Message, id: &str, name: &str) -> Result<Value, Error> {
    let mut response = json!({"id":id,"name":name,"response":{}});
    let mut chunks = Vec::new();
    let mut media = Vec::new();
    if message.parts.is_empty() {
        chunks.push(message.content.clone());
    }
    for input in &message.parts {
        if let Some(text) = input.as_text() {
            chunks.push(text.into_owned());
        } else {
            media.push(part(input, true)?);
        }
    }
    if !media.is_empty() {
        response["parts"] = Value::Array(media);
    }
    if !chunks.is_empty() {
        response["response"]["result"] = if chunks.len() == 1 {
            json!(chunks[0])
        } else {
            json!(chunks)
        };
    }
    Ok(json!({"functionResponse":response}))
}

impl GeminiConfig {
    fn body(&self, request: ModelRequest) -> Result<Value, Error> {
        let config = &self.0;
        let mut contents = vec![];
        let mut system = vec![];
        let mut names = HashMap::new();
        let mut results = vec![];
        for message in request.messages {
            if message.role != Role::Tool && !results.is_empty() {
                contents.push(json!({"role":"user","parts":results}));
                results.clear();
            }
            match message.role {
                Role::System => system.push(json!({"text":message.content})),
                Role::User => {
                    let parts = if message.parts.is_empty() {
                        vec![json!({"text":message.content})]
                    } else {
                        message
                            .parts
                            .iter()
                            .map(|input| part(input, false))
                            .collect::<Result<Vec<_>, _>>()?
                    };
                    contents.push(json!({"role":"user","parts":parts}))
                }
                Role::Assistant => {
                    let mut parts = vec![];
                    if !message.content.is_empty() {
                        parts.push(json!({"text":message.content}));
                    }
                    for call in message.tool_calls {
                        let mut part = json!({"functionCall":{"id":call.id,"name":call.name,"args":call.arguments}});
                        let signature = &message.metadata["gemini_signatures"][&call.id];
                        if signature.is_string() {
                            part["thoughtSignature"] = signature.clone();
                        }
                        names.insert(call.id, call.name);
                        parts.push(part);
                    }
                    contents.push(json!({"role":"model","parts":parts}));
                }
                Role::Tool => {
                    let id = message
                        .tool_call_id
                        .as_ref()
                        .ok_or_else(|| config.error("tool result missing call id"))?;
                    let name = message
                        .name
                        .as_ref()
                        .or_else(|| names.get(id))
                        .ok_or_else(|| config.error("tool result missing function name"))?;
                    results.push(tool_response(&message, id, name)?);
                }
            }
        }
        if !results.is_empty() {
            contents.push(json!({"role":"user","parts":results}));
        }
        let mut body = json!({"contents":contents});
        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts":system});
        }
        let mut generation = json!({});
        config.sampling(&mut generation, "topP");
        if let Some(limit) = request.max_output_tokens.or(config.max_output_tokens) {
            generation["maxOutputTokens"] = json!(limit);
        }
        if let Some(schema) = request.response_schema {
            generation["responseMimeType"] = json!("application/json");
            generation["responseJsonSchema"] = schema;
        }
        if generation != json!({}) {
            body["generationConfig"] = generation;
        }
        if !request.tools.is_empty() {
            let functions: Vec<Value> = request.tools.iter().map(|tool| {
                let mut schema = object_schema(&tool.parameters);
                walk_schema(&mut schema,|node| {node.remove("additionalProperties");});
                json!({"name":tool.name,"description":tool.description,"parametersJsonSchema":schema})
            }).collect();
            body["tools"] = json!([{"functionDeclarations":functions}]);
        }
        Ok(body)
    }
}

#[async_trait]
impl Provider for GeminiConfig {
    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let config = &self.0;
        let model = config
            .model
            .strip_prefix("models/")
            .unwrap_or(&config.model);
        if model.is_empty() || model.contains(['/', '?', '#']) {
            return Err(config.error("invalid model name"));
        }
        let method = if config.streaming {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        let builder = config
            .request(&format!("models/{model}:{method}"), self.body(request)?)?
            .header(
                "x-goog-api-key",
                config.key_header(&["GEMINI_API_KEY", "GOOGLE_API_KEY"])?,
            );
        let mut events = config.send(builder, Framing::Sse).await?;
        let mut out = ModelResponse::default();
        out.metadata["provider"] = json!("gemini");
        let mut received = false;
        let mut usage = json!({});
        while let Some(event) = events.next().await? {
            if !event["promptFeedback"]["blockReason"].is_null() {
                return Err(config.error("prompt blocked"));
            }
            if let Some(fields) = event["usageMetadata"].as_object() {
                for (key, value) in fields {
                    if value.is_u64() {
                        usage[key] = value.clone();
                    }
                }
            }
            let candidate = &event["candidates"][0];
            for (key, field) in [
                ("model", &event["modelVersion"]),
                ("response_id", &event["responseId"]),
                ("finish_reason", &candidate["finishReason"]),
            ] {
                if !field.is_null() {
                    out.metadata[key] = field.clone();
                }
            }
            if !candidate.is_object() {
                continue;
            }
            received = true;
            for part in candidate["content"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if part["thought"] == true {
                    continue;
                }
                if let Some(text) = part["text"].as_str() {
                    append(&mut out, &sink, text, config.streaming).await?;
                }
                let call = &part["functionCall"];
                if call.is_object() {
                    let id = call["id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(new_call_id);
                    if let Some(signature) = part.get("thoughtSignature") {
                        out.metadata["gemini_signatures"][&id] = signature.clone();
                    }
                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                    out.tool_calls.push(tool_call(
                        &id,
                        call["name"].as_str().unwrap_or_default(),
                        args,
                    )?);
                }
            }
        }
        if !received
            || (config.streaming && !events.done && out.metadata["finish_reason"].is_null())
        {
            return Err(config.error("missing or incomplete candidate"));
        }
        let count = |key: &str| usage[key].as_u64().unwrap_or_default();
        out.usage.input_tokens =
            count("promptTokenCount").saturating_add(count("toolUsePromptTokenCount"));
        out.usage.output_tokens =
            count("candidatesTokenCount").saturating_add(count("thoughtsTokenCount"));
        Ok(out)
    }
}
