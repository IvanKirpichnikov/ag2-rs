"""Resume copies cut before, during and after a two-call AG2 tool round."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, tool
from ag2.events import (
    ModelRequest, ModelResponse, ToolCallEvent, ToolCallsEvent, ToolResultEvent,
    ToolResultsEvent,
)
from ag2.events._serialization import serialize_value
from ag2.testing import TestConfig
from compare_events import text_parts, tool_result

ROOT = Path(__file__).resolve().parents[2]
VISITS = []


def read(key):
    VISITS.append(key)
    return "value-" + key


@tool
async def lookup(key: str) -> str:
    return read(key)


def cuts(history):
    before = next(i for i, e in enumerate(history) if isinstance(e, ToolCallsEvent))
    partial = next(i for i, e in enumerate(history) if isinstance(e, ToolResultEvent))
    end = next(i for i, e in enumerate(history) if isinstance(e, ToolResultsEvent))
    return [
        history[:before + 1], history[:partial + 1], history[:end], history[:end + 1],
    ]


def decode(raw):
    # A closed set of decoder types for this text-only migration.
    classes = [ModelRequest, ModelResponse, ToolCallEvent, ToolCallsEvent,
               ToolResultEvent, ToolResultsEvent]
    cls = {f"{c.__module__}.{c.__name__}": c for c in classes}[raw["__event__"]]
    return cls.from_dict(raw, field_decoders={
        "parts": text_parts, "result": tool_result,
        "results": lambda entries: [decode(e) for e in entries],
    })


async def resume_in_python(fragment):
    """The owner explicitly reconciles this idempotent fixture by call ID."""
    assert all(isinstance(e, (ModelRequest, ModelResponse, ToolCallEvent, ToolCallsEvent,
                              ToolResultEvent, ToolResultsEvent)) for e in fragment)
    calls = next(e.calls for e in fragment if isinstance(e, ToolCallsEvent))
    saved = {e.parent_id: e for e in fragment if isinstance(e, ToolResultEvent)}
    VISITS.clear()
    agent = Agent("migration", tools=[lookup], config=TestConfig("resumed"))
    if isinstance(fragment[-1], ToolCallsEvent):
        # No result has been stored. The fixture's lookups are idempotent.
        reply = await agent.resume(*fragment)
    elif isinstance(fragment[-1], ToolResultsEvent):
        reply = await agent.resume(*fragment)
    else:
        # Never pass the original full calls as a trigger after partial execution.
        missing = []
        for call in calls:
            if call.id not in saved:
                result = ToolResultEvent.from_call(call, read(json.loads(call.arguments)["key"]))
                saved[call.id] = result
                missing.append(result)
        trigger = ToolResultsEvent([saved[c.id] for c in calls])
        reply = await agent.resume(*fragment, *missing, trigger)
    assert reply.body == "resumed"
    executions = sorted(VISITS)
    restored = list(await reply.context.stream.history.get_events())
    group = next(e for e in reversed(restored) if isinstance(e, ToolResultsEvent))
    assert [r.parent_id for r in group.results] == ["a", "b"]
    assert [r.result.parts[0].content for r in group.results] == ["value-a", "value-b"]
    # Repeating delivery after the last result cannot invoke the tools again.
    await agent.resume(*restored[:restored.index(group) + 1])
    assert sorted(VISITS) == executions
    return executions


async def main():
    assert version("ag2") == "1.4.5"
    calls = [ToolCallEvent(name="lookup", id=k, arguments=json.dumps({"key": k})) for k in ("a", "b")]
    reply = await Agent("migration", config=TestConfig(calls, "done"), tools=[lookup]).ask("lookup")
    original = list(await reply.context.stream.history.get_events())
    copies = cuts(original)
    before = list(map(serialize_value, original))
    probe = subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "replay"],
        cwd=ROOT, input=json.dumps([list(map(serialize_value, fragment)) for fragment in copies]),
        text=True, capture_output=True,
    )
    if probe.returncode:
        raise RuntimeError(probe.stderr)
    rust = json.loads(probe.stdout)
    assert len(rust["runs"]) == len(copies)
    for fragment, result in zip(copies, rust["runs"], strict=True):
        done = {e.parent_id for e in fragment if isinstance(e, ToolResultEvent)}
        assert result["executed"] == result["pending"] == [k for k in ("a", "b") if k not in done]
        assert result["reply"] == "resumed"
        assert result["results"] == ["value-a", "value-b"]
    assert list(map(serialize_value, original)) == before

    history = [decode(raw) for raw in rust["archive"]]
    before = list(map(serialize_value, history))
    for fragment, expected in zip(cuts(history), [["a", "b"], ["b"], [], []], strict=True):
        assert await resume_in_python(fragment) == expected
    assert list(map(serialize_value, history)) == before
    print("AG2 1.4.5 ↔ Rust: 4 cuts in each direction, recorded actions preserved")


if __name__ == "__main__":
    asyncio.run(main())
