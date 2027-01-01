"""Cross-check a prompted default, a callable and a one-turn native schema."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, PromptedSchema, response_schema
from ag2.testing import TestConfig

ROOT = Path(__file__).resolve().parents[2]


@response_schema
async def items(content: str) -> int:
    return int(content.removeprefix("items="))


async def main():
    assert version("ag2") == "1.4.5"
    raw = ['{"data":1}', "items=2", '{"data":3}', '{"data":4}']
    agent = Agent("desk", config=TestConfig(*raw, persistent=True), response_schema=PromptedSchema(int))
    first = await agent.ask("first")
    second = await first.ask("second", response_schema=items)
    third = await second.ask("third", response_schema=int)
    fourth = await third.ask("fourth")
    replies = [first, second, third, fourth]
    values = [await r.content() for r in replies]
    assert values == [1, 2, 3, 4] and [r.body for r in replies] == raw
    rust = subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "responses"],
        cwd=ROOT, text=True,
    )
    assert json.loads(rust) == {"values": values, "raw": raw}
    print("AG2 1.4.5 ↔ Rust: prompted, callable, native and restored output contracts")


if __name__ == "__main__":
    asyncio.run(main())
