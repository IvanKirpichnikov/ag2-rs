"""Compare progressive disclosure, catalog ordering and last-runtime precedence."""
import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path
from tempfile import TemporaryDirectory

from ag2 import Agent
from ag2.events import ToolCallEvent
from ag2.testing import TestConfig, TrackingConfig
from ag2.tools.skills import SkillPlugin, SkillsToolkit

ROOT = Path(__file__).resolve().parents[2]


def skill(root, name, description, body):
    path = root / name
    path.mkdir(parents=True)
    (path / "SKILL.md").write_text(
        f"---\nname: {name}\ndescription: {description}\n---\n{body}\n", encoding="utf-8"
    )
    return path


async def main():
    assert version("ag2") == "1.4.5"
    with TemporaryDirectory() as tmp:
        shared, project = Path(tmp) / "shared", Path(tmp) / "project"
        skill(shared, "report", "Default report", "Hidden default")
        skill(shared, "citations", "Check sources", "Hidden until activated")
        report = skill(project, "report", "'Write <research> & review'", "Use the outline.")
        (report / "references").mkdir()
        (report / "references/outline.md").write_text("# Выводы\n", encoding="utf-8")
        config = TrackingConfig(TestConfig(
            ToolCallEvent("load_skill", arguments='{"name":"report"}'),
            ToolCallEvent("read_skill_resource", arguments='{"name":"report","resource":"references/outline.md"}'),
            "done",
        ))
        await Agent("editor", config=config, plugins=[SkillPlugin(shared, project)]).ask("Prepare a report")
        first, *following = config.calls
        [prompt] = first.prompt
        expected = {
            "skills": SkillsToolkit(shared, project).discover_skills(),
            "prompt": prompt,
            "tools": [tool.function.name for tool in first.tools],
            "results": [c.messages[-1].results[0].result.parts[0].content for c in following],
        }
        rust = json.loads(subprocess.check_output(
            ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--features", "skills",
             "--example", "skills", "--", shared, project], cwd=ROOT, text=True,
        ))
        assert rust == expected, (rust, expected)
        print("AG2 skill catalog, plugin prompt, tool availability, instructions and resource match")


if __name__ == "__main__":
    asyncio.run(main())
