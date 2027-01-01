use ag2_core::{
    BinaryType as Kind, Error, Input, Message, ModelRequest, ModelResponse, Part, Role,
};
use ag2_http::{Settings, object_schema, tool_call, walk_schema};
use serde_json::{Value, json};

fn input_block(input: &Input) -> Result<Value, Error> {
    if let Some(text) = input.as_text() {
        return Ok(json!({"text":text}));
    }
    let Part::Binary(b) = &input.part else {
        return Err(input.unsupported("Bedrock"));
    };
    let format = match (b.kind, b.media_type.as_str()) {
        (Kind::Image, "image/png") => "png",
        (Kind::Image, "image/jpeg") => "jpeg",
        (Kind::Image, "image/gif") => "gif",
        (Kind::Image, "image/webp") => "webp",
        (Kind::Document, "application/pdf") => "pdf",
        (Kind::Document, "text/csv") => "csv",
        (Kind::Document, "application/msword") => "doc",
        (
            Kind::Document,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ) => "docx",
        (Kind::Document, "application/vnd.ms-excel") => "xls",
        (Kind::Document, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet") => {
            "xlsx"
        }
        (Kind::Document, "text/html") => "html",
        (Kind::Document, "text/plain") => "txt",
        (Kind::Document, "text/markdown") => "md",
        (Kind::Video, "video/x-matroska") => "mkv",
        (Kind::Video, "video/quicktime") => "mov",
        (Kind::Video, "video/mp4") => "mp4",
        (Kind::Video, "video/webm") => "webm",
        (Kind::Video, "video/x-flv") => "flv",
        (Kind::Video, "video/mpeg") => "mpeg",
        (Kind::Video, "video/x-ms-wmv") => "wmv",
        (Kind::Video, "video/3gpp") => "three_gp",
        _ => return Err(input.unsupported("Bedrock")),
    };
    let mut block = json!({"format":format,"source":{"bytes":b.base64()}});
    Ok(match b.kind {
        Kind::Image => json!({"image":block}),
        Kind::Video => json!({"video":block}),
        Kind::Document => {
            let name = b
                .vendor_metadata
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let clean = name.replace(
                |c: char| !c.is_ascii_alphanumeric() && !"-()[]".contains(c),
                " ",
            );
            let name = clean.split_whitespace().collect::<Vec<_>>().join(" ");
            block["name"] = json!(if name.is_empty() { "document" } else { &name });
            json!({"document":block})
        }
        _ => return Err(input.unsupported("Bedrock")),
    })
}

fn blocks(message: &Message) -> Result<Vec<Value>, Error> {
    if message.parts.is_empty() {
        Ok(vec![json!({"text":message.content})])
    } else {
        message.parts.iter().map(input_block).collect()
    }
}

fn assistant(config: &Settings, message: &Message) -> Result<Vec<Value>, Error> {
    if let Some(saved) = message.metadata.get("bedrock_blocks") {
        // Signed reasoning must travel in its original position alongside unchanged tool calls.
        let restored = response(config, saved, &Value::Null, &Value::Null)?;
        if message.metadata["model"] != config.model
            || restored.tool_calls != message.tool_calls
            || restored.content != message.content
        {
            return Err(config.error("incompatible signed reasoning history"));
        }
        return saved
            .as_array()
            .cloned()
            .ok_or_else(|| config.error("invalid replay blocks"));
    }
    let mut content = Vec::new();
    if !message.parts.is_empty() || !message.content.is_empty() {
        content.extend(blocks(message)?);
    }
    for call in &message.tool_calls {
        content
            .push(json!({"toolUse":{"toolUseId":call.id,"name":call.name,"input":call.arguments}}));
    }
    Ok(content)
}

