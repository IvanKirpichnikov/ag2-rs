use crate::builtin::{Declaration, check, fields, location, names, unsupported};
use ag2_core::{Error, builtin::*};
use serde_json::{Value, json};

pub fn openai(tool: BuiltinTool) -> Result<Declaration, Error> {
    Ok(match tool {
        BuiltinTool::WebSearch(w) => {
            check(
                w.version.is_none() && w.max_uses.is_none() && w.blocked_domains.is_empty(),
                "Responses web search does not support Anthropic options or blocked domains",
            )?;
            check(w.allowed_domains.len() <= 100, "too many allowed domains")?;
            let filters = (!w.allowed_domains.is_empty())
                .then(|| json!({"allowed_domains":w.allowed_domains}));
            Declaration {
                include: Some("web_search_call.action.sources"),
                ..Declaration::new(fields(json!({"type":"web_search", "filters":filters,
                    "search_context_size":w.search_context_size,"user_location":location(&w.user_location)})))
            }
        }
        BuiltinTool::FileSearch(FileSearchTool::OpenAI {
            vector_store_ids,
            max_num_results,
            filters,
            include_results,
        }) => {
            names(&vector_store_ids)?;
            check(
                !vector_store_ids.is_empty()
                    && max_num_results.is_none_or(|n| (1..=50).contains(&n))
                    && filters.as_ref().is_none_or(Value::is_object),
                "invalid vector stores, filters or result limit",
            )?;
            Declaration {
                include: include_results.then_some("file_search_call.results"),
                ..Declaration::new(fields(
                    json!({"type":"file_search","vector_store_ids":vector_store_ids,
                    "max_num_results":max_num_results,"filters":filters}),
                ))
            }
        }
        BuiltinTool::ImageGeneration(i) => {
            check(
                i.output_compression.is_none_or(|c| {
                    c <= 100
                        && matches!(i.output_format, Some(ImageFormat::Jpeg | ImageFormat::Webp))
                }) && !(i.output_format == Some(ImageFormat::Jpeg)
                    && i.background == Some(ImageBackground::Transparent))
                    && i.partial_images.is_none_or(|n| n <= 3)
                    && i.size.as_ref().is_none_or(|s| !s.trim().is_empty()),
                "invalid image format, compression, size or preview count",
            )?;
            Declaration::new(fields(
                json!({"type":"image_generation","quality":i.quality,"size":i.size,
                "background":i.background,"output_format":i.output_format,
                "output_compression":i.output_compression,"partial_images":i.partial_images}),
            ))
        }
        BuiltinTool::CodeExecution(CodeExecutionTool::Auto) => interpreter(json!({"type":"auto"})),
        BuiltinTool::CodeExecution(CodeExecutionTool::Container(id)) => {
            interpreter(json!(crate::resource_id(&id)?))
        }
        BuiltinTool::Shell(mode) => {
            let environment = match mode {
                ShellTool::Auto { allowed_domains } => {
                    crate::builtin::domains(&allowed_domains, &[])?;
                    let mut env = json!({"type":"container_auto"});
                    if !allowed_domains.is_empty() {
                        env["network_policy"] =
                            json!({"type":"allowlist","allowed_domains":allowed_domains});
                    }
                    env
                }
                ShellTool::Container(id) => {
                    json!({"type":"container_reference","container_id":crate::resource_id(&id)?})
                }
            };
            Declaration::new(json!({"type":"shell","environment":environment}))
        }
        BuiltinTool::Mcp(m) => mcp(m, false)?,
        BuiltinTool::ToolSearch(s) => {
            check(
                s.mode == ToolSearchMode::Regex,
                "bm25 tool search mode is Anthropic-specific",
            )?;
            Declaration {
                defer: s.defer,
                ..Declaration::new(json!({"type":"tool_search"}))
            }
        }
        _ => return Err(unsupported("OpenAI Responses", &tool)),
    })
}

fn interpreter(container: Value) -> Declaration {
    Declaration {
        include: Some("code_interpreter_call.outputs"),
        alias: Some("code_interpreter"),
        ..Declaration::new(json!({"type":"code_interpreter","container":container}))
    }
}

