import logging
from collections.abc import Sequence
from contextlib import AsyncExitStack
from dataclasses import dataclass

import mcp
from mcp.types import TextContent, Tool

logger = logging.getLogger(__name__)

_CALL_TIMEOUT_S = 20.0


@dataclass
class Browser:
    client: mcp.Client
    declarations: list[dict]

    @property
    def names(self) -> set[str]:
        return {d["name"] for d in self.declarations}

    async def call(self, name: str, args: dict[str, object]) -> dict[str, object]:
        result = await self.client.call_tool(name, args, read_timeout_seconds=_CALL_TIMEOUT_S)
        text = "\n".join(b.text for b in result.content if isinstance(b, TextContent))
        return {"error": "failed", "detail": text} if result.is_error else {"ok": True, "result": text}


def to_declarations(tools: Sequence[Tool]) -> list[dict]:
    return [
        {
            "name": t.name,
            "description": t.description or "",
            # Gemini takes plain JSON Schema here; the "$schema" marker is not part of it.
            "parameters_json_schema": {k: v for k, v in t.input_schema.items() if k != "$schema"},
        }
        for t in tools
    ]


async def connect(stack: AsyncExitStack, url: str | None) -> Browser | None:
    if not url:
        logger.info("browser tools off: DESKDIVE_BROWSER_MCP_URL is not set")
        return None
    try:
        client = await stack.enter_async_context(mcp.Client(url))
        tools = (await client.list_tools()).tools
    # The bridge is optional: any failure turns browser tools off rather than ending the session.
    # Not logged with exc_info, because the exception text carries the bridge URL and its secret.
    except Exception as exc:  # noqa: BLE001
        logger.warning("browser tools off: cannot reach the Brave MCP bridge", extra={"error_type": type(exc).__name__})
        return None
    logger.info("browser tools on", extra={"tools": [t.name for t in tools]})
    return Browser(client, to_declarations(tools))
