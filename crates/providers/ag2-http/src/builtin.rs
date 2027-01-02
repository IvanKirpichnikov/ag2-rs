//! Merge validated provider declarations with the current round's schema.
//! No request options or credentials are copied to the conversation.
use crate::Settings;
use ag2_core::{Error, ToolSchema, builtin::*};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Default)]
pub struct Declaration {
    /// Concrete wire declaration for a single endpoint.
    pub tool: Value,
    pub include: Option<&'static str>,
    pub server: Option<Value>,
    pub retrieval: Option<Value>,
    pub report_server_calls: bool,
    /// This operation cannot share a request with another server-side tool.
    pub exclusive: bool,
    pub defer: Vec<String>,
    pub client_refs: Vec<String>,
    pub server_refs: Vec<String>,
    pub alias: Option<&'static str>,
}

impl Declaration {
    pub fn new(tool: Value) -> Self {
        Self {
            tool,
            ..Self::default()
        }
    }
}

#[derive(Clone)]
pub(crate) struct Entry {
    name: &'static str,
    label: Option<String>,
    declaration: Declaration,
}

/// Opt in per concrete API. Other endpoints keep Provider's rejecting default.
#[macro_export]
macro_rules! builtin_tools {
    ($map:expr) => {
        fn builtin(
            mut self,
            tool: impl Into<ag2_core::builtin::BuiltinTool>,
        ) -> Result<Self, ag2_core::Error> {
            self.0.add_builtin(tool.into(), $map)?;
            Ok(self)
        }
    };
}

pub fn check(condition: bool, message: &'static str) -> Result<(), Error> {
    condition
        .then_some(())
        .ok_or_else(|| Error::Config(message.into()))
}

pub fn unsupported(api: &str, tool: &BuiltinTool) -> Error {
    Error::Config(format!("{api} does not support {}", tool.name()))
}

pub fn fields(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, v| !v.is_null() && !v.as_array().is_some_and(Vec::is_empty));
    }
    value
}

pub fn location(place: &Option<UserLocation>) -> Option<Value> {
    place.as_ref().map(|p| {
        fields(
            json!({"type":"approximate","city":p.city,"country":p.country,
        "region":p.region,"timezone":p.timezone}),
        )
    })
}

pub fn names(list: &[String]) -> Result<(), Error> {
    check(
        list.iter().all(|n| !n.trim().is_empty() && n.trim() == n)
            && list.iter().collect::<BTreeSet<_>>().len() == list.len(),
        "empty or duplicate tool option",
    )
}

pub fn domains(allowed: &[String], blocked: &[String]) -> Result<(), Error> {
    check(
        allowed.is_empty() || blocked.is_empty(),
        "allowed and blocked domains conflict",
    )?;
    names(allowed)?;
    names(blocked)?;
    check(
        allowed
            .iter()
            .chain(blocked)
            .all(|s| !s.contains(['/', ':', '?', '#', '@']) && !s.contains(char::is_whitespace)),
        "expected domain names without URL schemes or paths",
    )
}

fn mcp(server: &McpServerTool) -> Result<(), Error> {
    use reqwest::header::{HeaderName, HeaderValue};
    check(
        reqwest::Url::parse(&server.server_url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        }),
        "MCP requires an HTTPS URL without userinfo or a fragment",
    )?;
    check(
        !server.server_label.is_empty()
            && server
                .server_label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "invalid MCP server label",
    )?;
    names(&server.allowed_tools)?;
    names(&server.blocked_tools)?;
    check(
        server.allowed_tools.is_empty() || server.blocked_tools.is_empty(),
        "MCP tool filters conflict",
    )?;
    let mut keys = BTreeSet::new();
    for (name, value) in &server.headers {
        check(
            keys.insert(name.to_ascii_lowercase())
                && HeaderName::from_bytes(name.as_bytes()).is_ok()
                && HeaderValue::from_str(value).is_ok(),
            "invalid or duplicate MCP header",
        )?;
    }
    if let Some(token) = &server.authorization_token {
        check(
            !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
            "invalid MCP authorization token",
        )?;
    }
    Ok(())
}

impl Settings {
    pub fn add_builtin(
        &mut self,
        tool: BuiltinTool,
        map: impl FnOnce(BuiltinTool) -> Result<Declaration, Error>,
    ) -> Result<(), Error> {
        let name = tool.name();
        let mut label = None;
        match &tool {
            BuiltinTool::Mcp(m) => {
                mcp(m)?;
                label = Some(m.server_label.clone());
            }
            BuiltinTool::WebSearch(w) => {
                domains(&w.allowed_domains, &w.blocked_domains)?;
                check(w.max_uses != Some(0), "max_uses must be positive")?;
            }
            BuiltinTool::WebFetch(w) => {
                domains(&w.allowed_domains, &w.blocked_domains)?;
                check(
                    w.max_uses != Some(0) && w.max_content_tokens != Some(0),
                    "web fetch limits must be positive",
                )?;
            }
            BuiltinTool::ToolSearch(s) => {
                names(&s.defer)?;
                check(
                    !s.defer.is_empty(),
                    "tool search requires functions to defer",
                )?;
            }
            _ => {}
        }
        check(
            !self
                .builtins
                .iter()
                .any(|entry| entry.name == name && entry.label == label),
            "duplicate builtin or MCP server",
        )?;
        let declaration = map(tool)?;
        check(
            self.builtins.is_empty()
                || (!declaration.exclusive
                    && self
                        .builtins
                        .iter()
                        .all(|other| !other.declaration.exclusive)),
            "incompatible hosted tools",
        )?;
        self.builtins.push(Entry {
            name,
            label,
            declaration,
        });
        Ok(())
    }

