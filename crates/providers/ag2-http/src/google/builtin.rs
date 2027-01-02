use crate::builtin::{Declaration, check, fields, names, unsupported};
use ag2_core::{Error, builtin::*};
use serde_json::json;

pub fn gemini(tool: BuiltinTool) -> Result<Declaration, Error> {
    map(tool, false)
}
pub fn vertex(tool: BuiltinTool) -> Result<Declaration, Error> {
    map(tool, true)
}
fn map(tool: BuiltinTool, vertex: bool) -> Result<Declaration, Error> {
    let mut declaration = match tool {
        BuiltinTool::CodeExecution(CodeExecutionTool::Auto) => {
            Declaration::new(json!({"codeExecution":{}}))
        }
        BuiltinTool::WebSearch(w) => {
            check(
                w.version.is_none()
                    && w.max_uses.is_none()
                    && w.search_context_size.is_none()
                    && w.user_location.is_none()
                    && w.allowed_domains.is_empty()
                    && (vertex || w.blocked_domains.is_empty()),
                "Google Search accepts only excluded domains on Vertex AI and no filters on Gemini",
            )?;
            Declaration::new(
                json!({"googleSearch":fields(json!({"excludeDomains":w.blocked_domains}))}),
            )
        }
        BuiltinTool::WebFetch(w) => {
            check(
                w == WebFetchTool::default(),
                "URL context takes no web fetch options",
            )?;
            Declaration::new(json!({"urlContext":{}}))
        }
        BuiltinTool::FileSearch(FileSearchTool::Gemini {
            store_names,
            max_num_results,
            metadata_filter,
        }) if !vertex => {
            names(&store_names)?;
            check(
                !store_names.is_empty()
                    && max_num_results != Some(0)
                    && metadata_filter
                        .as_ref()
                        .is_none_or(|s| !s.trim().is_empty()),
                "invalid Gemini file search stores, filter or limit",
            )?;
            Declaration {
                exclusive: true,
                ..Declaration::new(
                    json!({"fileSearch":fields(json!({"fileSearchStoreNames":store_names,
                "topK":max_num_results,"metadataFilter":metadata_filter}))}),
                )
            }
        }
        BuiltinTool::GoogleMaps(m) => {
            check(
                m.location.is_some() || m.language_code.is_none(),
                "Maps language requires a location",
            )?;
            let mut d = Declaration::new(
                json!({"googleMaps":fields(json!({"enableWidget":m.enable_widget.then_some(true)}))}),
            );
            if let Some((lat, lng)) = m.location {
                check(
                    (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lng),
                    "invalid Maps coordinates",
                )?;
                d.retrieval = Some(fields(
                    json!({"latLng":{"latitude":lat,"longitude":lng},"languageCode":m.language_code}),
                ));
            }
            d
        }
        _ => {
            return Err(unsupported(
                if vertex { "Vertex AI" } else { "Gemini" },
                &tool,
            ));
        }
    };
    declaration.report_server_calls = !vertex;
    Ok(declaration)
}
use crate::builtin::{arguments, record, select};
use ag2_core::{BinaryType, Input, ModelResponse};
use serde_json::Value;

/// Candidate metadata can arrive after all text or in a separate SSE frame.
#[derive(Default)]
pub(super) struct Hosted {
    grounding: Value,
    urls: Value,
    parts: Vec<Value>,
    pending_code: Option<usize>,
}

fn operation(block: &Value) -> Option<&'static str> {
    match block["toolType"].as_str()? {
        "GOOGLE_SEARCH_WEB" | "GOOGLE_SEARCH_IMAGE" => Some("web_search"),
        "GOOGLE_MAPS" => Some("google_maps"),
        "URL_CONTEXT" => Some("web_fetch"),
        "FILE_SEARCH" => Some("file_search"),
        _ => None,
    }
}

const SERVER_FIELDS: &[&str] = &[
    "toolCall",
    "toolResponse",
    "executableCode",
    "codeExecutionResult",
    "thoughtSignature",
];

impl Hosted {
    fn save(&mut self, part: &Value, out: &ModelResponse) {
        self.parts.push(
            json!({"index":out.parts.len()+out.tool_calls.len()+self.parts.len(),
            "part":select(part,SERVER_FIELDS)}),
        );
    }
    pub fn candidate(&mut self, candidate: &Value) {
        for (src, dest) in [
            ("groundingMetadata", &mut self.grounding),
            ("urlContextMetadata", &mut self.urls),
        ] {
            if let Some(fields) = candidate[src].as_object() {
                for (key, value) in fields {
                    dest[key] = value.clone();
                }
            }
        }
    }

