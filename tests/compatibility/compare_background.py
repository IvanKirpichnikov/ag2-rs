"""Compare immediate tool receipts and delivery to the next parent turn."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, MemoryStream
from ag2.events import (
    MessageEnqueued, ModelRequest, TaskCompleted, TextInput, ToolCallEvent, ToolResultEvent,
)
from ag2.testing import Gate, TestConfig, TrackingConfig
from ag2.tools.subagents import background_agent_tool

ROOT = Path(__file__).resolve().parents[2]


async def main():
    assert version("ag2") == "1.4.5"
    gate = Gate()
    worker = Agent("worker", config=TestConfig(gate, "Found Y."))
    start = ToolCallEvent("background_task_worker", arguments='{"objective":"Find Y"}')
    model = TrackingConfig(TestConfig(start, "Started.", "Still working.", "Done.", persistent=True))
    agent = Agent("desk", config=model, tools=[
        background_agent_tool(worker, description="Search in the background"),
    ])
    stream = MemoryStream()
    async with asyncio.timeout(10):
        first = await agent.ask("Look up Y", stream=stream)
        assert first.body == "Started."
        await gate.wait_until_running(timeout=5)
        second = await first.ask("Status?")
        assert second.body == "Still working."
        async with stream.get(TaskCompleted) as completed, stream.get(MessageEnqueued) as enqueued:
            gate.release()
            task = await completed
            await enqueued
        assert (await second.ask("Any news?")).body == "Done."

    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "background"],
        cwd=ROOT, text=True,
    ))
    x, y = rust["ids"]
    assert x != y and len(x) == len(y) == len(task.task_id) == 32
    receipt = rust["receipts"][1].replace(y, task.task_id)
    assert ToolResultEvent.from_call(start, receipt) in model.calls[1].messages
    parts = [TextInput(text.replace(y, task.task_id)) for text in rust["parts"] if x not in text]
    requests = [m for m in model.calls[-1].messages if isinstance(m, ModelRequest)]
    assert requests[-1] == ModelRequest(parts)
    assert len(parts) == 2 and stream.pending_messages == []
    print("AG2 1.4.5 ↔ Rust: background receipt, intervening turn, next-turn outcome")


if __name__ == "__main__":
    asyncio.run(main())