    pub fn has_builtins(&self) -> bool {
        !self.builtins.is_empty()
    }

    pub fn has_builtin(&self, name: &str) -> bool {
        self.builtins.iter().any(|entry| entry.name == name)
    }

    /// Check references after dynamic tools have been selected, before auth or HTTP.
    pub fn apply_builtins(&self, body: &mut Value, functions: &[ToolSchema]) -> Result<(), Error> {
        if self.builtins.is_empty() {
            return Ok(());
        }
        check(
            ["tools", "mcp_servers", "toolConfig", "tool_config"]
                .iter()
                .all(|key| self.extra_body.get(key).is_none()),
            "extra_body cannot replace hosted tool declarations or policy",
        )?;
        let local = |name: &str| functions.iter().any(|f| f.name == name);
        let remote = |name: &str| {
            self.builtins
                .iter()
                .any(|e| e.name == name || e.declaration.alias == Some(name))
        };
        let mut tools = body["tools"].take().as_array().cloned().unwrap_or_default();
        let mut servers = Vec::new();
        for entry in &self.builtins {
            let d = &entry.declaration;
            check(
                !local(entry.name) && !d.alias.is_some_and(local),
                "local and hosted tool names conflict",
            )?;
            check(
                d.client_refs.iter().all(|n| local(n)) && d.server_refs.iter().all(|n| remote(n)),
                "web fetch policy names an undeclared source",
            )?;
            for name in &d.defer {
                let function = tools
                    .iter_mut()
                    .find(|f| f["name"] == *name && local(name))
                    .ok_or_else(|| {
                        Error::Config("tool search references an undeclared function".into())
                    })?;
                function["defer_loading"] = json!(true);
            }
            if let Some(server) = &d.server {
                servers.push(server.clone());
            }
            if let Some(retrieval) = &d.retrieval {
                body["toolConfig"]["retrievalConfig"] = retrieval.clone();
            }
            if d.report_server_calls && !functions.is_empty() {
                body["toolConfig"]["includeServerSideToolInvocations"] = json!(true);
            }
            tools.push(d.tool.clone());
        }
        if !servers.is_empty() {
            body["mcp_servers"] = Value::Array(servers);
        }
        body["tools"] = Value::Array(tools);
        Ok(())
    }

    pub(crate) fn merge_includes(&self, body: &mut Value, original: &Value) -> Result<(), Error> {
        if !self.has_builtins()
            || original.is_null()
                && self
                    .builtins
                    .iter()
                    .all(|e| e.declaration.include.is_none())
        {
            return Ok(());
        }
        let mut include = original.as_array().cloned().unwrap_or_default();
        if let Some(extra) = body.get("include") {
            let items = extra
                .as_array()
                .ok_or_else(|| Error::Config("expected include array".into()))?;
            for item in items {
                check(item.is_string(), "expected include string")?;
                if !include.contains(item) {
                    include.push(item.clone());
                }
            }
        }
        for item in self.builtins.iter().filter_map(|e| e.declaration.include) {
            if !include.iter().any(|v| v == item) {
                include.push(json!(item));
            }
        }
        body["include"] = Value::Array(include);
        Ok(())
    }
}
pub fn record(id: &Value, name: &str, arguments: Value) -> BuiltinResult {
    let id = id
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(crate::new_call_id);
    BuiltinResult::new(id, name, arguments)
}

/// Whitelist output fields. In particular never journal an echoed MCP
/// declaration, which can include authorization headers.
pub fn select(data: &Value, keys: &[&str]) -> serde_json::Map<String, Value> {
    keys.iter()
        .filter_map(|&k| {
            data.get(k)
                .filter(|v| !v.is_null())
                .map(|v| (k.to_owned(), v.clone()))
        })
        .collect()
}
pub fn url(target: &mut BuiltinResult, uri: &Value) {
    if let Some(uri) = uri.as_str().filter(|s| !s.trim().is_empty()) {
        target
            .result
            .parts
            .push(ag2_core::Input::url(ag2_core::BinaryType::Binary, uri));
    }
}
pub fn text(target: &mut BuiltinResult, text: &Value) {
    if let Some(text) = text.as_str().filter(|s| !s.is_empty()) {
        target.result.parts.push(ag2_core::Input::text(text));
    }
}
pub fn arguments(raw: &Value) -> Value {
    match raw {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| raw.clone()),
        Value::Null => json!({}),
        v => v.clone(),
    }
}