    pub fn part(&mut self, part: &Value, out: &mut ModelResponse) -> Result<bool, Error> {
        let code = &part["executableCode"];
        let result = &part["codeExecutionResult"];
        if code.is_object() || result.is_object() {
            let malformed = || Error::Provider("inconsistent Google code execution result".into());
            if ["toolCall", "toolResponse", "functionCall"]
                .iter()
                .any(|key| part[key].is_object())
                || code.is_object() && result.is_object()
            {
                return Err(malformed());
            }
            if code.is_object() {
                if self.pending_code.is_some() || !code["code"].is_string() {
                    return Err(malformed());
                }
                self.pending_code = Some(out.builtin_results.len());
                out.builtin_results.push(record(
                    &Value::Null,
                    "code_execution",
                    Value::Object(select(code, &["code", "language"])),
                ));
            } else {
                let i = self.pending_code.take().ok_or_else(malformed)?;
                let action = &mut out.builtin_results[i];
                crate::builtin::text(action, &result["output"]);
                action.result.metadata.extend(select(result, &["outcome"]));
            }
            self.save(part, out);
            return Ok(true);
        }
        let call = &part["toolCall"];
        let response = &part["toolResponse"];
        if !call.is_object() && !response.is_object() {
            return Ok(false);
        }
        if part["functionCall"].is_object() || call.is_object() && response.is_object() {
            return Err(Error::Provider("ambiguous Google server tool part".into()));
        }
        let block = if call.is_object() { call } else { response };
        let Some(name) = operation(block) else {
            return Ok(true);
        };
        let prev = out.builtin_results.iter_mut().rev().find(|r| {
            r.name == name
                && block["id"].as_str().map_or_else(
                    || !r.result.metadata.contains_key("response"),
                    |id| r.id == id,
                )
        });
        if response.is_object()
            && let Some(prev) = prev
        {
            prev.result
                .metadata
                .insert("response".into(), response["response"].clone());
        } else {
            let mut action = record(&block["id"], name, arguments(&call["args"]));
            if response.is_object() {
                action
                    .result
                    .metadata
                    .insert("response".into(), response["response"].clone());
            }
            out.builtin_results.push(action);
        }
        self.save(part, out);
        Ok(true)
    }

    pub fn finish(self, out: &mut ModelResponse) -> Result<(), Error> {
        if self.pending_code.is_some() {
            return Err(Error::Provider(
                "missing Google code execution result".into(),
            ));
        }
        if !self.parts.is_empty() {
            out.metadata["gemini_server_parts"] = Value::Array(self.parts);
        }
        let g = &self.grounding;
        for (kind, name, query_key) in [
            ("web", "web_search", "webSearchQueries"),
            ("maps", "google_maps", "googleMapsQueries"),
            ("retrievedContext", "file_search", "retrievalQueries"),
            ("url", "web_fetch", ""),
        ] {
            let mut parts = Vec::new();
            if kind == "url" {
                for entry in self.urls["urlMetadata"].as_array().into_iter().flatten() {
                    if let Some(url) = entry["retrievedUrl"].as_str().filter(|s| !s.is_empty()) {
                        let mut input = Input::url(BinaryType::Binary, url);
                        input.metadata = select(entry, &["urlRetrievalStatus"]);
                        parts.push(input);
                    }
                }
            } else {
                for chunk in g["groundingChunks"].as_array().into_iter().flatten() {
                    let source = &chunk[kind];
                    let mut part =
                        if let Some(text) = source["text"].as_str().filter(|s| !s.is_empty()) {
                            Input::text(text)
                        } else if let Some(uri) = source["uri"].as_str().filter(|s| !s.is_empty()) {
                            Input::url(BinaryType::Binary, uri)
                        } else {
                            continue;
                        };
                    part.metadata = select(source, &["title", "domain"]);
                    for (src, key) in [
                        ("placeId", "place_id"),
                        ("documentName", "document_name"),
                        ("fileSearchStore", "file_search_store"),
                        ("pageNumber", "page_number"),
                    ] {
                        if let Some(v) = source.get(src) {
                            part.metadata.insert(key.into(), v.clone());
                        }
                    }
                    if source["text"].is_string() && source["uri"].is_string() {
                        part.metadata.insert("uri".into(), source["uri"].clone());
                    }
                    parts.push(part);
                }
            }
            let queries = &g[query_key];
            if parts.is_empty() && !queries.as_array().is_some_and(|v| !v.is_empty()) {
                continue;
            }
            let action = if let Some(r) = out
                .builtin_results
                .iter_mut()
                .rev()
                .find(|r| r.name == name)
            {
                r
            } else {
                let args = if queries.is_array() {
                    json!({"queries":queries})
                } else {
                    json!({})
                };
                out.builtin_results.push(record(&Value::Null, name, args));
                out.builtin_results.last_mut().unwrap()
            };
            action.result.parts.extend(parts);
            if queries.is_array() {
                action
                    .result
                    .metadata
                    .insert("queries".into(), queries.clone());
            }
            if kind == "maps" {
                action
                    .result
                    .metadata
                    .extend(select(g, &["googleMapsWidgetContextToken"]));
            }
        }
        if g.is_object() {
            out.metadata["grounding"] = Value::Object(select(
                g,
                &["groundingSupports", "searchEntryPoint", "retrievalMetadata"],
            ));
        }
        Ok(())
    }
}

pub(super) fn restore(parts: &mut Vec<Value>, metadata: &Value) {
    for saved in metadata["gemini_server_parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let part = &saved["part"];
        if (operation(&part["toolCall"]).is_some()
            || operation(&part["toolResponse"]).is_some()
            || part["executableCode"].is_object()
            || part["codeExecutionResult"].is_object())
            && let Some(i) = saved["index"]
                .as_u64()
                .and_then(|i| usize::try_from(i).ok())
                .filter(|i| *i <= parts.len())
        {
            parts.insert(i, Value::Object(select(part, SERVER_FIELDS)));
        }
    }
}
