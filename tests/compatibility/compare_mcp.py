"""Cross the AG2 Python/Rust boundary in both directions over real MCP stdio."""

import asyncio
import json
import subprocess
import sys
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent
from ag2.mcp import MCPServer
from ag2.testing import TestConfig
from mcp import ClientSession
from mcp.client.stdio import StdioServerParameters, stdio_client

ROOT = Path(__file__).resolve().parents[2]


def build():
    build = subprocess.run(
        ["cargo", "build", "--locked", "--message-format=json", "-p", "ag2",
         "--features", "mcp", "--example", "mcp"],
        cwd=ROOT, text=True, stdout=subprocess.PIPE, check=True,
    )
    return next(
        record["executable"] for record in map(json.loads, build.stdout.splitlines())
        if record.get("executable") and record["target"]["name"] == "mcp"
    )


async def exercise():
    assert version("ag2") == "1.4.5"
    exe = build()
    server = StdioServerParameters(command=exe, args=["--serve"], env={"TOKIO_WORKER_THREADS": "1"})
    async with stdio_client(server) as streams, ClientSession(*streams) as session:
        await session.initialize()
        tools = await session.list_tools()
        assert [tool.name for tool in tools.tools] == ["ask"]
        first = await session.call_tool("ask", {"message": "Suggest a teaching aid."})
        assert not first.is_error
        assert first.content[0].text == "Use a map with labelled rivers."
        handle = first.meta["ai.ag2/conversation"]
        follow = await session.call_tool("ask", {"message": "What else?", "conversation": handle})
        assert follow.content[0].text == "Add a scale."
        assert follow.meta["ai.ag2/conversation"] == handle

    # Start the Rust client with this same script as a Python AG2 server.
    probe = subprocess.run(
        [exe, "--client", sys.executable, str(Path(__file__).resolve()), "--serve"],
        cwd=ROOT, check=True, capture_output=True, text=True, timeout=60,
    )
    assert "geographer → Python geography tool" in probe.stdout, probe.stdout
    print(f"AG2 {version('ag2')} ↔ Rust MCP stdio: discovery, invocation and conversation handles OK")


if __name__ == "__main__":
    if "--serve" in sys.argv:
        agent = Agent("geographer", config=TestConfig("Python geography tool"))
        asyncio.run(MCPServer(agent).run_stdio())
    else:
        asyncio.run(exercise())
