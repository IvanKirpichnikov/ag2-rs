"""Check Gemini decision media, questions, typed answers and usage against AG2 offline."""

import asyncio
import json
import os
import subprocess
from dataclasses import asdict, dataclass
from enum import Enum, IntEnum
from importlib.metadata import version
from pathlib import Path
from typing import Annotated

import httpx2
from ag2 import Agent, ImageInput
from ag2.config import GeminiDecisionsConfig
from ag2.response import Question

ROOT = Path(__file__).resolve().parents[2]


class Queue(str, Enum):
    PAYMENTS = "payments"
    """Receipts and returns."""
    ACCOUNTS = "accounts"
    """Account access."""


class Impact(IntEnum):
    ONE_USER = 0
    """An individual."""
    TEAM = 1
    EVERYONE = 2


@dataclass
class Ticket:
    impact: Annotated[Impact, Question("Who is affected?")]
    receipt: Annotated[bool, Question("Is there a receipt?")]
    queue: Annotated[Queue, Question("Route to?")]


def fixture(**answers):
    return {
        "answers": answers,
        "usage": {
            "total_input_tokens": 19, "total_cached_tokens": 4,
            "total_output_tokens": 3, "total_thought_tokens": 2, "total_tokens": 22,
        },
    }


async def ask(schema, data):
    requests = []

    def respond(request):
        assert request.url.path == "/v1beta/decisions"
        assert request.headers["x-goog-api-key"] == "local"
        requests.append(json.loads(request.content))
        return httpx2.Response(200, json=data)

    async with httpx2.AsyncClient(transport=httpx2.MockTransport(respond)) as http:
        config = GeminiDecisionsConfig(
            api_key="local", http_client=http, boolean_threshold=0.75,
            question_instructions="Check the attachment.",
        )
        agent = Agent("desk", prompt="Triage.", config=config, response_schema=schema)
        reply = await agent.ask(
            "Ticket", "Refund", ImageInput(data=b"hi", media_type="image/png"),
            ImageInput("https://cdn.example/receipt.jpeg"),
        )
        result = await reply.content()
        [request] = requests
        return dict(request=request, value=asdict(result) if schema is Ticket else result,
                    answers=reply.response.metadata, usage=asdict(reply.response.usage))


async def main():
    assert version("ag2") == "1.4.5"
    predicate = dict(type="noul", noul=0.75, confidence=0.75)
    choice = dict(type="choice", choice="payments", confidence=0.8,
                  probabilities={"payments": 0.8, "accounts": 0.2})
    score = dict(type="score", score=0.9, confidence=0.55, legend={},
                 probabilities={"0": 0.55, "1": 0.0, "2": 0.45})
    fixtures = [fixture(answer=predicate), fixture(answer=choice), fixture(answer=score),
                fixture(queue=choice, receipt=predicate, impact=dict(score, probabilities={}))]
    expected = [await ask(schema, data)
                for schema, data in zip([bool, Queue, Impact, Ticket], fixtures, strict=True)]
    assert expected[2]["value"] == 0 and expected[3]["value"]["impact"] == 1
    actual = json.loads(subprocess.check_output([
        "cargo", "run", "--quiet", "--locked", "-p", "ag2-gemini", "--example", "gemini_decisions",
    ], cwd=ROOT, input=json.dumps(fixtures), text=True))
    for got, want in zip(actual, expected, strict=True):
        for key in ["request", "value", "answers"]:
            assert got[key] == want[key], (key, got[key], want[key])
        for key in ["prompt_tokens", "completion_tokens", "cache_read_input_tokens",
                    "thinking_tokens", "total_tokens"]:
            assert got["usage"][key] == want["usage"][key], (key, got["usage"], want["usage"])
    print("Gemini Decisions: AG2 1.4.5 and Rust agree on media, questions, values, metadata and usage")


if __name__ == "__main__":
    # The SDK initializes a second client even when given a mock transport.
    os.environ["NO_PROXY"] = os.environ["no_proxy"] = "*"
    asyncio.run(main())
