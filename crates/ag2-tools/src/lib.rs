//! Reusable tool sets and scoped access to a knowledge store.
#![forbid(unsafe_code)]

#[cfg(feature = "skills")]
mod local_fs;
#[cfg(feature = "skills")]
pub mod skills;
#[cfg(feature = "skills")]
pub use skills::SkillsToolkit;

#[cfg(feature = "duckduckgo")]
pub use ag2_duckduckgo::{self as duckduckgo, DuckDuckSearchTool};
#[cfg(feature = "perplexity")]
pub use ag2_perplexity::{
    self as perplexity, PerplexityAnswerTool, PerplexitySearchTool, PerplexitySearchToolkit,
};
#[cfg(any(feature = "duckduckgo", feature = "tavily", feature = "perplexity"))]
pub use ag2_search as search;
#[cfg(feature = "tavily")]
pub use ag2_tavily::{self as tavily, TavilySearchTool};

use ag2_core::{Context, Error, KnowledgeStore, RegisteredTool, Tool, normalize_knowledge_path};
use schemars::JsonSchema;
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Default, Clone)]
pub struct Toolkit(BTreeMap<String, RegisteredTool>);
impl Toolkit {
    pub fn new() -> Self {
        Self::default()
    }
    /// Local tools take precedence over discovered tools, regardless of order.
    pub fn tool(mut self, tool: impl Into<RegisteredTool>) -> Self {
        tool.into().register(&mut self.0);
        self
    }
    pub fn select(mut self, names: &[&str]) -> Self {
        self.0.retain(|name, _| names.contains(&name.as_str()));
        self
    }
}
impl IntoIterator for Toolkit {
    type Item = RegisteredTool;
    type IntoIter = std::collections::btree_map::IntoValues<String, RegisteredTool>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_values()
    }
}
#[derive(Deserialize, JsonSchema)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum KnowledgeInput {
    List { path: String },
    Read { path: String },
    Write { path: String, text: String },
    Append { path: String, text: String },
    Delete { path: String },
}
pub struct KnowledgeTool {
    store: Arc<dyn KnowledgeStore>,
    root: String,
    writable: bool,
}
impl KnowledgeTool {
    pub fn new(store: Arc<dyn KnowledgeStore>, root: &str) -> Result<Self, Error> {
        Ok(Self {
            store,
            root: normalize_knowledge_path(root)?,
            writable: false,
        })
    }
    pub fn writable(mut self) -> Self {
        self.writable = true;
        self
    }
    fn path(&self, path: &str) -> Result<String, Error> {
        normalize_knowledge_path(&format!("{}/{path}", self.root))
    }
}
#[async_trait::async_trait]
impl Tool for KnowledgeTool {
    type Input = KnowledgeInput;
    type Output = String;
    type Error = Error;
    fn name(&self) -> &str {
        "knowledge"
    }
    fn description(&self) -> &str {
        if self.writable {
            "List, read, write, append or delete text in the knowledge store."
        } else {
            "List or read text in the knowledge store."
        }
    }
    async fn call(&self, input: KnowledgeInput, _ctx: Context) -> Result<String, Error> {
        match input {
            KnowledgeInput::List { path } => {
                Ok(self.store.list(&self.path(&path)?).await?.join("\n"))
            }
            KnowledgeInput::Read { path } => {
                let bytes = self
                    .store
                    .get(&self.path(&path)?)
                    .await?
                    .ok_or_else(|| Error::Storage("not found".into()))?;
                String::from_utf8(bytes).map_err(|_| Error::Storage("not UTF-8".into()))
            }
            _ if !self.writable => Err(Error::Storage("read only".into())),
            KnowledgeInput::Write { path, text } => {
                self.store.put(&self.path(&path)?, text.as_bytes()).await?;
                Ok("written".into())
            }
            KnowledgeInput::Append { path, text } => Ok(self
                .store
                .append(&self.path(&path)?, text.as_bytes())
                .await?
                .to_string()),
            KnowledgeInput::Delete { path } => {
                let key = self.path(&path)?;
                if key == self.root {
                    return Err(Error::Storage("cannot delete root".into()));
                }
                self.store.delete(&key).await?;
                Ok("deleted".into())
            }
        }
    }
}
