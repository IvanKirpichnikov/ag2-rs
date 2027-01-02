use ag2_core::{Error, builtin::*};
use ag2_http::builtin::{Declaration, check, fields, location, names, unsupported};
use serde_json::{Value, json};

pub fn map(tool: BuiltinTool) -> Result<Declaration, Error> {
    Ok(match tool {
        BuiltinTool::CodeExecution(CodeExecutionTool::Auto) => {
            code(CodeExecutionVersion::V20250825)
        }
        BuiltinTool::CodeExecution(CodeExecutionTool::Anthropic(version)) => code(version),
        BuiltinTool::WebSearch(w) => {
            check(
                w.search_context_size.is_none(),
                "Anthropic does not support web search context size",
            )?;
            Declaration::new(fields(
                json!({"type":w.version.unwrap_or(WebSearchVersion::V20250305),"name":"web_search",
                "max_uses":w.max_uses,"user_location":location(&w.user_location),"allowed_domains":w.allowed_domains,"blocked_domains":w.blocked_domains}),
            ))
        }
        BuiltinTool::WebFetch(w) => fetch(w)?,
        BuiltinTool::Mcp(m) => {
            check(
                m.headers.is_empty() && m.server_description.is_none(),
                "Anthropic MCP does not support headers or descriptions",
            )?;
            let server = fields(
                json!({"type":"url","name":m.server_label,"url":m.server_url,"authorization_token":m.authorization_token}),
            );
            let mut tool = json!({"type":"mcp_toolset","mcp_server_name":m.server_label});
            if !m.allowed_tools.is_empty() {
                tool["default_config"] = json!({"enabled":false});
            }
            for (list, enabled) in [(m.allowed_tools, true), (m.blocked_tools, false)] {
                for name in list {
                    tool["configs"][name] = json!({"enabled":enabled});
                }
            }
            Declaration {
                server: Some(server),
                ..Declaration::new(tool)
            }
        }
        BuiltinTool::ToolSearch(s) => {
            let name = match s.mode {
                ToolSearchMode::Regex => "tool_search_tool_regex",
                ToolSearchMode::Bm25 => "tool_search_tool_bm25",
            };
            Declaration {
                defer: s.defer,
                alias: Some(name),
                ..Declaration::new(json!({"type":format!("{name}_20251119"),"name":name}))
            }
        }
        _ => return Err(unsupported("Anthropic", &tool)),
    })
}

fn code(version: CodeExecutionVersion) -> Declaration {
    Declaration::new(json!({"name":"code_execution","type":version}))
}

fn fetch(w: WebFetchTool) -> Result<Declaration, Error> {
    let v = w.version.unwrap_or(WebFetchVersion::V20250910);
    check(
        w.use_cache.is_none() || v >= WebFetchVersion::V20260309,
        "use_cache requires web_fetch_20260309 or later",
    )?;
    check(
        w.response_inclusion.is_none() || v >= WebFetchVersion::V20260318,
        "response_inclusion requires web_fetch_20260318 or later",
    )?;
    let mut d = Declaration::new(fields(
        json!({"type":v,"name":"web_fetch","max_uses":w.max_uses,
        "allowed_domains":w.allowed_domains,"blocked_domains":w.blocked_domains,
        "citations":w.citations.map(|enabled|json!({"enabled":enabled})), "max_content_tokens":w.max_content_tokens,
        "strict":w.strict,"use_cache":w.use_cache,"response_inclusion":w.response_inclusion}),
    ));
    if let Some(policy) = w.url_sources {
        let sources = fields(json!({
            "user_input":policy.user_input.map(|s|json!({"type":s})),
            "client_tool_results":source(policy.client_tool_results,&mut d.client_refs)?,
            "server_tool_results":source(policy.server_tool_results,&mut d.server_refs)?,
        }));
        if sources != json!({}) {
            d.tool["url_sources"] = sources;
        }
    }
    Ok(d)
}

fn source(source: Option<ToolResultSources>, refs: &mut Vec<String>) -> Result<Value, Error> {
    use ToolResultSources::*;
    let (kind, list) = match source {
        Some(Only(list)) => ("only", list),
        Some(Except(list)) => ("except", list),
        Some(All) => return Ok(json!({"type":"all"})),
        Some(None) => return Ok(json!({"type":"none"})),
        Option::None => return Ok(Value::Null),
    };
    names(&list)?;
    check(!list.is_empty(), "web fetch policy requires source names")?;
    *refs = list;
    let tools: Vec<_> = refs
        .iter()
        .map(|name| json!({"type":"tool_reference","name":name}))
        .collect();
    Ok(json!({"type":kind,"tools":tools}))
}
use ag2_core::{BinaryType, Input, ModelResponse};
use ag2_http::builtin::{record, select, text, url};
use std::collections::BTreeMap;

