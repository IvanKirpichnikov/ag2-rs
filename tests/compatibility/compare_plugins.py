"""One invocation plugin, two model calls, then a clean continuation."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, Plugin
from ag2.events import ToolCallEvent, ToolResultEvent, ToolResultsEvent
from ag2.testing import TestConfig, TrackingConfig

ROOT = Path(__file__).resolve().parents[2]


async def lookup() -> str:
    """Get item availability."""
    return "in stock"


async def main():
    assert version("ag2") == "1.4.5"
    call = ToolCallEvent(name="lookup", arguments="{}")
    model = TrackingConfig(TestConfig(call, "available", "next", persistent=True))
    agent = Agent("desk", config=model, prompt="Help")
    reply = await agent.ask("check", plugins=[Plugin(prompt="Use inventory", tools=[lookup])])
    await reply.ask("next")
    assert model.calls[1].messages[-1] == ToolResultsEvent([ToolResultEvent.from_call(call, "in stock")])
    calls = [
        {"tools": [tool.function.name for tool in c.tools], "prompt": "\n".join(c.prompt)}
        for c in model.calls
    ]
    assert [c["tools"] for c in calls] == [["lookup"], ["lookup"], []]
    assert [c["prompt"] for c in calls] == ["Help\nUse inventory"] * 2 + ["Help"]
    rust = subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "plugins"],
        cwd=ROOT, text=True,
    )
    assert json.loads(rust) == calls
    print("AG2 1.4.5 ↔ Rust: per-run tool and prompt, no leakage into continuation")


if __name__ == "__main__":
    asyncio.run(main())