pub(super) fn request(config: &Settings, request: ModelRequest) -> Result<Value, Error> {
    let mut body = json!({});
    let mut system = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    for message in request.messages {
        let (role, mut parts) = match message.role {
            Role::System => {
                if !message.content.is_empty() {
                    system.push(message.content);
                }
                continue;
            }
            Role::User => ("user", blocks(&message)?),
            Role::Assistant => ("assistant", assistant(config, &message)?),
            Role::Tool => {
                let id = message
                    .tool_call_id
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| config.error("missing tool use id"))?;
                let mut result = json!({"toolUseId":id,"content":blocks(&message)?});
                if message.metadata["is_error"] == true {
                    result["status"] = json!("error")
                }
                ("user", vec![json!({"toolResult":result})])
            }
        };
        if let Some(previous) = messages.last_mut().filter(|m| m["role"] == role) {
            let previous = previous["content"]
                .as_array_mut()
                .ok_or_else(|| config.error("invalid message content"))?;
            previous.append(&mut parts);
        } else {
            messages.push(json!({"role":role,"content":parts}));
        }
    }
    body["messages"] = Value::Array(messages);
    if !system.is_empty() {
        body["system"] = json!([{"text":system.join("\n")}]);
    }
    let mut inference = json!({});
    config.sampling(&mut inference, "topP");
    if let Some(limit) = request.max_output_tokens.or(config.max_output_tokens) {
        inference["maxTokens"] = json!(limit);
    }
    if inference != json!({}) {
        body["inferenceConfig"] = inference;
    }
    if !request.tools.is_empty() {
        body["toolConfig"]["tools"]=request.tools.iter().map(|tool|{
            let mut spec=json!({"name":tool.name,"inputSchema":{"json":object_schema(&tool.parameters)}});
            if !tool.description.is_empty(){spec["description"]=json!(tool.description);}
            json!({"toolSpec":spec})
        }).collect();
    }
    if let Some(mut schema) = request.response_schema {
        walk_schema(&mut schema, |node| {
            if node.get("type").is_some_and(|ty| ty == "object") {
                node.insert("additionalProperties".into(), json!(false));
            }
        });
        body["outputConfig"]["textFormat"] = json!({"type":"json_schema","structure":{"jsonSchema":{"name":"response","schema":schema.to_string()}}});
    }
    Ok(body)
}

pub(super) fn response(
    config: &Settings,
    content: &Value,
    usage: &Value,
    reason: &Value,
) -> Result<ModelResponse, Error> {
    let blocks = content
        .as_array()
        .filter(|b| !b.is_empty())
        .ok_or_else(|| config.error("missing message content"))?;
    let mut out = ModelResponse {
        metadata: json!({"provider":"bedrock","model":config.model,"finish_reason":reason}),
        ..Default::default()
    };
    let cache_read_input_tokens = usage["cacheReadInputTokens"].as_u64();
    let cache_creation_input_tokens = usage["cacheWriteInputTokens"].as_u64();
    let prompt_tokens = ag2_core::UsageDetails::sum([
        usage["inputTokens"].as_u64(),
        cache_read_input_tokens,
        cache_creation_input_tokens,
    ]);
    let completion_tokens = usage["outputTokens"].as_u64();
    let total_tokens = usage["totalTokens"]
        .as_u64()
        .max(ag2_core::UsageDetails::sum([
            prompt_tokens,
            completion_tokens,
        ]));
    out.set_usage(ag2_core::UsageDetails {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
        ..Default::default()
    });
    let mut signed = false;
    for block in blocks {
        if let Some(text) = block["text"].as_str() {
            out.push_part(Input::text(text));
        } else if let Some(call) = block.get("toolUse") {
            if !call["input"].is_object() {
                return Err(config.error("tool input must be an object"));
            }
            out.tool_calls.push(tool_call(
                call["toolUseId"].as_str().unwrap_or_default(),
                call["name"].as_str().unwrap_or_default(),
                call["input"].clone(),
            )?);
        } else if block["reasoningContent"].is_object() {
            signed = true;
        } else {
            return Err(config.error("unsupported response block"));
        }
    }
    if signed {
        out.metadata["bedrock_blocks"] = content.clone();
    }
    Ok(out)
}