fn name(block: &Value) -> Option<&'static str> {
    match block["type"].as_str()? {
        "server_tool_use" => match block["name"].as_str()? {
            "code_execution" | "bash_code_execution" | "text_editor_code_execution" => {
                Some("code_execution")
            }
            "web_search" => Some("web_search"),
            "web_fetch" => Some("web_fetch"),
            "tool_search_tool_regex" | "tool_search_tool_bm25" => Some("tool_search"),
            _ => None,
        },
        "code_execution_tool_result"
        | "bash_code_execution_tool_result"
        | "text_editor_code_execution_tool_result" => Some("code_execution"),
        "web_search_tool_result" => Some("web_search"),
        "web_fetch_tool_result" => Some("web_fetch"),
        "tool_search_tool_result" => Some("tool_search"),
        "mcp_tool_use" | "mcp_tool_result" => Some("mcp_server"),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Hosted {
    pending: BTreeMap<String, usize>,
    blocks: Vec<Value>,
}
fn native(block: &Value) -> Value {
    Value::Object(select(
        block,
        &[
            "type",
            "id",
            "name",
            "input",
            "server_name",
            "tool_use_id",
            "content",
            "is_error",
            "caller",
        ],
    ))
}

impl Hosted {
    pub fn receive(
        &mut self,
        mut item: Value,
        partial: String,
        out: &mut ModelResponse,
    ) -> Result<(), Error> {
        let Some(name) = name(&item) else {
            return Ok(());
        };
        let malformed = || Error::Provider("invalid Anthropic server tool sequence".into());
        if matches!(
            item["type"].as_str(),
            Some("server_tool_use" | "mcp_tool_use")
        ) {
            if !partial.is_empty() {
                item["input"] = serde_json::from_str(&partial).map_err(|_| malformed())?;
            }
            let mut r = record(&item["id"], name, item["input"].clone());
            if !item["id"].is_string() || out.builtin_results.iter().any(|a| a.id == r.id) {
                return Err(malformed());
            }
            if name == "mcp_server" {
                r.result
                    .metadata
                    .insert("tool".into(), item["name"].clone());
                r.result
                    .metadata
                    .insert("server_label".into(), item["server_name"].clone());
            }
            self.pending.insert(r.id.clone(), out.builtin_results.len());
            out.builtin_results.push(r);
        } else {
            let parent = item["tool_use_id"].as_str().ok_or_else(malformed)?;
            // A result can follow a pause_turn in a separate response.
            let r = if let Some(index) = self.pending.remove(parent) {
                let r = &mut out.builtin_results[index];
                if r.name != name {
                    return Err(malformed());
                }
                r
            } else {
                if out.builtin_results.iter().any(|a| a.id == parent) {
                    return Err(malformed());
                }
                out.builtin_results
                    .push(BuiltinResult::new(parent, name, json!({})));
                out.builtin_results.last_mut().unwrap()
            };
            result(r, &item)?;
        }
        self.blocks.push(json!({"index":out.parts.len()+out.tool_calls.len()+self.blocks.len(),"block":native(&item)}));
        Ok(())
    }
    pub fn finish(self, out: &mut ModelResponse) {
        for i in self.pending.values() {
            out.builtin_results[*i]
                .result
                .metadata
                .insert("status".into(), json!("pending"));
        }
        if !self.blocks.is_empty() {
            out.metadata["anthropic_server_blocks"] = Value::Array(self.blocks);
        }
    }
}

fn result(r: &mut BuiltinResult, item: &Value) -> Result<(), Error> {
    let c = &item["content"];
    if c["error_code"].is_string() || item["is_error"] == true {
        r.result.metadata.extend(select(c, &["type", "error_code"]));
        r.result.metadata.insert("error".into(), json!(true));
        return Ok(());
    }
    match r.name.as_str() {
        "code_execution" => {
            text(r, &c["stdout"]);
            text(r, &c["stderr"]);
            text(r, &c["content"]);
            if let Some(lines) = c["lines"].as_array() {
                let text = lines
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    r.result.parts.push(Input::text(text));
                }
            }
            for file in c["content"].as_array().into_iter().flatten() {
                if let Some(id) = file["file_id"].as_str() {
                    ag2_http::resource_id(id)?;
                    r.result.parts.push(Input::file_id(id, None));
                }
            }
            r.result.metadata.extend(select(
                c,
                &[
                    "return_code",
                    "type",
                    "file_type",
                    "is_file_update",
                    "start_line",
                    "num_lines",
                    "total_lines",
                    "old_start",
                    "old_lines",
                    "new_start",
                    "new_lines",
                ],
            ));
            if c["type"] == "encrypted_code_execution_result" {
                r.result.metadata.insert("encrypted".into(), json!(true));
            }
        }
        "web_search" => {
            for source in c.as_array().into_iter().flatten() {
                if let Some(uri) = source["url"].as_str().filter(|s| !s.is_empty()) {
                    let mut part = Input::url(BinaryType::Binary, uri);
                    part.metadata = select(source, &["title", "page_age"]);
                    r.result.parts.push(part);
                }
            }
            r.result
                .metadata
                .insert("count".into(), json!(r.result.parts.len()));
        }
        "web_fetch" => {
            url(r, &c["url"]);
            let doc = &c["content"];
            r.result.metadata.extend(select(doc, &["title"]));
            r.result.metadata.extend(select(c, &["retrieved_at"]));
            let src = &doc["source"];
            if src["type"] == "text" {
                text(r, &src["data"]);
            }
            if src["type"] == "base64" && src["media_type"] == "application/pdf" {
                r.result.parts.push(Input::from_base64(
                    "application/pdf",
                    src["data"].as_str().unwrap_or_default(),
                )?);
            }
        }
        "tool_search" => {
            let names: Vec<_> = c["tool_references"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["tool_name"].as_str())
                .collect();
            if !names.is_empty() {
                r.result.parts.push(Input::text(names.join(", ")));
            }
            r.result
                .metadata
                .insert("tool_references".into(), json!(names));
        }
        "mcp_server" => {
            text(r, c);
            for v in c.as_array().into_iter().flatten() {
                text(r, &v["text"]);
                if let Some(data) = v["source"]["data"].as_str()
                    && let Some(mime) = v["source"]["media_type"].as_str()
                {
                    r.result.parts.push(Input::from_base64(mime, data)?);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn restore(blocks: &mut Vec<Value>, metadata: &Value, offset: usize) {
    for entry in metadata["anthropic_server_blocks"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if name(&entry["block"]).is_some()
            && let Some(i) = entry["index"]
                .as_u64()
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| i.checked_add(offset))
                .filter(|i| *i <= blocks.len())
        {
            blocks.insert(i, native(&entry["block"]));
        }
    }
}
