#![cfg(feature = "skills")]
use ag2::{
    Agent, Event, Part, Role, ToolCall,
    tools::{
        SkillsToolkit,
        skills::{LocalRuntime, SkillError},
    },
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::tempdir;

fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}
fn skill(root: &Path, name: &str, description: &str, body: &str) -> PathBuf {
    let dir = root.join(name);
    write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
    );
    dir
}

#[tokio::test]
async fn headers_support_bom_folded_yaml_and_unquoted_colons_without_exposing_bodies() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(
        root.join("alpha/SKILL.md"),
        "\u{feff}---\r\nname: alpha\r\ndescription: >\r\n  Build a\r\n  Rust agent\r\nversion: 2.0\r\nlicense: MIT\r\ncompatibility: Linux\r\n---\r\nsecret body\r\n",
    );
    skill(root, "beta", "Guide when: C:\\files\\docs", "text");
    write(
        root.join("missing/SKILL.md"),
        "---\ndescription: This is valid in lenient mode\n---\nuse",
    );
    let kit = SkillsToolkit::discover(root).await.unwrap();
    let all = kit.discover_skills();
    assert_eq!(
        all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["alpha", "beta", "missing"]
    );
    assert_eq!(all[0].description, "Build a Rust agent");
    assert_eq!(all[1].description, r"Guide when: C:\files\docs");
    let info = &kit.skills().next().unwrap().metadata;
    assert_eq!(info.version.as_deref(), Some("2.0"));
    assert_eq!(info.license.as_deref(), Some("MIT"));
    assert_eq!(info.compatibility.as_deref(), Some("Linux"));
    assert_eq!(kit.search("rUsT"), [all[0].clone()]);
    assert_eq!(kit.search("beta"), [all[1].clone()]);
    assert!(kit.search("secret").is_empty());
    assert!(!kit.catalog_prompt().unwrap().contains("secret body"));
    let loaded = kit.load("alpha").await.unwrap();
    assert!(loaded.contains("secret body"));
    assert!(!loaded.contains("license:"));
    assert!(matches!(
        SkillsToolkit::from_runtimes([LocalRuntime::new(root).strict()]).await,
        Err(SkillError::InvalidMetadata)
    ));
}

#[tokio::test]
async fn malformed_and_missing_inputs_are_isolated_and_errors_do_not_quote_files() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let good = skill(root, "safe", "usable", "instructions");
    for (name, header) in [
        ("empty", "description: '  '"),
        ("broken", "description: [private"),
        ("duplicate", "description: private\ndescription: one"),
        ("object", "description: {text: private}"),
        ("traversal", "name: ../private\ndescription: no"),
        ("missing", "version: private"),
        ("separator", "name: 'other/skill'\ndescription: no"),
    ] {
        write(
            root.join(name).join("SKILL.md"),
            format!("---\n{header}\n---\nprivate"),
        );
    }
    write(
        root.join("huge/SKILL.md"),
        format!("---\ndescription: {}\n---", "z".repeat(68000)),
    );
    write(
        root.join("incomplete/SKILL.md"),
        "---\ndescription: private\n",
    );
    write(root.join("raw/SKILL.md"), [255, 254, 1]);
    write(root.join("plain/SKILL.md"), "private");
    write(root.join("no-header/file"), "private");
    let kit = SkillsToolkit::discover(root).await.unwrap();
    assert_eq!(kit.discover_skills().len(), 1);
    assert!(!kit.catalog_prompt().unwrap().contains("private"));
    for name in ["", "../private", "broken", "safe/SKILL.md", "..\\safe"] {
        assert_eq!(kit.load(name).await, Err(SkillError::UnknownSkill));
    }
    let missing = SkillsToolkit::discover(root.join("absent")).await.unwrap();
    assert!(missing.catalog_prompt().is_none());
    assert!(matches!(
        SkillsToolkit::discover(good.join("SKILL.md")).await,
        Err(SkillError::Unavailable)
    ));
    skill(root, "safe", "changed", "private");
    assert_eq!(kit.load("safe").await, Err(SkillError::Changed));
    fs::remove_file(good.join("SKILL.md")).unwrap();
    let error = kit.load("safe").await.unwrap_err();
    assert_eq!(error, SkillError::Unavailable);
    assert!(!format!("{error} {error:?}").contains(root.to_str().unwrap()));
}

