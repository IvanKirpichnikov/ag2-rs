use super::SkillError::{self, InvalidMetadata};
use crate::local_fs::component;
use serde_json::Value;
use std::io::BufRead;

const HEADER_LIMIT: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub license: Option<String>,
    pub compatibility: Option<String>,
}

fn yaml(block: &str) -> Result<Value, SkillError> {
    let parse = |s: &str| {
        let options = serde_saphyr::options! {
            budget: serde_saphyr::budget! {
                max_documents: 1, max_depth: 24, max_nodes: 4096,
                max_total_scalar_bytes: HEADER_LIMIT, max_aliases: 0,
            },
        };
        serde_saphyr::from_str_with_options::<Value>(s, options)
    };
    if let Ok(value) = parse(block) {
        return Ok(value);
    }
    // AG2 recovers common unquoted descriptions like "Use when: a report is due".
    let mut fixed = String::new();
    for line in block.lines() {
        if let Some((key, value)) = line.split_once(": ")
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            && value.contains(": ")
            && !value
                .trim_start()
                .starts_with(['"', '\'', '>', '|', '[', '{', '&', '*', '!'])
        {
            fixed.push_str(key);
            fixed.push_str(": ");
            fixed.push_str(&Value::String(value.trim().to_owned()).to_string());
        } else {
            fixed.push_str(line);
        }
        fixed.push('\n');
    }
    parse(&fixed).map_err(|_| InvalidMetadata)
}

fn optional_text(raw: &Value, key: &str) -> Result<Option<String>, SkillError> {
    match &raw[key] {
        Value::Null => Ok(None),
        Value::Number(v) if key == "version" => Ok(Some(v.to_string())),
        Value::String(s) => Ok(Some(s.trim().to_owned())),
        _ => Err(InvalidMetadata),
    }
}

fn strict_name(name: &str) -> bool {
    name.len() <= 64
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

impl SkillMetadata {
    /// Consume only the YAML header, leaving the Markdown body for activation.
    pub(super) fn read(
        reader: &mut impl BufRead,
        folder: &str,
        strict: bool,
    ) -> Result<Self, SkillError> {
        use std::io::Read;
        let mut header = reader.take((HEADER_LIMIT + 1) as u64);
        let mut line = String::new();
        header.read_line(&mut line).map_err(|_| InvalidMetadata)?;
        if line.trim_start_matches('\u{feff}').trim_end() != "---" {
            return Err(InvalidMetadata);
        }
        let mut block = String::new();
        loop {
            line.clear();
            if header.read_line(&mut line).map_err(|_| InvalidMetadata)? == 0 || header.limit() == 0
            {
                return Err(InvalidMetadata);
            }
            if line.trim_end() == "---" {
                break;
            }
            block.push_str(&line);
        }
        let raw = yaml(block.trim())?;
        let name = match optional_text(&raw, "name")? {
            Some(name) => name,
            None if !strict => folder.to_owned(),
            None => return Err(InvalidMetadata),
        };
        let description = optional_text(&raw, "description")?.ok_or(InvalidMetadata)?;
        let compatibility = optional_text(&raw, "compatibility")?;
        if !component(&name)
            || name.starts_with('.')
            || description.is_empty()
            || description.chars().count() > 1024
            || description.contains(|c: char| c.is_control() && !c.is_whitespace())
            || compatibility
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.chars().count() > 500)
            || (strict
                && (name != folder
                    || !strict_name(&name)
                    || !matches!(raw["metadata"], Value::Null | Value::Object(_))
                    || !matches!(raw["allowed-tools"], Value::Null | Value::String(_))))
        {
            return Err(InvalidMetadata);
        }
        Ok(Self {
            name,
            description,
            compatibility,
            version: optional_text(&raw, "version")?,
            license: optional_text(&raw, "license")?,
        })
    }
}
