//! Shared Google generateContent request and streaming response format.
use crate::{Events, Settings, append_part, new_call_id, object_schema, tool_call, walk_schema};
use ag2_core::{BinaryType, DeltaSink, Error, Input, ModelRequest, ModelResponse, Role};
use serde_json::{Value, json};
use std::collections::HashMap;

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
            if let Some(mime) = input.media_type() {
                data["mimeType"] = json!(mime);
            } else if let Some((_, ext)) = path.rsplit_once('.') {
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
        Part::FileId { file_id, .. } if !tool => {
            input.validate_file("gemini")?;
            let mut data = json!({"fileUri":format!("https://generativelanguage.googleapis.com/v1beta/{file_id}")});
            if let Some(media) = input.media_type() {
                data["mimeType"] = media.into();
            }
            json!({"fileData":data})
        }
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

mod builtin;
pub use builtin::{gemini, vertex};

pub fn body(config: &Settings, request: ModelRequest) -> Result<Value, Error> {
    let mut contents = vec![];
    let mut system = vec![];
    let mut names = HashMap::new();
    let mut results = vec![];
    for message in request.messages {
        if config.provider == "Vertex AI" {
            for part in &message.parts {
                part.validate_file("vertexai")?;
            }
        }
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
                if message.parts.is_empty() && !message.content.is_empty() {
                    parts.push(json!({"text":message.content}));
                }
                for input in &message.parts {
                    let mut raw = part(input, false)?;
                    for key in ["thoughtSignature", "videoMetadata", "mediaResolution"] {
                        if let Some(value) = input.metadata.get(key) {
                            raw[key] = value.clone();
                        }
                    }
                    if let Some(name) = input.metadata.get("displayName")
                        && raw["inlineData"].is_object()
                    {
                        raw["inlineData"]["displayName"] = name.clone();
                    }
                    parts.push(raw);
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
                builtin::restore(&mut parts, &message.metadata);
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
    config.apply_builtins(&mut body, &request.tools)?;
    Ok(body)
}

pub fn operation(config: &Settings) -> Result<String, Error> {
    let model = config
        .model
        .strip_prefix("models/")
        .unwrap_or(&config.model);
    if model.is_empty()
        || model == "."
        || model == ".."
        || !model
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
    {
        return Err(config.error("invalid model name"));
    }
    let method = if config.streaming {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    Ok(format!("models/{model}:{method}"))
}

fn output_part(raw: &Value, config: &Settings) -> Result<Option<Input>, Error> {
    let bad = || config.error("incomplete media part");
    let mut input = if let Some(data) = raw.get("inlineData") {
        let mut input = Input::from_base64(
            data["mimeType"].as_str().ok_or_else(bad)?,
            data["data"].as_str().ok_or_else(bad)?,
        )?;
        if let Some(name) = data.get("displayName") {
            input.metadata.insert("displayName".into(), name.clone());
            input.metadata.insert("filename".into(), name.clone());
        }
        input
    } else if let Some(file) = raw.get("fileData") {
        let uri = file["fileUri"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(bad)?;
        let mime = file["mimeType"]
            .as_str()
            .unwrap_or("application/octet-stream");
        let mut input = Input::url(BinaryType::from_media_type(mime), uri);
        input.metadata.insert("media_type".into(), json!(mime));
        input
    } else if let Some(text) = raw["text"].as_str() {
        Input::text(text)
    } else {
        return Ok(None);
    };
    for key in ["thoughtSignature", "videoMetadata", "mediaResolution"] {
        if let Some(value) = raw.get(key) {
            input.metadata.insert(key.to_owned(), value.clone());
        }
    }
    Ok(Some(input))
}

pub async fn decode(
    config: &Settings,
    mut events: Events,
    sink: DeltaSink,
    provider: &str,
) -> Result<ModelResponse, Error> {
    let mut out = ModelResponse::default();
    out.metadata["provider"] = json!(provider);
    out.metadata["model"] = json!(config.model);
    let mut received = false;
    let mut hosted = builtin::Hosted::default();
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
        hosted.candidate(candidate);
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if part["thought"] == true || hosted.part(part, &mut out)? {
                continue;
            }
            if let Some(input) = output_part(part, config)? {
                append_part(&mut out, &sink, input, config.streaming).await?;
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
    if !received || (config.streaming && !events.done && out.metadata["finish_reason"].is_null()) {
        return Err(config.error("missing or incomplete candidate"));
    }
    hosted.finish(&mut out)?;
    let count = |key: &str| usage[key].as_u64();
    let sum = ag2_core::UsageDetails::sum;
    out.set_usage(ag2_core::UsageDetails {
        prompt_tokens: sum([count("promptTokenCount"), count("toolUsePromptTokenCount")]),
        completion_tokens: sum([count("candidatesTokenCount"), count("thoughtsTokenCount")]),
        total_tokens: count("totalTokenCount"),
        cache_read_input_tokens: count("cachedContentTokenCount"),
        thinking_tokens: count("thoughtsTokenCount"),
        ..Default::default()
    });
    Ok(out)
}
