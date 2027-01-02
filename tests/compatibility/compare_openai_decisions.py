"""Compare OpenAI Decisions request bodies, labels and usage with AG2 on a mock transport."""

import asyncio
import json
import subprocess
from dataclasses import asdict, dataclass
from enum import Enum, IntEnum
from importlib.metadata import version
from pathlib import Path
from typing import Annotated

import httpx2
from ag2 import Agent
from ag2.config import OpenAIDecisionsConfig
from ag2.response import Question, ResponseSchema
from ag2.spec import AgentSpec

ROOT = Path(__file__).resolve().parents[2]


class Team(str, Enum):
    BILLING = "billing"
    """Handles payments."""
    SUPPORT = "support"
    """Repairs devices."""


class Rank(IntEnum):
    LOW = 0
    NEEDS_HELP = 1
    URGENT = 2
    """No workaround."""


@dataclass
class Report:
    rank: Annotated[Rank, Question("How urgent?")]
    team: Annotated[Team, Question("Which team?")]
    waiting: Annotated[bool, Question("Waiting?")]


@dataclass
class EmbeddedReview:
    data: Annotated[bool, Question("Is it valid?")]


def fixture(*answers):
    return {
        "model": "gpt-6-luna",
        "answers": answers,
        "usage": {
            "input_tokens": 13, "output_tokens": 2, "total_tokens": 15,
            "input_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 1},
            "output_tokens_details": {"reasoning_tokens": 2},
        },
    }


async def ask(schema, data):
    requests = []

    def respond(request):
        assert request.url.path == "/v1/decisions"
        requests.append(json.loads(request.content))
        return httpx2.Response(200, json=data)

    async with httpx2.AsyncClient(transport=httpx2.MockTransport(respond)) as http:
        config = OpenAIDecisionsConfig(
            api_key="local", base_url="https://local.invalid/v1", http_client=http,
            safety_identifier="opaque", boolean_threshold=0.7,
        )
        if isinstance(schema, AgentSpec):
            agent = schema.to_agent(config=config)
        else:
            agent = Agent("desk", prompt="Classify.", config=config, response_schema=schema)
        reply = await agent.ask("Refund")
        result = await reply.content()
        [request] = requests
        if isinstance(schema, AgentSpec):
            result = json.loads(result)
        elif schema in (Report, EmbeddedReview):
            result = asdict(result)
        return dict(request=request, value=result,
                    answers=reply.response.metadata, usage=asdict(reply.response.usage))


async def main():
    assert version("ag2") == "1.4.5"
    predicate = dict(name="answer", type="predicate", probability=0.7)
    choice = dict(name="answer", type="choice", choice="billing", confidence=0.8,
                  probabilities=[dict(value="billing", probability=0.8), dict(value="support", probability=0.2)])
    score = dict(name="answer", type="score", score=1.5, confidence=0.6,
                 probabilities=[dict(value=i, label=label, probability=p)
                                for i, (label, p) in enumerate([("Low", 0.1), ("Needs help", 0.3), ("Urgent", 0.6)])])
    fixtures = [fixture(predicate), fixture(choice), fixture(score),
                fixture(dict(choice, name="team"), dict(predicate, name="waiting"), dict(score, name="rank"))]
    spec = AgentSpec.from_agent(Agent("desk", response_schema=ResponseSchema(bool, description="Can we refund?")))
    fixtures.extend([fixture(dict(predicate, name="data")), fixture(predicate)])
    expected = [await ask(schema, data)
                for schema, data in zip([bool, Team, Rank, Report, EmbeddedReview, spec], fixtures, strict=True)]
    actual = json.loads(subprocess.check_output([
        "cargo", "run", "--quiet", "--locked", "-p", "ag2-openai", "--example", "openai_decisions",
    ], cwd=ROOT, input=json.dumps([fixtures, spec.model_dump()]), text=True))
    for got, want in zip(actual, expected, strict=True):
        for key in ["request", "value", "answers"]:
            assert got[key] == want[key], (key, got[key], want[key])
        for key in ["prompt_tokens", "completion_tokens", "total_tokens", "thinking_tokens",
                    "cache_read_input_tokens", "cache_creation_input_tokens"]:
            assert got["usage"][key] == want["usage"][key], (key, got["usage"], want["usage"])
        assert got["usage"]["total_tokens"] == 15
    print("OpenAI Decisions: AG2 1.4.5 and Rust agree on six requests, answers and usage")


if __name__ == "__main__":
    asyncio.run(main())