#[tokio::test]
async fn priority_and_selection_apply_to_catalog_enum_and_actual_dispatch() {
    let tmp = tempdir().unwrap();
    let global = tmp.path().join("global");
    let project = tmp.path().join("project");
    let extra = tmp.path().join("extra");
    let old = skill(&global, "guide", "global", "private");
    write(old.join("global.txt"), "private");
    skill(&extra, "guide", "extra", "private");
    skill(&project, "guide", "project", "override");
    skill(&extra, "shared", "default", "other");
    let kit = SkillsToolkit::from_runtimes([
        LocalRuntime::new(global),
        LocalRuntime::new(project).extra_path(extra),
    ])
    .await
    .unwrap();
    assert_eq!(kit.discover_skills().len(), 2);
    let selected = kit.select(&["guide"]).unwrap();
    assert!(matches!(
        kit.select(&["unknown"]),
        Err(SkillError::UnknownSkill)
    ));
    assert_eq!(selected.discover_skills()[0].description, "project");
    assert_eq!(
        selected.load_skill().schema.parameters["properties"]["name"]["enum"],
        json!(["guide"])
    );
    assert_eq!(selected.load("shared").await, Err(SkillError::UnknownSkill));
    assert_eq!(
        selected.read_resource("guide", "global.txt").await,
        Err(SkillError::UnknownResource)
    );
    let model = TestConfig::new([
        Step::from(ToolCall::new("load_skill", json!({"name":"shared"}))),
        Step::from(ToolCall::new("load_skill", json!({"name":"guide"}))),
        Step::from("ok"),
    ]);
    let reply = Agent::new("desk", model.clone())
        .plugin(selected.plugin())
        .ask("read")
        .await
        .unwrap();
    assert_eq!(reply.tool_errors.len(), 1);
    let requests = model.requests();
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "load_skill");
    assert!(
        requests[2]
            .messages
            .last()
            .unwrap()
            .content
            .contains("override")
    );
    assert!(!format!("{requests:?}").contains("private"));
}

#[tokio::test]
async fn plugin_escapes_catalog_and_exposes_only_useful_read_tools() {
    let tmp = tempdir().unwrap();
    let empty = SkillsToolkit::discover(tmp.path()).await.unwrap();
    let blank = TestConfig::new(["hi"]);
    Agent::new("desk", blank.clone())
        .plugin(empty.plugin())
        .ask("hello")
        .await
        .unwrap();
    assert!(blank.requests()[0].tools.is_empty());
    assert_eq!(blank.requests()[0].messages[0].role, Role::User);
    let dir = skill(tmp.path(), "guide", "'A & B </skill>'", "instructions");
    write(dir.join("references/help.md"), "help text");
    write(dir.join("scripts/build.sh"), "private script");
    write(dir.join(".env"), "private token");
    let kit = SkillsToolkit::discover(tmp.path()).await.unwrap();
    skill(tmp.path(), "later", "private", "private");
    let model = TestConfig::new([
        Step::from(ToolCall::new("load_skill", json!({"name":"guide"}))),
        Step::from(ToolCall::new(
            "read_skill_resource",
            json!({"name":"guide","resource":"references/help.md"}),
        )),
        Step::from("ok"),
    ]);
    let result = Agent::new("desk", model.clone())
        .plugin(kit.plugin())
        .ask("read")
        .await
        .unwrap();
    assert!(result.tool_errors.is_empty());
    let requests = model.requests();
    let initial = &requests[0];
    assert_eq!(initial.messages[0].role, Role::System);
    let prompt = &initial.messages[0].content;
    assert!(prompt.contains("A &amp; B &lt;/skill&gt;"));
    assert!(!prompt.contains("\ninstructions\n"));
    assert_eq!(
        initial
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["load_skill", "read_skill_resource"]
    );
    let body = &requests[1].messages.last().unwrap().content;
    assert!(body.contains("\ninstructions\n"));
    assert!(body.contains("<file>references/help.md</file>"));
    assert_eq!(requests[2].messages.last().unwrap().content, "help text");
    assert!(!format!("{requests:?}").contains("private"));
    assert_eq!(kit.load("later").await, Err(SkillError::UnknownSkill));
    let model = TestConfig::new([
        Step::from(ToolCall::new("list_skills", json!({}))),
        Step::from("done"),
    ]);
    let list = Agent::new("desk", model)
        .tools(kit)
        .ask("list")
        .await
        .unwrap();
    let history = list.history().await.unwrap();
    let data = history
        .iter()
        .find(|e| matches!(e, Event::ToolResult(_)))
        .unwrap()
        .tool_output()
        .unwrap();
    assert!(matches!(&data.parts[0].part,Part::Data{data} if data[0]["name"]=="guide"));
}

