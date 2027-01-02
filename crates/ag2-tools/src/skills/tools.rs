use super::{SkillError, SkillSummary, SkillsToolkit, catalog::escape};
use ag2_core::{Context, Plugin, PluginSession, RegisteredTool, Tool};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SkillName {
    /// Skill name returned by list_skills or the catalog.
    name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Resource {
    /// Skill name returned by list_skills or the catalog.
    name: String,
    /// Relative path listed in skill_resources.
    resource: String,
}

struct List(SkillsToolkit);
struct Load(SkillsToolkit);
struct ReadResource(SkillsToolkit);

#[async_trait]
impl Tool for List {
    type Input = Empty;
    type Output = Vec<SkillSummary>;
    type Error = SkillError;
    fn name(&self) -> &str {
        "list_skills"
    }
    fn description(&self) -> &str {
        "List available local skills with name and short description."
    }
    async fn call(&self, _: Empty, _: Context) -> Result<Vec<SkillSummary>, SkillError> {
        Ok(self.0.discover_skills())
    }
}
#[async_trait]
impl Tool for Load {
    type Input = SkillName;
    type Output = String;
    type Error = SkillError;
    fn name(&self) -> &str {
        "load_skill"
    }
    fn description(&self) -> &str {
        "Load the full SKILL.md content for a specific skill."
    }
    async fn call(&self, input: SkillName, _: Context) -> Result<String, SkillError> {
        self.0.load(&input.name).await
    }
}
#[async_trait]
impl Tool for ReadResource {
    type Input = Resource;
    type Output = String;
    type Error = SkillError;
    fn name(&self) -> &str {
        "read_skill_resource"
    }
    fn description(&self) -> &str {
        "Read a bundled file by its relative path from <skill_resources>."
    }
    async fn call(&self, input: Resource, _: Context) -> Result<String, SkillError> {
        self.0.read_resource(&input.name, &input.resource).await
    }
}

impl SkillsToolkit {
    fn restrict_names(&self, mut tool: RegisteredTool) -> RegisteredTool {
        if !self.0.is_empty() {
            tool.schema.parameters["properties"]["name"]["enum"] =
                json!(self.0.keys().collect::<Vec<_>>());
        }
        tool
    }
    pub fn list_skills(&self) -> RegisteredTool {
        RegisteredTool::new(List(self.clone()))
    }
    pub fn load_skill(&self) -> RegisteredTool {
        self.restrict_names(RegisteredTool::new(Load(self.clone())))
    }
    pub fn read_skill_resource(&self) -> RegisteredTool {
        self.restrict_names(RegisteredTool::new(ReadResource(self.clone())))
    }

    pub fn catalog_prompt(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let mut prompt = String::from(
            "The following skills provide specialized instructions for specific tasks.\nWhen a task matches a skill's description, call load_skill(name) to load its\nfull instructions before proceeding.\n<available_skills>",
        );
        for item in self.discover_skills() {
            prompt.push_str(&format!("\n  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n  </skill>",
                escape(&item.name),escape(&item.description),escape(&item.location)));
        }
        prompt.push_str("\n</available_skills>");
        Some(prompt)
    }

    /// The prompt replaces list_skills and advertises only usable activation tools.
    pub fn plugin(&self) -> Plugin {
        let prompt = self.catalog_prompt();
        let tools = self.activation_tools();
        Plugin::new("skills", move |_| {
            let session = prompt
                .clone()
                .map(|text| PluginSession::new().prompt(text).tools(tools.clone()));
            async move { Ok(session) }
        })
    }

    fn activation_tools(&self) -> Vec<RegisteredTool> {
        let mut tools = vec![];
        if !self.0.is_empty() {
            tools.push(self.load_skill())
        }
        if self.skills().any(|skill| !skill.resources.is_empty()) {
            tools.push(self.read_skill_resource());
        }
        tools
    }
}

impl IntoIterator for SkillsToolkit {
    type Item = RegisteredTool;
    type IntoIter = std::vec::IntoIter<RegisteredTool>;
    fn into_iter(self) -> Self::IntoIter {
        let mut tools = vec![self.list_skills()];
        tools.extend(self.activation_tools());
        tools.into_iter()
    }
}
