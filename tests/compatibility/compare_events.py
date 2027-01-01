"""Cross the task, delegation and failure event boundary in both directions."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path
from uuid import UUID

from ag2 import Agent, TextInput, ToolResult
from ag2.events import (
    AggregationCheckpoint, AggregationCompleted, AggregationFailed, AggregationStarted,
    CompactionCompleted, CompactionFailed, CompactionStarted, EventLogFailed,
    ObserverCompleted, ObserverStarted,
    ChildEvent, DeliveryFailed, DownEvent, ModelMessageChunk, ModelRequest, TaskCancelled,
    TaskCompleted, TaskExpired, TaskFailed, TaskProgress, TaskStarted,
    ToolCallEvent, ToolErrorEvent, ToolResultsEvent, TransientChildEvent,
    TransientDownEvent,
)
from ag2.events._serialization import serialize_value
from ag2.testing import TestConfig

ROOT = Path(__file__).resolve().parents[2]


def text_parts(parts):
    # Input is polymorphic. Only TextInput is allowed in these fixtures.
    assert all(p.get("__event__") == "ag2.events.input_events.TextInput" for p in parts)
    return [TextInput.from_dict(p) for p in parts]


def tool_result(record):
    assert record["__dataclass__"] == "ag2.events.tool_events.ToolResult"
    data = record["data"]
    return ToolResult(parts=text_parts(data["parts"]), final=data["final"], metadata=data["metadata"])


def inner_request(record):
    assert record["__event__"] == "ag2.events.input_events.ModelRequest"
    return ModelRequest.from_dict(record, field_decoders={"parts": text_parts})


async def main():
    assert version("ag2") == "1.4.5"
    reply = await Agent("worker", config=TestConfig("ok")).ask(
        "private prompt", capability="research",
    )
    history = await reply.context.stream.history.get_events()
    started, completed = [e for e in history if isinstance(e, (TaskStarted, TaskCompleted))]
    assert started.task_id == completed.task_id

    task = dict(task_id="t", agent_name="worker", objective="worker")
    route = dict(task_id="t", path=("t",), agent_name="worker")
    call = ToolCallEvent(name="fail", id="call", arguments="{}")
    failure = ToolErrorEvent.from_call(call, RuntimeError("private traceback"))
    strategy = dict(agent="worker", strategy="summary")
    fault = dict(error="private failure", error_type="RuntimeError")
    samples = [
        started, completed, TaskProgress(**task, payload={"state": []}),
        TaskFailed(**task, error=RuntimeError("private model fault")),
        TaskCancelled(**task, reason=""), TaskExpired(**task),
        ChildEvent(**route, inner=failure, origin_event_id="id"),
        TransientChildEvent(**route, inner=ModelMessageChunk("x"), origin_event_id="id"),
        DownEvent(**route, inner=started), TransientDownEvent(**route, inner=completed),
        DeliveryFailed(reason="offline"), failure,
        ObserverStarted(name="test"), ObserverCompleted(name="test"),
        CompactionStarted(**strategy, event_count=4),
        CompactionCompleted(**strategy, events_before=4, events_after=2),
        CompactionFailed(**strategy, **fault),
        AggregationStarted(**strategy, event_count=5),
        AggregationCompleted(**strategy, event_count=5),
        AggregationFailed(**strategy, **fault),
        AggregationCheckpoint(pending_call_ids=["x"], work_events_before=3),
        EventLogFailed(agent="worker", **fault),
    ]
    archive = list(map(serialize_value, samples))
    archive[0]["future_field"] = {"empty": "", "null": None}
    archive.append(serialize_value(ToolResultsEvent(results=[failure])))
    probe = subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "observations"],
        cwd=ROOT, input=json.dumps(archive), text=True, capture_output=True,
    )
    if probe.returncode:
        raise RuntimeError(probe.stderr)
    rust = json.loads(probe.stdout)
    assert rust["classified"] == len(samples)
    assert rust["archive"] == archive
    assert [m["content"] for m in rust["public"]] == ["Tool execution failed"]
    assert "private" not in json.dumps(rust["public"])
    assert "private" not in json.dumps(rust["native"])

    expected = [
        TaskStarted, TaskCompleted, TaskStarted, TaskFailed,
        TaskStarted, TaskCancelled, ToolErrorEvent, ChildEvent,
    ]
    assert len(rust["native"]) == len(expected)
    # The application chooses decoders. No import is derived from input.
    decoded = []
    for cls, raw in zip(expected, rust["native"], strict=True):
        assert raw.pop("__event__") == f"{cls.__module__}.{cls.__qualname__}"
        if cls is ChildEvent:
            # Python's generic BaseEvent annotation requires a field decoder.
            child = cls.from_dict(raw, field_decoders={"inner": inner_request})
            assert child.inner.parts[0].content == "nested"
            assert child.path == ("delegated",)
        elif cls is ToolErrorEvent:
            decoded.append(cls.from_dict(raw, field_decoders={"result": tool_result}))
        else:
            decoded.append(cls.from_dict(raw))
    for start, end in zip(decoded[:6:2], decoded[1:6:2], strict=True):
        assert start.task_id == end.task_id
        assert start.objective == start.agent_name == "worker"
        assert start.spec.capability == "research"
    assert isinstance(decoded[1].task_stream, UUID)
    assert decoded[1].result == completed.result == "ok"
    assert str(decoded[3].error) == "Model request failed"
    assert decoded[5].reason == "cancelled"
    assert str(decoded[6].error) == "Tool execution failed"
    assert decoded[6].result.parts[0].content == "Tool execution failed"
    print(f"AG2 {version('ag2')} ↔ Rust: {len(archive)} archived and {len(expected)} native lifecycle and failure events OK")


if __name__ == "__main__":
    asyncio.run(main())
