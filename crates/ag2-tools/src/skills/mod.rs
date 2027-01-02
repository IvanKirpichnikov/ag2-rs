//! Read-only, progressive discovery of local AG2 skills.
//! Only application-selected roots and catalogued resources are accessible.
mod catalog;
mod header;
mod tools;
use catalog::Entry;
pub use catalog::{LocalRuntime, Skill};
pub use header::SkillMetadata;
use schemars::JsonSchema;
use serde::Serialize;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum SkillError {
    #[error("invalid SKILL.md header")]
    InvalidMetadata,
    #[error("unknown skill")]
    UnknownSkill,
    #[error("resource is absent from the skill catalog")]
    UnknownResource,
    #[error("skill file or directory unavailable")]
    Unavailable,
    #[error("skill metadata changed since discovery")]
    Changed,
    #[error("skill instructions exceed the size limit")]
    TooLarge,
}

impl From<std::io::Error> for SkillError {
    fn from(_: std::io::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema, Eq, PartialEq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub location: String,
}

impl From<&Skill> for SkillSummary {
    fn from(skill: &Skill) -> Self {
        Self {
            name: skill.metadata.name.clone(),
            description: skill.metadata.description.clone(),
            location: skill.location.to_string_lossy().into_owned(),
        }
    }
}

/// A stable snapshot of the advertised names, descriptions and readable resources.
/// Discover again to pick up a changed catalog.
#[derive(Clone)]
pub struct SkillsToolkit(Arc<BTreeMap<String, Entry>>);

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, SkillError> + Send + 'static,
) -> Result<T, SkillError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| SkillError::Unavailable)?
}

impl SkillsToolkit {
    pub async fn discover(root: impl Into<PathBuf>) -> Result<Self, SkillError> {
        Self::from_runtimes([LocalRuntime::new(root)]).await
    }

    /// The last runtime wins across roots. Within a runtime the first path wins.
    pub async fn from_runtimes(
        runtimes: impl IntoIterator<Item = LocalRuntime>,
    ) -> Result<Self, SkillError> {
        let runtimes: Vec<_> = runtimes.into_iter().collect();
        blocking(move || {
            let mut catalog = BTreeMap::new();
            for runtime in runtimes {
                catalog.extend(runtime.scan()?);
            }
            Ok(Self(Arc::new(catalog)))
        })
        .await
    }
    pub fn skills(&self) -> impl Iterator<Item = &Skill> {
        self.0.values().map(|entry| &entry.skill)
    }
    pub fn discover_skills(&self) -> Vec<SkillSummary> {
        self.skills().map(SkillSummary::from).collect()
    }
    pub fn search(&self, query: &str) -> Vec<SkillSummary> {
        let query = query.trim().to_lowercase();
        self.skills()
            .filter(|s| {
                s.metadata.name.to_lowercase().contains(&query)
                    || s.metadata.description.to_lowercase().contains(&query)
            })
            .map(SkillSummary::from)
            .collect()
    }
    /// Restrict both the public catalog and the runtime lookup table.
    pub fn select(&self, names: &[&str]) -> Result<Self, SkillError> {
        let mut selected = BTreeMap::new();
        for name in names {
            selected.insert((*name).to_owned(), self.entry(name)?);
        }
        Ok(Self(Arc::new(selected)))
    }
    fn entry(&self, name: &str) -> Result<Entry, SkillError> {
        self.0.get(name).cloned().ok_or(SkillError::UnknownSkill)
    }
    pub async fn load(&self, name: &str) -> Result<String, SkillError> {
        let entry = self.entry(name)?;
        blocking(move || entry.load()).await
    }
    pub async fn read_resource(&self, name: &str, resource: &str) -> Result<String, SkillError> {
        let entry = self.entry(name)?;
        let resource = resource.to_owned();
        blocking(move || entry.read_resource(&resource)).await
    }
}
