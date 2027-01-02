//! Hosted shell calls and outputs are distinct Responses items. Replay
//! only a verified pair. Never convert either endpoint into a local function.
use crate::{
    Settings,
    builtin::{record, select, text},
};
use ag2_core::{BinaryType, Error, Input, ModelResponse};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Execution {
    calls: HashMap<String, usize>,
    replay: Vec<Value>,
}

fn invalid() -> Error {
    Error::Provider("invalid hosted shell sequence".into())
}

fn identity(item: &Value) -> Result<&str, Error> {
    item["call_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(invalid)
}

fn replay_item(item: &Value) -> Option<Value> {
    let mut raw = select(item, &["type", "id", "status"]);
    match item["type"].as_str()? {
        "shell_call" => {
            raw.extend(select(item, &["call_id"]));
            raw.insert(
                "action".into(),
                Value::Object(select(
                    &item["action"],
                    &["commands", "max_output_length", "timeout_ms"],
                )),
            );
            if item["environment"]["type"] == "container_reference" {
                raw.insert(
                    "environment".into(),
                    Value::Object(select(&item["environment"], &["type", "container_id"])),
                );
            }
        }
        "shell_call_output" => {
            raw.extend(select(item, &["call_id", "max_output_length"]));
            let outputs = item["output"]
                .as_array()?
                .iter()
                .map(|o| Value::Object(select(o, &["stdout", "stderr", "outcome"])))
                .collect();
            raw.insert("output".into(), Value::Array(outputs));
        }
        "code_interpreter_call" => raw.extend(select(item, &["code", "container_id", "outputs"])),
        _ => return None,
    }
    Some(Value::Object(raw))
}

impl Execution {
    pub fn receive(
        &mut self,
        item: &Value,
        out: &mut ModelResponse,
        config: &Settings,
    ) -> Result<(), Error> {
        match item["type"].as_str() {
            Some("shell_call") => {
                let call_id = identity(item)?;
                let commands = item["action"]["commands"]
                    .as_array()
                    .filter(|parts| !parts.is_empty() && parts.iter().all(Value::is_string))
                    .ok_or_else(invalid)?;
                let mut action = record(&item["id"], "shell", json!({"commands":commands}));
                action.result.metadata = select(item, &["call_id", "status"]);
                action
                    .result
                    .metadata
                    .extend(select(&item["environment"], &["container_id"]));
                if self
                    .calls
                    .insert(call_id.into(), out.builtin_results.len())
                    .is_some()
                {
                    return Err(invalid());
                }
                out.builtin_results.push(action);
            }
            Some("shell_call_output") => {
                let i = self.calls.get(identity(item)?).ok_or_else(invalid)?;
                let action = &mut out.builtin_results[*i];
                if action.result.metadata.contains_key("outputs") {
                    return Err(invalid());
                }
                let mut outputs = Vec::new();
                for entry in item["output"].as_array().ok_or_else(invalid)? {
                    let outcome = &entry["outcome"];
                    if outcome["type"] != "timeout"
                        && !(outcome["type"] == "exit" && outcome["exit_code"].is_i64())
                    {
                        return Err(invalid());
                    }
                    text(action, &entry["stdout"]);
                    text(action, &entry["stderr"]);
                    outputs.push(Value::Object(select(
                        entry,
                        &["stdout", "stderr", "outcome"],
                    )));
                }
                action
                    .result
                    .metadata
                    .insert("outputs".into(), Value::Array(outputs));
                action
                    .result
                    .metadata
                    .insert("commands".into(), action.arguments["commands"].clone());
                action.result.metadata.extend(select(item, &["status"]));
            }
            Some("code_interpreter_call" | "code_execution_call") => {
                let mut action = record(
                    &item["id"],
                    "code_execution",
                    Value::Object(select(item, &["code"])),
                );
                action.result.metadata = select(item, &["status", "container_id"]);
                for output in item["outputs"].as_array().into_iter().flatten() {
                    match output["type"].as_str() {
                        Some("logs") => text(&mut action, &output["logs"]),
                        Some("image") => {
                            if let Some(uri) = output["url"].as_str() {
                                action.result.parts.push(Input::url(BinaryType::Image, uri));
                            }
                        }
                        _ => {}
                    }
                }
                out.builtin_results.push(action);
            }
            _ => {
                super::builtin::decode(item, out);
                return Ok(());
            }
        }
        if config.has_builtins()
            && let Some(v) = replay_item(item)
        {
            self.replay.push(v);
        }
        Ok(())
    }

    pub fn finish(self, out: &mut ModelResponse, incomplete: bool) -> Result<(), Error> {
        for i in self.calls.values() {
            let r = &mut out.builtin_results[*i];
            if !r.result.metadata.contains_key("outputs") {
                if !incomplete
                    && r.result
                        .metadata
                        .get("status")
                        .is_none_or(|s| s != "incomplete")
                {
                    return Err(invalid());
                }
                r.result
                    .metadata
                    .insert("status".into(), json!("incomplete"));
            }
        }
        if !self.replay.is_empty() {
            let mut items = Vec::new();
            restore(&mut items, &Value::Array(self.replay));
            if !items.is_empty() {
                out.metadata["openai_execution"] = Value::Array(items);
            }
        }
        Ok(())
    }
}

/// Apply the same pairing constraint when reading a saved conversation.
pub(super) fn restore(messages: &mut Vec<Value>, items: &Value) {
    let Some(items) = items.as_array() else {
        return;
    };
    let outputs: HashSet<_> = items
        .iter()
        .filter(|item| item["type"] == "shell_call_output" && item["output"].is_array())
        .filter_map(|item| identity(item).ok())
        .collect();
    let mut pending = HashSet::new();
    for item in items {
        if item["type"] == "shell_call"
            && !identity(item).is_ok_and(|id| outputs.contains(id) && pending.insert(id))
        {
            continue;
        }
        if item["type"] == "shell_call_output" && !identity(item).is_ok_and(|id| pending.remove(id))
        {
            continue;
        }
        if let Some(raw) = replay_item(item) {
            messages.push(raw);
        }
    }
}
