"""Check Rust output against AG-UI's generated models and Python AG2."""
import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag_ui.core import AgentCapabilities, Event, PROTOCOL_VERSION, RunAgentInput
from pydantic import TypeAdapter

from ag2 import Agent
from ag2.ag_ui import AGUIStream
from ag2.testing import TestConfig
from ag2.events import ModelMessageChunk

ROOT = Path(__file__).resolve().parents[2]


def check_turn(events):
    adapter = TypeAdapter(Event)
    for event in events:
        adapter.validate_python(event)
    assert events[0]["type"] == "RUN_STARTED"
    assert events[-1]["type"] == "RUN_FINISHED"
    assert events[0]["runId"] == events[-1]["runId"] == "first"
    assert events[0]["threadId"] == events[-1]["threadId"] == "chat"
    assert events[0]["protocolVersion"] == PROTOCOL_VERSION
    text = [event for event in events if event["type"].startswith("TEXT_MESSAGE_")]
    if len(text) == 1:
        assert text[0]["type"] == "TEXT_MESSAGE_CHUNK"
    else:
        assert text[0]["type"] == "TEXT_MESSAGE_START"
        assert text[-1]["type"] == "TEXT_MESSAGE_END"
    assert len({event["messageId"] for event in text}) == 1
    assert "".join(event.get("delta", "") for event in text) == "hello"
    return [(event["type"], event.get("delta")) for event in text]


async def main():
    assert version("ag2") == "1.4.5"
    request = RunAgentInput.model_validate({
        "threadId": "chat", "runId": "first", "protocolVersion": PROTOCOL_VERSION,
        "messages": [{"id": "u1", "role": "user", "content": "hi"}],
        "state": {}, "context": [], "tools": [], "forwardedProps": {},
    })
    async def dispatch(*steps):
        async with AGUIStream(Agent("desk", config=TestConfig(*steps))) as stream:
            return [
                json.loads(line.removeprefix("data:").strip())
                async for chunk in stream.dispatch(request)
                for line in chunk.splitlines()
                if line.startswith("data:")
            ]

    python = await dispatch("hello")
    streamed = await dispatch(ModelMessageChunk("hel"), ModelMessageChunk("lo"), "hello")
    result = subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2-ag-ui",
         "--example", "ag_ui_compatibility"],
        cwd=ROOT, input=request.model_dump_json(by_alias=True, exclude_none=True),
        text=True, capture_output=True,
    )
    if result.returncode:
        raise RuntimeError(result.stderr)
    rust = json.loads(result.stdout)
    AgentCapabilities.model_validate(rust["capabilities"])
    assert check_turn(rust["events"]) == check_turn(python)
    assert check_turn(rust["streamed"]) == check_turn(streamed)
    print(f"AG2 {version('ag2')} ↔ Rust AG-UI {PROTOCOL_VERSION} text, event sequence and capabilities OK")


if __name__ == "__main__":
    asyncio.run(main())
