//! Output indices, item IDs and tool call IDs are separate identities.
use crate::{Settings, tool_call};
use ag2_core::{Error, Input, ToolCall};
use serde_json::Value;
use std::collections::BTreeMap;

/// Optional on some frames, immutable once present.
pub(super) fn identify(saved: &mut String, value: &Value, config: &Settings) -> Result<(), Error> {
    if value.is_null() {
        return Ok(());
    }
    let next = value
        .as_str()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| config.error("invalid output identity"))?;
    if saved.is_empty() {
        saved.push_str(next);
    } else if saved != next {
        return Err(config.error("conflicting output identity"));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Fragment {
    pub value: String,
    done: bool,
}
impl Fragment {
    pub fn delta(&mut self, value: &Value, config: &Settings) -> Result<(), Error> {
        if self.done {
            return Err(config.error("delta after completed output"));
        }
        let text = value
            .as_str()
            .ok_or_else(|| config.error("invalid output delta"))?;
        self.value.push_str(text);
        Ok(())
    }

    /// A snapshot can fill a missing suffix, but cannot rewrite a received
    /// prefix or extend a field that was already declared complete.
    pub fn snapshot(&mut self, text: &str, done: bool, config: &Settings) -> Result<(), Error> {
        let suffix = text
            .strip_prefix(&self.value)
            .filter(|s| !self.done || s.is_empty())
            .ok_or_else(|| config.error("inconsistent output stream"))?;
        self.value.push_str(suffix);
        self.done |= done;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Function {
    id: String,
    name: String,
    arguments: Fragment,
    has_arguments: bool,
}

impl Function {
    pub fn update(&mut self, item: &Value, done: bool, config: &Settings) -> Result<(), Error> {
        identify(&mut self.id, &item["call_id"], config)?;
        identify(&mut self.name, &item["name"], config)?;
        if item["type"] == "response.function_call_arguments.delta" {
            let from_start = self.arguments.value.is_empty();
            self.arguments.delta(&item["delta"], config)?;
            self.has_arguments |= from_start && !self.arguments.value.is_empty();
            return Ok(());
        }
        if let Some(raw) = item.get("arguments") {
            let text = raw
                .as_str()
                .ok_or_else(|| config.error("invalid function arguments"))?;
            self.arguments.snapshot(text, done, config)?;
            self.has_arguments |= done;
        } else if done {
            return Err(config.error("missing completed function arguments"));
        }
        if done && item["status"].as_str().is_some_and(|s| s != "completed") {
            return Err(config.error("incomplete function call"));
        }
        Ok(())
    }

    pub fn finish(self, config: &Settings) -> Result<ToolCall, Error> {
        // Some compatible servers omit fully streamed calls from the last
        // snapshot. An announcement by itself is never a completed call.
        if !self.has_arguments {
            return Err(config.error("unconfirmed function call"));
        }
        tool_call(&self.id, &self.name, Value::String(self.arguments.value))
    }
}

#[derive(Default)]
pub(super) struct Text {
    pub text: Fragment,
    pub sent: usize,
    pub annotations: Option<Value>,
}

impl Text {
    pub fn into_input(self) -> Input {
        let mut input = Input::text(self.text.value);
        if let Some(annotations) = self.annotations {
            input.metadata.insert("annotations".into(), annotations);
        }
        input
    }
}

/// An announcement may omit identifiers. Once observed, IDs and the
/// completed execution payload may never be rewritten by a later snapshot.
#[derive(Default)]
pub(super) struct Hosted {
    name: String,
    call_id: String,
    server_label: String,
    container_id: String,
    pub done: Option<Value>,
}

impl Hosted {
    pub fn update(&mut self, item: &Value, done: bool, config: &Settings) -> Result<(), Error> {
        identify(&mut self.name, &item["name"], config)?;
        identify(&mut self.call_id, &item["call_id"], config)?;
        identify(&mut self.server_label, &item["server_label"], config)?;
        identify(&mut self.container_id, &item["container_id"], config)?;
        if !done {
            return Ok(());
        }
        if let Some(first) = &self.done {
            let keys: &[&str] = match item["type"].as_str() {
                Some("shell_call") => &["action", "environment", "status"],
                Some("shell_call_output") => &["output", "status"],
                Some("code_interpreter_call" | "code_execution_call") => {
                    &["code", "outputs", "status"]
                }
                Some("mcp_call") => &["arguments", "output", "status"],
                _ => &[],
            };
            for key in keys {
                if !first[key].is_null() && first[key] != item[key] {
                    return Err(config.error("contradictory completed server action"));
                }
            }
        }
        let mut final_item = item.clone();
        for (key, value) in [
            ("call_id", &self.call_id),
            ("name", &self.name),
            ("server_label", &self.server_label),
            ("container_id", &self.container_id),
        ] {
            if !value.is_empty() && final_item[key].is_null() {
                final_item[key] = Value::String(value.clone());
            }
        }
        self.done = Some(final_item);
        Ok(())
    }
}

pub(super) enum Item {
    Message(BTreeMap<u64, Text>),
    Image(Option<Input>),
    Function(Function),
    Reasoning(Value),
    Hosted(String, Hosted),
    Other(String),
}

impl Item {
    pub fn new(kind: &str) -> Self {
        match kind {
            "message" => Self::Message(BTreeMap::new()),
            "image_generation_call" => Self::Image(None),
            "function_call" => Self::Function(Function::default()),
            "reasoning" => Self::Reasoning(Value::Null),
            "web_search_call"
            | "x_search_call"
            | "file_search_call"
            | "mcp_call"
            | "mcp_list_tools"
            | "tool_search_call"
            | "tool_search_output"
            | "shell_call"
            | "shell_call_output"
            | "code_interpreter_call"
            | "code_execution_call" => Self::Hosted(kind.into(), Hosted::default()),
            other => Self::Other(other.into()),
        }
    }

    pub fn kind(&self) -> &str {
        match self {
            Self::Message(_) => "message",
            Self::Image(_) => "image_generation_call",
            Self::Function(_) => "function_call",
            Self::Reasoning(_) => "reasoning",
            Self::Other(name) | Self::Hosted(name, _) => name,
        }
    }
}
