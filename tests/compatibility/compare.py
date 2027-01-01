"""Compare the Rust agent to Python AG2 v1.4.5 using identical scripted model calls."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, DataInput, ImageInput, TextInput, ToolResult, tool
from ag2.events import FileIdInput, ModelRequest, ToolCallEvent
from ag2.events._serialization import serialize_value
from ag2.testing import TestConfig

ROOT = Path(__file__).resolve().parents[2]


@tool
async def add(x: int, y: int) -> int:
    return x + y


@tool
async def done() -> ToolResult:
    return ToolResult("complete", final=True)


def normalize(data):
    if isinstance(data, list):
        return [normalize(item) for item in data]
    if isinstance(data, dict):
        result = {k: normalize(v) for k, v in data.items() if k != "created_at"}
        if result.get("__dataclass__") == "ag2.events.types.Usage":
            for key in ("prompt_tokens", "completion_tokens", "total_tokens"):
                if result["data"][key] is None:
                    result["data"][key] = 0
        if "arguments" in result:
            result["arguments"] = json.loads(result["arguments"])
        return result
    return data


async def main():
    assert version("ag2") == "1.4.5"
    provider = TestConfig(
        ToolCallEvent(name="add", arguments='{"x":3,"y":4}', id="call-1"),
        "seven",
        "fourteen",
        "new",
        persistent=True,
    )
    agent = Agent("calculator", tools=[add], config=provider)
    reply = await agent.ask("sum?")
    events = [serialize_value(event) for event in await reply.context.stream.history.get_events()]
    follow = await reply.ask("double?")
    separate = await agent.ask("fresh")
    media = serialize_value(ModelRequest([
        TextInput("read"), DataInput({"__enum__": "tag", "x": 3}),
        ImageInput(data=b"abc", media_type="image/png"), ImageInput("https://example.com/image.jpg"),
        FileIdInput("file", filename="foo.pdf"),
    ]))
    typed = await Agent("typed", config=TestConfig('{"data":42}'), response_schema=int).ask("answer")
    end = await Agent("end", tools=[done], config=TestConfig(
        ToolCallEvent(name="done", arguments="{}", id="end-1"),
    )).ask("finish")
    final = [serialize_value(event) for event in await end.context.stream.history.get_events()]
    probe = subprocess.run(
        ["cargo", "run", "--locked", "--quiet", "-p", "ag2", "--example", "compatibility"],
        cwd=ROOT, input=json.dumps({"events": events, "media": media}), text=True, capture_output=True,
    )
    if probe.returncode:
        raise RuntimeError(probe.stderr)
    rust = json.loads(probe.stdout)
    assert rust["reply"] == [reply.body, follow.body, separate.body]
    assert normalize(rust["events"]) == normalize(events), rust["events"]
    assert rust["python"] == events
    assert normalize(rust["media"]) == normalize(media)
    assert rust["typed"] == await typed.content() == 42
    assert normalize(rust["final"]) == normalize(final), (rust["final"], final)
    assert [len(req["messages"]) for req in rust["requests"]] == [1, 3, 5, 1]
    assert [m["content"] for m in rust["replay"][0]["messages"]] == ["sum?", "", "7", "seven", "continue"]
    print(f"AG2 {version('ag2')} ↔ Rust: {len(events)+len(final)+1} events, media, typed and final replies, dialogue, isolation, resume OK")


if __name__ == "__main__":
    asyncio.run(main())
