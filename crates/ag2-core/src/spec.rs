//! Portable AG2 declarations. A model reference is deliberately kept outside
//! the four-field Python AgentSpec. Only the application can bind executable code.
use crate::{Agent, Provider, RegisteredTool, ResponseSchema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The only fields exported from a configured provider. Both are public identifiers.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRef {
    pub provider: String,
    pub name: String,
}
impl ModelRef {
    pub fn new(provider: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            name: name.into(),
        }
    }
    fn check(&self) -> Result<(), SpecError> {
        if self.provider.trim().is_empty() || self.name.trim().is_empty() {
            return Err(SpecError::Invalid("empty model identifier"));
        }
        Ok(())
    }
}

/// A raw schema instructs the provider and leaves the returned text intact.
/// Override it with `Agent::response_schema` for local typed validation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseSchemaSpec {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(deserialize_with = "schema_object")]
    pub json_schema: Value,
}
fn schema_object<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
    Map::<String, Value>::deserialize(d).map(Value::Object)
}
impl ResponseSchemaSpec {
    pub(crate) const EMBEDDED_TITLE: &'static str = "ag2::Embedded";

    /// The generated envelope for a non-object response, or the untitled
    /// one-field wire form exported by AG2. A named struct can have a real
    /// field called `data`, including a struct whose name begins with Embedded.
    pub fn is_embedded(schema: &Value) -> bool {
        schema["properties"].as_object().is_some_and(|fields| {
            fields.len() == 1
                && fields.contains_key("data")
                && match schema["title"].as_str() {
                    None | Some(Self::EMBEDDED_TITLE) => true,
                    // Older Rust manifests used the unqualified generated name.
                    Some("Embedded") => {
                        schema["additionalProperties"] == false
                            && fields["data"].get("description").is_none()
                    }
                    _ => false,
                }
        })
    }

    pub(crate) fn generated(json_schema: Value) -> Self {
        Self {
            name: json_schema
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Response")
                .to_owned(),
            description: json_schema
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            json_schema,
        }
    }
}

