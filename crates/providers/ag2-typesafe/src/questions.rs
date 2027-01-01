//! Interpret the JSON schema produced by `Agent::response_schema` as a set
//! of required, flat decisions. Only local references are resolved.
use ag2_core::Error;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) struct Questions {
    items: Vec<Question>,
    shape: Shape,
}

enum Shape {
    Embedded,
    Scalar,
    Fields,
}
struct Question {
    name: String,
    wire: Value,
    kind: Kind,
}
enum Kind {
    Boolean,
    Probability,
    Choice(Vec<String>),
    Score(usize),
    Box,
}

fn unsupported() -> Error {
    Error::Config("TypeSafe expects a bool, a number constrained to 0..1, a string enum, a documented integer rubric, BoundingBox or a flat struct of required decisions".into())
}

fn invalid_answer() -> Error {
    Error::Provider("TypeSafe: missing or invalid decision answer".into())
}

fn resolve<'a>(root: &'a Value, mut node: &'a Value) -> Result<&'a Value, Error> {
    for _ in 0..16 {
        match node["$ref"].as_str() {
            None => return Ok(node),
            Some(reference) => {
                let path = reference
                    .strip_prefix('#')
                    .filter(|s| s.starts_with('/'))
                    .ok_or_else(unsupported)?;
                node = root.pointer(path).ok_or_else(unsupported)?;
            }
        }
    }
    Err(unsupported())
}

fn is_box(root: &Value) -> bool {
    root["title"] == "BoundingBox"
        && ["top", "bottom", "left", "right"]
            .iter()
            .all(|k| root["properties"][k]["type"] == "number")
}

impl Questions {
    pub fn from_schema(
        schema: &Value,
        prompt: &str,
        criteria: &BTreeMap<String, String>,
        has_image: bool,
    ) -> Result<Self, Error> {
        let root = resolve(schema, schema)?;
        if is_box(root) {
            if !has_image {
                return Err(Error::Config(
                    "TypeSafe BoundingBox requires an image".into(),
                ));
            }
            if prompt.trim().is_empty() {
                return Err(Error::Config(
                    "describe what to locate in the agent prompt".into(),
                ));
            }
            return Ok(Self {
                items: vec![Question {
                    name: "answer".into(),
                    wire: json!({"type":"box","instructions":prompt}),
                    kind: Kind::Box,
                }],
                shape: Shape::Scalar,
            });
        }
        let Some(fields) = root["properties"].as_object() else {
            return Ok(Self {
                items: vec![Question::parse("answer", schema, root, prompt, criteria)?],
                shape: Shape::Scalar,
            });
        };
        let required = root["required"].as_array().ok_or_else(unsupported)?;
        if fields.is_empty() || fields.keys().any(|key| !required.iter().any(|f| f == key)) {
            return Err(unsupported());
        }
        if fields.len() > 1 && !criteria.is_empty() {
            return Err(Error::Config(
                "criteria apply to one TypeSafe question".into(),
            ));
        }
        let embedded = fields.len() == 1 && fields.contains_key("data");
        let mut items = Vec::new();
        for (field, node) in fields {
            let name = if embedded { "answer" } else { field };
            items.push(Question::parse(name, schema, node, prompt, criteria)?);
        }
        Ok(Self {
            items,
            shape: if embedded {
                Shape::Embedded
            } else {
                Shape::Fields
            },
        })
    }

    pub fn wire(&self) -> Value {
        Value::Object(
            self.items
                .iter()
                .map(|q| (q.name.clone(), q.wire.clone()))
                .collect(),
        )
    }