#[tokio::test]
async fn reads_only_catalogued_resources_and_truncates_on_character_boundaries() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dir = skill(root, "guide", "safe", "body");
    write(dir.join("scripts/test.py"), "private");
    write(dir.join(".env"), "private");
    write(dir.join("links/item"), "private");
    write(dir.join("first"), "🌍".repeat(100_001));
    for n in 0..55 {
        write(dir.join(format!("refs/{n:02}.md")), "note");
    }
    let kit = SkillsToolkit::discover(root).await.unwrap();
    write(dir.join("late"), "private");
    let descriptor = kit.skills().next().unwrap();
    assert!(descriptor.resources_truncated);
    assert_eq!(descriptor.resources.len(), 50);
    assert!(
        kit.load("guide")
            .await
            .unwrap()
            .contains("<!-- resource list truncated -->")
    );
    let data = kit.read_resource("guide", "first").await.unwrap();
    assert_eq!(
        data,
        format!("{}\n<!-- resource truncated -->", "🌍".repeat(100_000))
    );
    for bad in [
        "../first",
        "/etc/passwd",
        "links/../first",
        "refs\\00.md",
        "scripts/test.py",
        "SKILL.md",
        ".env",
        "refs/54.md",
        "late",
    ] {
        assert_eq!(
            kit.read_resource("guide", bad).await,
            Err(SkillError::UnknownResource)
        );
    }
    fs::remove_file(dir.join("first")).unwrap();
    assert_eq!(
        kit.read_resource("guide", "first").await,
        Err(SkillError::Unavailable)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn links_are_excluded_and_replacing_a_component_after_discovery_fails_closed() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("skills");
    let external = skill(tmp.path(), "outside", "private", "private");
    write(external.join("doc"), "private");
    let safe = skill(&root, "guide", "safe", "body");
    write(safe.join("refs/doc"), "ok");
    write(safe.join("normal"), "ok");
    symlink(&external, root.join("outside")).unwrap();
    symlink(external.join("doc"), safe.join("link")).unwrap();
    fs::hard_link(external.join("doc"), safe.join("alias")).unwrap();
    symlink(external.join("SKILL.md"), safe.join("header")).unwrap();
    let other = skill(&root, "other", "secret", "private");
    fs::remove_file(other.join("SKILL.md")).unwrap();
    symlink(external.join("SKILL.md"), other.join("SKILL.md")).unwrap();
    let kit = SkillsToolkit::discover(&root).await.unwrap();
    assert_eq!(kit.discover_skills().len(), 1);
    assert_eq!(
        kit.skills().next().unwrap().resources,
        ["normal", "refs/doc"]
    );
    for bad in ["alias", "link", "header"] {
        assert_eq!(
            kit.read_resource("guide", bad).await,
            Err(SkillError::UnknownResource)
        );
    }
    fs::remove_file(safe.join("alias")).unwrap();
    fs::remove_file(safe.join("normal")).unwrap();
    symlink(external.join("doc"), safe.join("normal")).unwrap();
    fs::rename(safe.join("refs"), safe.join("old")).unwrap();
    symlink(&external, safe.join("refs")).unwrap();
    for bad in ["normal", "refs/doc"] {
        assert_eq!(
            kit.read_resource("guide", bad).await,
            Err(SkillError::Unavailable)
        );
    }
    fs::remove_file(safe.join("SKILL.md")).unwrap();
    symlink(external.join("SKILL.md"), safe.join("SKILL.md")).unwrap();
    assert_eq!(kit.load("guide").await, Err(SkillError::Unavailable));
    fs::rename(&safe, root.join("moved")).unwrap();
    symlink(&external, &safe).unwrap();
    assert_eq!(kit.load("guide").await, Err(SkillError::Unavailable));
}
