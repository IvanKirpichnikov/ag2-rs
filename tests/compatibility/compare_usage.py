"""Run a metered delegation in Python and Rust and exchange the source charges."""

import asyncio
import json
import subprocess
from dataclasses import asdict
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent
from ag2.events import (
    ModelMessage, ModelMessageChunk, ModelResponse, ToolCallEvent, ToolCallsEvent,
    Usage, UsageEvent,
)
from ag2.events._serialization import serialize_value
from ag2.testing import TestConfig
from ag2.usage import UsageReport

ROOT = Path(__file__).resolve().parents[2]


def cost(prompt, completion, read, **kwargs):
    return Usage(prompt_tokens=float(prompt), completion_tokens=float(completion),
                 total_tokens=float(prompt + completion), cache_read_input_tokens=float(read), **kwargs)


def common(rust):
    report = {key: rust[key] for key in ("total", "by_model", "by_provider", "by_kind")}
    report["records"] = tuple(
        {key: r[key] for key in ("usage", "kind", "model", "provider", "finish_reason", "label")}
        for r in rust["records"]
    )
    return report


async def main():
    assert version("ag2") == "1.4.5"
    worker = Agent("worker", config=TestConfig(ModelResponse(
        ModelMessage("notes"), model="helper", provider="anthropic", finish_reason="stop",
        usage=cost(5, 2, 3, cache_creation_input_tokens=1, cache_creation_extended_input_tokens=1, thinking_tokens=1),
    )))
    call = ToolCallEvent(name="task_worker", id="delegate", arguments='{"objective":"read"}')
    writer = Agent("writer", tools=[worker.as_tool(description="read")], config=TestConfig(
        ModelResponse(tool_calls=ToolCallsEvent([call]), model="planner", provider="openai",
                      finish_reason="tool_calls", usage=cost(10, 1, 0)),
        ModelMessageChunk("rep"), ModelMessageChunk("ort"),
        ModelResponse(ModelMessage("report"), model="planner", provider="openai",
                      finish_reason="stop", usage=cost(7, 3, 2)),
    ))
    answer = await writer.ask("start")
    report = await answer.usage()
    expected = asdict(report)
    assert report.total.total_tokens == 28 and report.total.cache_read_input_tokens == 5
    assert report.records[0].usage.cache_read_input_tokens == 0
    assert report.by_model["planner"].thinking_tokens is None
    sources = [e for e in await answer.history.get_events() if isinstance(e, UsageEvent)]
    assert len(sources) == 3 and sources[1].agent_name == "worker"
    output = subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "usage", "--", "--exchange"],
        cwd=ROOT, text=True, input=json.dumps([serialize_value(e) for e in sources]),
    )
    rust = json.loads(output)
    for name in ("local", "imported"):
        assert common(rust[name]) == expected, (rust[name], expected)
        assert rust[name]["by_agent"]["worker"]["total_tokens"] == 7
    restored = [UsageEvent.from_dict(e) for e in rust["events"]]
    assert restored[1].agent_name == "worker" and restored[1].task_id
    assert UsageReport.from_events(restored + restored) == report
    print("AG2 1.4.5 ↔ Rust: 3 charges, 2 agents, 2 models, 28 tokens, no duplicate spend")


if __name__ == "__main__":
    asyncio.run(main())
