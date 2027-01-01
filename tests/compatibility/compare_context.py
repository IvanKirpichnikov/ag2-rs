"""Compare a dynamic instruction and all three binding scopes during delegation."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, Context, Scope, ScopedValue
from ag2.events import ToolCallEvent
from ag2.testing import TestConfig, TrackingConfig

ROOT = Path(__file__).resolve().parents[2]


async def revise(ctx: Context) -> str:
    """Save the requested language."""
    assert "local" not in ctx.variables
    language = ctx.variables["language"]
    ctx.variables["language"] = "changed in child"
    ctx.variables["result"] = language
    return "saved"


async def instructions(ctx: Context) -> str:
    return f"Write in {ctx.variables['language']}"


async def main():
    assert version("ag2") == "1.4.5"
    worker = Agent(
        "editor", config=TestConfig(ToolCallEvent(name="revise", arguments="{}"), "edited"),
        tools=[revise],
    )
    model = TrackingConfig(TestConfig(
        ToolCallEvent(name="task_editor", arguments='{"objective":"edit"}'), "ready",
    ))
    agent = Agent("desk", config=model, prompt=instructions, variables={
        "language": "en", "local": ScopedValue(1, Scope.LOCAL), "result": ScopedValue("", Scope.SHARED),
    }, tools=[worker.as_tool(description="Delegate edits")])
    reply = await agent.ask("start", variables={"language": "ru"})
    prompts = ["\n".join(call.prompt) for call in model.calls]
    values = {k: reply.context.variables[k] for k in ("language", "local", "result")}
    assert prompts == ["Write in ru", "Write in ru"]
    assert values == {"language": "ru", "local": 1, "result": "ru"}
    rust = subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "context"],
        cwd=ROOT, text=True,
    )
    assert json.loads(rust) == {"prompts": prompts, "variables": values}
    print("AG2 1.4.5 ↔ Rust: dynamic instructions, local, copied and shared variables")


if __name__ == "__main__":
    asyncio.run(main())