pub fn xai(tool: BuiltinTool) -> Result<Declaration, Error> {
    Ok(match tool {
        BuiltinTool::WebSearch(w) => {
            check(
                w.version.is_none()
                    && w.search_context_size.is_none()
                    && w.max_uses.is_none()
                    && w.allowed_domains.len() + w.blocked_domains.len() <= 5,
                "xAI supports location and up to five web domain filters",
            )?;
            let filters = fields(
                json!({"allowed_domains":w.allowed_domains,"excluded_domains":w.blocked_domains}),
            );
            Declaration::new(fields(
                json!({"type":"web_search","user_location":location(&w.user_location),
                "filters":(filters!=json!({})).then_some(filters)}),
            ))
        }
        BuiltinTool::XSearch(x) => {
            names(&x.allowed_x_handles)?;
            names(&x.excluded_x_handles)?;
            check(
                (x.allowed_x_handles.is_empty() || x.excluded_x_handles.is_empty())
                    && x.allowed_x_handles.len() + x.excluded_x_handles.len() <= 20
                    && x.allowed_x_handles
                        .iter()
                        .chain(&x.excluded_x_handles)
                        .all(|s| s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
                    && x.from_date.zip(x.to_date).is_none_or(|(a, b)| a < b),
                "invalid X handles or date range",
            )?;
            Declaration::new(fields(
                json!({"type":"x_search","allowed_x_handles":x.allowed_x_handles,
                "excluded_x_handles":x.excluded_x_handles,"from_date":x.from_date.map(|d| d.to_string()),
                "to_date":x.to_date.map(|d| d.to_string()),"enable_image_understanding":x.enable_image_understanding,
                "enable_video_understanding":x.enable_video_understanding}),
            ))
        }
        BuiltinTool::CodeExecution(CodeExecutionTool::Auto) => Declaration {
            alias: Some("code_interpreter"),
            ..Declaration::new(json!({"type":"code_interpreter"}))
        },
        BuiltinTool::Mcp(m) => mcp(m, true)?,
        _ => return Err(unsupported("xAI", &tool)),
    })
}

fn mcp(mut m: McpServerTool, xai: bool) -> Result<Declaration, Error> {
    check(
        m.blocked_tools.is_empty(),
        "Responses MCP accepts only an allowlist",
    )?;
    let key = m
        .headers
        .keys()
        .find(|k| k.eq_ignore_ascii_case("authorization"))
        .cloned();
    let mut tool = fields(
        json!({"type":"mcp","server_label":m.server_label,"server_url":m.server_url,
        "server_description":m.server_description,"allowed_tools":m.allowed_tools}),
    );
    let auth = key
        .as_ref()
        .and_then(|k| m.headers.remove(k))
        .or_else(|| m.authorization_token.map(|t| format!("Bearer {t}")));
    if !xai {
        tool["require_approval"] = json!("never");
    }
    if let Some(auth) = auth {
        if xai {
            tool["authorization"] = Value::String(auth);
        } else {
            m.headers
                .insert(key.unwrap_or_else(|| "Authorization".into()), auth);
        }
    }
    if !m.headers.is_empty() {
        tool["headers"] = json!(m.headers);
    }
    Ok(Declaration::new(tool))
}
use crate::builtin::{arguments, record, select, text, url};
use ag2_core::{Input, ModelResponse};

/// Only recognized hosted item types reach here. Keep argument strings
/// opaque when an MCP server returned malformed JSON.
pub(super) fn decode(item: &Value, out: &mut ModelResponse) {
    let kind = item["type"].as_str().unwrap_or_default();
    let action = &item["action"];
    let (name, args) = match kind {
        "web_search_call" => ("web_search", action.clone()),
        "x_search_call" => ("x_search", action.clone()),
        "file_search_call" => ("file_search", json!({"queries":item["queries"]})),
        "mcp_call" => ("mcp_server", arguments(&item["arguments"])),
        "mcp_list_tools" => ("mcp_server", json!({"server_label":item["server_label"]})),
        "tool_search_call" => ("tool_search", arguments(&item["arguments"])),
        "tool_search_output" => {
            let tools = tool_names(item);
            let parent = item["call_id"].as_str();
            if let Some(previous) = out.builtin_results.iter_mut().rev().find(|r| {
                r.name == "tool_search"
                    && (parent.is_none()
                        || r.result.metadata.get("call_id").and_then(Value::as_str) == parent)
            }) {
                previous.result.metadata.insert("tools".into(), tools);
                return;
            }
            ("tool_search", json!({}))
        }
        _ => return,
    };
    let mut r = record(&item["id"], name, args);
    r.result.metadata = select(item, &["status", "server_label", "call_id"]);
    if !item["error"].is_null() {
        let mut error = select(&item["error"], &["type", "code", "status_code"]);
        if error.is_empty() {
            error.insert("type".into(), json!(format!("{kind}_error")));
        }
        r.result
            .metadata
            .insert("error".into(), Value::Object(error));
    }
    match kind {
        "web_search_call" | "x_search_call" => {
            r.result
                .metadata
                .extend(select(action, &["queries", "pattern"]));
            if let Some(t) = action.get("type") {
                r.result.metadata.insert("action_type".into(), t.clone());
            }
            url(&mut r, &action["url"]);
            for s in action["sources"].as_array().into_iter().flatten() {
                url(&mut r, &s["url"]);
            }
        }
        "file_search_call" => {
            let mut results = Vec::new();
            for entry in item["results"].as_array().into_iter().flatten() {
                text(&mut r, &entry["text"]);
                results.push(Value::Object(select(
                    entry,
                    &["file_id", "filename", "score"],
                )));
            }
            if item["results"].is_array() {
                r.result
                    .metadata
                    .insert("results".into(), Value::Array(results));
            }
        }
        "mcp_call" => {
            r.result
                .metadata
                .insert("tool".into(), item["name"].clone());
            match &item["output"] {
                Value::Null => {}
                s @ Value::String(_) => text(&mut r, s),
                other => r.result.parts.push(Input::data(other.clone())),
            }
        }
        "mcp_list_tools" | "tool_search_output" => {
            r.result.metadata.insert("tools".into(), tool_names(item));
        }
        _ => {}
    }
    out.builtin_results.push(r);
}

fn tool_names(item: &Value) -> Value {
    item["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str().map(|n| json!(n)))
        .collect()
}

pub(super) fn generated_image(part: Input, out: &mut ModelResponse) {
    let id = part.metadata.get("id").unwrap_or(&Value::Null);
    let mut r = record(id, "image_generation", json!({}));
    // The full bytes belong once to the corresponding response, not twice
    // in the same journal append.
    r.result.metadata = part.metadata.clone();
    r.result
        .metadata
        .insert("output_part".into(), json!(out.parts.len()));
    out.builtin_results.push(r);
    out.push_part(part);
}
