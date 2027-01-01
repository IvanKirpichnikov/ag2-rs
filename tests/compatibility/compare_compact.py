"""Replay a recorded action prefix before and after the same compaction."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, TextInput, tool
from ag2.compact import SummarizeCompact, TailWindowCompact
from ag2.events import (
    ModelMessage, ModelRequest, ModelResponse, ToolCallEvent, ToolCallsEvent,
    ToolResultEvent, ToolResultsEvent,
)
from ag2.events._serialization import serialize_value
from ag2.extensions.compaction_verifier import compact_context, make_boundary, resumable_cuts
from ag2.testing import TestConfig

ROOT = Path(__file__).resolve().parents[2]
EXECUTIONS = []


@tool
async def lookup(key: str) -> str:
    EXECUTIONS.append(key)
    return key


def history():
    events = [
        ModelRequest([TextInput("begin")]), ModelResponse(ModelMessage("ready")),
        ModelRequest([TextInput("look up both keys")]),
    ]
    for key in ["first", "second"]:
        # IDs are unique only within a single tool round.
        call = ToolCallEvent("lookup", id="a", arguments=json.dumps({"key": key}))
        calls = ToolCallsEvent([call])
        result = ToolResultEvent.from_call(call, "stored " + key)
        events += [ModelResponse(tool_calls=calls), calls, call, result, ToolResultsEvent([result])]
    return events + [ModelResponse(ModelMessage("done"))]


def normalize(check):
    for event in check["post"]:
        if event["__event__"] == "ag2.compact.CompactionSummary":
            event.pop("created_at", None)
    return check


async def main():
    assert version("ag2") == "1.4.5"
    events = history()
    source = json.dumps([serialize_value(event) for event in events])
    expected = []
    cuts = resumable_cuts(events)
    assert cuts == [8, 13]
    for cut in cuts:
        boundary = make_boundary(events, cut)
        agent = Agent("desk", config=TestConfig("resumed"), tools=[lookup])
        assert (await agent.resume(*boundary.context)).body == "resumed"
        for strategy in [
            TailWindowCompact(target=5),
            SummarizeCompact(target=5, config=TestConfig("prior work")),
            TailWindowCompact(target=2),
        ]:
            post = await compact_context(strategy, boundary)
            assert (await agent.resume(*post.events)).body == "resumed"
            expected.append(normalize(dict(
                cut=boundary.cut, actions=[a.signature for a in boundary.prefix],
                post=[serialize_value(e) for e in post.events],
            )))
    assert not EXECUTIONS
    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "compact", "--", "--compare"],
        input=source, cwd=ROOT, text=True,
    ))
    for check, want in zip(rust, expected, strict=True):
        assert normalize(check) == want, (check, want)
    print("AG2 1.4.5 compaction_verifier ↔ Rust: two boundaries, six contexts, no repeated actions")


if __name__ == "__main__":
    asyncio.run(main())