/// Python AG2 1.4.5 AgentSpec. Ordinary serde deserialization is strict.
/// Use `load_json` for Python's forward-compatible behavior with warnings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub name: String,
    #[serde(default)]
    pub prompt: Vec<String>,
    #[serde(default)]
    pub tool_names: Vec<String>,
    #[serde(default)]
    pub response_schema: Option<ResponseSchemaSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentManifest {
    pub model: ModelRef,
    pub agent: AgentSpec,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SpecError {
    #[error("invalid specification: {0}")]
    Invalid(&'static str),
    #[error("missing tools {missing:?}, available {available:?}")]
    MissingTools {
        missing: Vec<String>,
        available: Vec<String>,
    },
    #[error("duplicate tool name {0:?}")]
    DuplicateTool(String),
    #[error("the provider does not expose a public model identifier")]
    MissingModel,
    #[error("unregistered model {0:?}")]
    UnknownModel(ModelRef),
    #[error("resolved provider does not match the requested model")]
    ModelMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownSpecField {
    pub path: String,
    pub suggestion: Option<&'static str>,
}

#[derive(Debug)]
#[must_use = "inspect warnings before using a forward-compatible specification"]
pub struct LoadedSpec {
    pub spec: AgentSpec,
    pub warnings: Vec<UnknownSpecField>,
}

impl AgentSpec {
    pub fn from_agent<T: Send + 'static, P: Provider>(agent: &Agent<T, P>) -> Self {
        Self {
            name: agent.name().to_owned(),
            prompt: agent.config.prompt.clone(),
            tool_names: agent.config.tool_order.clone(),
            response_schema: agent.output.spec().cloned(),
        }
    }
    /// Ignore only extra keys at the two AG2 schema levels. JSON Schema
    /// keywords and application property names pass through unchanged.
    pub fn load_json(text: &str) -> Result<LoadedSpec, serde_json::Error> {
        let mut data: Value = serde_json::from_str(text)?;
        let mut warnings = Vec::new();
        if let Some(fields) = data.as_object_mut() {
            inspect(
                fields,
                "",
                &["name", "prompt", "tool_names", "response_schema"],
                &mut warnings,
            );
            if let Some(response) = fields
                .get_mut("response_schema")
                .and_then(Value::as_object_mut)
            {
                inspect(
                    response,
                    "response_schema.",
                    &["name", "description", "json_schema"],
                    &mut warnings,
                );
            }
        }
        Ok(LoadedSpec {
            spec: serde_json::from_value(data)?,
            warnings,
        })
    }

    /// Resolve exactly the tool names in the document against an explicit
    /// allowlist. Extra bindings stay private and are never advertised.
    pub fn to_agent<P: Provider>(
        &self,
        provider: P,
        available: impl IntoIterator<Item = RegisteredTool>,
    ) -> Result<Agent<String, P>, SpecError> {
        if self.name.trim().is_empty() {
            return Err(SpecError::Invalid("empty agent name"));
        }
        if self
            .response_schema
            .as_ref()
            .is_some_and(|s| s.name.trim().is_empty() || !s.json_schema.is_object())
        {
            return Err(SpecError::Invalid("invalid response schema"));
        }
        let mut tools = BTreeMap::new();
        for tool in available {
            let name = tool.schema.name.clone();
            if tools.insert(name.clone(), tool).is_some() {
                return Err(SpecError::DuplicateTool(name));
            }
        }
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        for name in &self.tool_names {
            if name.trim().is_empty() {
                return Err(SpecError::Invalid("empty tool name"));
            }
            if !seen.insert(name) {
                return Err(SpecError::DuplicateTool(name.clone()));
            }
            if !tools.contains_key(name) {
                missing.push(name.clone());
            }
        }
        if !missing.is_empty() {
            return Err(SpecError::MissingTools {
                missing,
                available: tools.into_keys().collect(),
            });
        }
        let mut agent = Agent::new(&self.name, provider)
            .tools(self.tool_names.iter().filter_map(|name| tools.remove(name)));
        std::sync::Arc::make_mut(&mut agent.config).prompt = self.prompt.clone();
        if let Some(schema) = &self.response_schema {
            agent = agent.response(ResponseSchema::raw(schema.clone()));
        }
        Ok(agent)
    }
}
impl AgentManifest {
    pub fn from_agent<T: Send + 'static, P: Provider>(
        agent: &Agent<T, P>,
    ) -> Result<Self, SpecError> {
        let model = agent
            .provider()
            .model_ref()
            .ok_or(SpecError::MissingModel)?;
        model.check()?;
        Ok(Self {
            model,
            agent: AgentSpec::from_agent(agent),
        })
    }
    /// Resolve the model from a trusted local catalog. No environment lookups,
    /// network connections or dynamic imports are performed by the loader.
    pub fn to_agent<P: Provider>(
        &self,
        resolve: impl FnOnce(&ModelRef) -> Option<P>,
        available: impl IntoIterator<Item = RegisteredTool>,
    ) -> Result<Agent<String, P>, SpecError> {
        self.model.check()?;
        let provider =
            resolve(&self.model).ok_or_else(|| SpecError::UnknownModel(self.model.clone()))?;
        if provider
            .model_ref()
            .is_some_and(|known| known != self.model)
        {
            return Err(SpecError::ModelMismatch);
        }
        self.agent.to_agent(provider, available)
    }
}

fn inspect(
    fields: &mut Map<String, Value>,
    prefix: &str,
    known: &[&'static str],
    warnings: &mut Vec<UnknownSpecField>,
) {
    fields.retain(|name, _| {
        if known.contains(&name.as_str()) {
            return true;
        }
        let suggestion = known
            .iter()
            .copied()
            .map(|field| (distance(name, field), field))
            .min()
            .filter(|(distance, _)| *distance <= 2)
            .map(|(_, field)| field);
        warnings.push(UnknownSpecField {
            path: format!("{prefix}{name}"),
            suggestion,
        });
        false
    });
}

// Bound the work on unknown or very long input. All known names are ASCII.
fn distance(input: &str, field: &str) -> usize {
    if input.len().abs_diff(field.len()) > 2 || !input.is_ascii() {
        return usize::MAX;
    }
    let mut row: Vec<_> = (0..=field.len()).collect();
    for (i, a) in input.bytes().enumerate() {
        let mut corner = row[0];
        row[0] = i + 1;
        for (j, b) in field.bytes().enumerate() {
            let next = (row[j].min(row[j + 1]) + 1).min(corner + usize::from(a != b));
            corner = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[field.len()]
}
