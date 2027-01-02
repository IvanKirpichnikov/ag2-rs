//! Supply two temporary skill directories or run without arguments for a self-contained example.
use ag2::{
    Agent, ToolCall,
    tools::{SkillsToolkit, skills::LocalRuntime},
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::{fs, path::PathBuf};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let mut roots = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    if roots.is_empty() {
        let path = tmp.path().join("report");
        fs::create_dir_all(path.join("references"))?;
        fs::write(
            path.join("SKILL.md"),
            "---\nname: report\ndescription: Write a short report\n---\nUse the outline.",
        )?;
        fs::write(path.join("references/outline.md"), "# Findings\n")?;
        roots.push(tmp.path().to_owned());
    }
    let skills = SkillsToolkit::from_runtimes(roots.into_iter().map(LocalRuntime::new)).await?;
    let model = TestConfig::new([
        Step::from(ToolCall::new("load_skill", json!({"name":"report"}))),
        Step::from(ToolCall::new(
            "read_skill_resource",
            json!({"name":"report","resource":"references/outline.md"}),
        )),
        Step::from("done"),
    ]);
    let answer = Agent::new("editor", model.clone())
        .plugin(skills.plugin())
        .ask("Prepare a report")
        .await?;
    assert!(answer.tool_errors.is_empty());
    let requests = model.requests();
    let first = &requests[0];
    println!(
        "{}",
        json!({
            "skills":skills.discover_skills(),
            "prompt":first.messages[0].content,
            "tools":first.tools.iter().map(|t|&t.name).collect::<Vec<_>>(),
            "results":requests[1..].iter().map(|r|&r.messages.last().unwrap().content).collect::<Vec<_>>()
        })
    );
    Ok(())
}