    pub fn render(&self, answers: &Value, threshold: f64) -> Result<String, Error> {
        let mut result = json!({});
        for item in &self.items {
            let answer = &answers[&item.name];
            if answer["type"] != item.wire["type"] {
                return Err(invalid_answer());
            }
            let value = match &item.kind {
                Kind::Boolean | Kind::Probability => {
                    let p = answer["noul"]
                        .as_f64()
                        .filter(|v| (0.0..=1.0).contains(v))
                        .ok_or_else(invalid_answer)?;
                    if matches!(item.kind, Kind::Boolean) {
                        json!(p >= threshold)
                    } else {
                        json!(p)
                    }
                }
                Kind::Choice(options) => {
                    let value = answer["choice"]
                        .as_str()
                        .filter(|v| options.iter().any(|key| key == v))
                        .ok_or_else(invalid_answer)?;
                    json!(value)
                }
                Kind::Score(n) => {
                    let raw = answer["score"].as_f64().ok_or_else(invalid_answer)?;
                    json!(raw.round_ties_even().clamp(0.0, (*n - 1) as f64) as u64)
                }
                Kind::Box => {
                    let value = &answer["box"];
                    if !["top", "bottom", "left", "right"].iter().all(|key| {
                        value[key]
                            .as_f64()
                            .is_some_and(|v| (0.0..=1.0).contains(&v))
                    }) {
                        return Err(invalid_answer());
                    }
                    value.clone()
                }
            };
            match self.shape {
                Shape::Embedded => result["data"] = value,
                Shape::Scalar => result = value,
                Shape::Fields => result[&item.name] = value,
            }
        }
        Ok(result.to_string())
    }
}

impl Question {
    fn parse(
        name: &str,
        root: &Value,
        node: &Value,
        prompt: &str,
        criteria: &BTreeMap<String, String>,
    ) -> Result<Self, Error> {
        let resolved = resolve(root, node)?;
        let description = node["description"]
            .as_str()
            .or_else(|| resolved["description"].as_str())
            .unwrap_or_default();
        let instructions = [prompt, description]
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut wire = json!({});
        if !instructions.is_empty() {
            wire["instructions"] = json!(instructions);
        }
        let kind = if resolved["type"] == "boolean"
            || (resolved["type"] == "number"
                && resolved["minimum"].as_f64() == Some(0.0)
                && resolved["maximum"].as_f64() == Some(1.0))
        {
            wire["type"] = json!("noul");
            for key in ["true", "false"] {
                if let Some(value) = criteria.get(key) {
                    wire["criteria"][key] = json!(value);
                }
            }
            if instructions.is_empty() && wire["criteria"].is_null() {
                return Err(Error::Config("describe the yes/no question in the agent prompt, field documentation or criteria".into()));
            }
            if resolved["type"] == "boolean" {
                Kind::Boolean
            } else {
                Kind::Probability
            }
        } else {
            let mut options = BTreeMap::new();
            let raw = if let Some(values) = resolved["enum"].as_array() {
                values.iter().collect::<Vec<_>>()
            } else if let Some(variants) = resolved["oneOf"].as_array() {
                variants
                    .iter()
                    .map(|v| {
                        if let Some(text) = v["description"].as_str() {
                            options.insert(
                                v["const"]
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| v["const"].to_string()),
                                text.to_owned(),
                            );
                        }
                        &v["const"]
                    })
                    .collect()
            } else {
                return Err(unsupported());
            };
            options.extend(criteria.clone());
            if (1..=255).contains(&raw.len()) && raw.iter().all(|v| v.is_string()) {
                let keys = raw
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect::<Vec<_>>();
                wire["type"] = json!("choice");
                for key in &keys {
                    wire["criteria"][key] = json!(options.get(key));
                }
                Kind::Choice(keys)
            } else if (2..=10).contains(&raw.len())
                && (0..raw.len()).all(|i| raw.iter().any(|v| v.as_u64() == Some(i as u64)))
            {
                let levels = (0..raw.len())
                    .map(|i| {
                        options
                            .get(&i.to_string())
                            .filter(|s| !s.is_empty())
                            .ok_or_else(unsupported)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                wire["type"] = json!("score");
                wire["criteria"] = json!(levels);
                Kind::Score(raw.len())
            } else {
                return Err(unsupported());
            }
        };
        Ok(Self {
            name: name.to_owned(),
            kind,
            wire,
        })
    }
}
