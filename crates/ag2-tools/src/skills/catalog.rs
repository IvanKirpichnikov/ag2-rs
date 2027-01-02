use super::{SkillError, SkillMetadata};
use crate::local_fs::Directory;
use std::{
    collections::BTreeMap,
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
};

const MAX_RESOURCES: usize = 50;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_RESOURCE_CHARS: usize = 100_000;

#[derive(Clone, Debug)]
pub struct Skill {
    pub metadata: SkillMetadata,
    pub location: PathBuf,
    pub resources: Vec<String>,
    pub resources_truncated: bool,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub skill: Skill,
    base: Directory,
    folder: String,
}

pub(super) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// An explicit directory and its lower-priority search paths.
#[derive(Clone, Debug)]
pub struct LocalRuntime {
    paths: Vec<PathBuf>,
    strict: bool,
}
impl LocalRuntime {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            paths: vec![path.into()],
            strict: false,
        }
    }
    pub fn extra_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.paths.push(path.into());
        self
    }
    /// Stop on invalid skill metadata instead of skipping that entry.
    pub fn strict(mut self) -> Self {
        self.strict = true;
        self
    }

    pub(super) fn scan(&self) -> Result<BTreeMap<String, Entry>, SkillError> {
        let mut entries = BTreeMap::new();
        for path in &self.paths {
            let base = match Directory::open(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            for (folder, is_dir) in base.entries()? {
                if !is_dir || folder.starts_with('.') {
                    continue;
                }
                let entry = match self.discover(path, &base, &folder) {
                    Ok(Some(entry)) => entry,
                    Ok(None) => continue,
                    Err(e) if self.strict => return Err(e),
                    Err(_) => continue,
                };
                entries
                    .entry(entry.skill.metadata.name.clone())
                    .or_insert(entry);
            }
        }
        Ok(entries)
    }

    fn discover(
        &self,
        path: &Path,
        base: &Directory,
        folder: &str,
    ) -> Result<Option<Entry>, SkillError> {
        let dir = base.child(folder)?;
        let file = match dir.file("SKILL.md") {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let metadata = SkillMetadata::read(&mut BufReader::new(file), folder, self.strict)?;
        let mut resources = Vec::new();
        let resources_truncated = collect(&dir, "", &mut resources, 0)?;
        Ok(Some(Entry {
            skill: Skill {
                metadata,
                location: path.join(folder).join("SKILL.md"),
                resources,
                resources_truncated,
            },
            base: base.clone(),
            folder: folder.into(),
        }))
    }
}

fn collect(
    dir: &Directory,
    prefix: &str,
    resources: &mut Vec<String>,
    depth: usize,
) -> Result<bool, SkillError> {
    for (name, is_dir) in dir.entries()? {
        if name.starts_with('.') || name == "SKILL.md" || (prefix.is_empty() && name == "scripts") {
            continue;
        }
        let relative = format!("{prefix}{name}");
        if is_dir {
            if depth >= 32 {
                return Ok(true);
            }
            if let Ok(child) = dir.child(&name)
                && collect(&child, &format!("{relative}/"), resources, depth + 1)?
            {
                return Ok(true);
            }
        } else if resources.len() == MAX_RESOURCES {
            return Ok(true);
        } else {
            resources.push(relative);
        }
    }
    Ok(false)
}

impl Entry {
    fn open(&self) -> Result<(Directory, BufReader<cap_std::fs::File>), SkillError> {
        let dir = self.base.child(&self.folder)?;
        let mut reader = BufReader::new(dir.file("SKILL.md")?);
        if SkillMetadata::read(&mut reader, &self.folder, false)? != self.skill.metadata {
            return Err(SkillError::Changed);
        }
        Ok((dir, reader))
    }

    pub fn load(&self) -> Result<String, SkillError> {
        let (_, reader) = self.open()?;
        let mut body = String::new();
        reader
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_string(&mut body)?;
        if body.len() > MAX_BODY_BYTES {
            return Err(SkillError::TooLarge);
        }
        let name = escape(&self.skill.metadata.name)
            .replace('"', "&quot;")
            .replace('\'', "&apos;");
        let path = self
            .skill
            .location
            .parent()
            .ok_or(SkillError::Unavailable)?;
        let mut lines = vec![
            format!("<skill_content name=\"{name}\">"),
            body.trim().replace("\r\n", "\n"),
            String::new(),
            format!("Skill directory: {}", escape(&path.to_string_lossy())),
            "Relative paths in this skill are relative to the skill directory.".into(),
        ];
        if !self.skill.resources.is_empty() {
            lines.push("<skill_resources>".into());
            lines.extend(
                self.skill
                    .resources
                    .iter()
                    .map(|name| format!("  <file>{}</file>", escape(name))),
            );
            if self.skill.resources_truncated {
                lines.push("  <!-- resource list truncated -->".into())
            }
            lines.push("</skill_resources>".into());
        }
        lines.push("</skill_content>".into());
        Ok(lines.join("\n"))
    }

    pub fn read_resource(&self, resource: &str) -> Result<String, SkillError> {
        if !self.skill.resources.iter().any(|name| name == resource) {
            return Err(SkillError::UnknownResource);
        }
        let (dir, _) = self.open()?;
        let mut bytes = Vec::new();
        dir.file(resource)?
            .take((4 * MAX_RESOURCE_CHARS + 4) as u64)
            .read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
        if let Some((end, _)) = text.char_indices().nth(MAX_RESOURCE_CHARS) {
            return Ok(format!("{}\n<!-- resource truncated -->", &text[..end]));
        }
        Ok(text)
    }
}
