"""Exercise all search tools through agents, intercepting SDK requests locally."""
import asyncio
import json
import os
import subprocess
from dataclasses import asdict
from importlib.metadata import version
from pathlib import Path
from unittest.mock import patch

import httpx
from ag2 import Agent
from ag2.events import DataInput, ImageInput, ToolCallEvent
from ag2.testing import TestConfig, TrackingConfig
from ag2.tools.search.duckduckgo import DuckDuckSearchTool
from ag2.tools.search.perplexity import PerplexitySearchToolkit
from ag2.tools.search.tavily import TavilySearchTool

ROOT = Path(__file__).resolve().parents[2]


class LocalDDGS:
    def text(self, query, **options):
        assert query == "rust"
        assert options == {"region": "us-en", "safesearch": "moderate", "max_results": 5}
        return [{"title": "Rust", "href": "https://doc.test", "body": "guide"}]


async def main():
    assert version("ag2") == "1.4.5"
    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--features",
         "duckduckgo,tavily,perplexity", "--example", "search"], cwd=ROOT, text=True,
    ))
    requests = []

    async def send(client, request, **kwargs):
        data = rust["fixtures"][len(requests)]
        requests.append(request)
        return httpx.Response(200, json=data, request=request)

    tools = [
        DuckDuckSearchTool(client=LocalDDGS()),
        TavilySearchTool(api_key="local", max_results=2),
        PerplexitySearchToolkit(api_key="local"),
    ]
    names = ["duckduckgo_search", "tavily_search", "perplexity_search", "perplexity_answer"]
    calls = [ToolCallEvent(name=name, arguments='{"query":"rust"}') for name in names]
    model = TrackingConfig(TestConfig(*calls, "done"))
    with patch.dict(os.environ, {"no_proxy": "*", "NO_PROXY": "*"}), patch.object(httpx.AsyncClient, "send", send):
        await Agent("desk", config=model, tools=tools).ask("Find Rust docs")

    assert [r.url.path for r in requests] == ["/search", "/search", "/chat/completions"]
    assert all(r.headers["authorization"] == "Bearer local" for r in requests)
    assert all(r.headers["x-pplx-integration"] == "ag2/1.4.5" for r in requests[1:])
    assert [json.loads(r.content) for r in requests] == rust["bodies"]
    parts = []
    for call, request in zip(calls, model.calls[1:], strict=True):
        [result] = request.messages[-1].results
        assert result.parent_id == call.id
        data, *images = result.result.parts
        assert isinstance(data, DataInput)
        assert all(part == ImageInput(url=part.url) for part in images)
        parts.append([asdict(data.data), *(part.url for part in images)])
    assert parts == rust["results"]
    print("DuckDuckGo, Tavily, Perplexity search and Sonar requests and tool results match AG2")


if __name__ == "__main__":
    asyncio.run(main())
