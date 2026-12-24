"""Model adapters for the standard backend: one request per step, history kept on our side.

Each adapter keeps the provider's own history items, so reasoning state (OpenAI encrypted reasoning, Gemini thought
signatures) goes back to the model untouched. Only the newest screenshots stay in that history; older ones are
replaced with a short note so a long task does not resend every frame it has seen.

Tool calls are handed over one by one as the model finishes writing them, so the first can run while the rest of the
reply is still arriving. A call handed over is always kept in the history, even if the request then fails.
"""

import asyncio
import base64
import json
import logging
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Protocol

from google import genai
from google.genai import errors, types
from openai import AsyncOpenAI
from openai.resources.responses.responses import AsyncResponsesConnection
from websockets.exceptions import ConnectionClosed

from desksurf import _native, overlay
from desksurf.logging_config import TRANSCRIPT
from desksurf.settings import DEFAULT_STANDARD_MODEL, Settings

logger = logging.getLogger(__name__)
transcript = logging.getLogger(TRANSCRIPT)

KEEP_SCREENSHOTS = 3
CHAIN_SCREENSHOTS = 10  # OpenAI: once the server holds more than this, start over from the pruned history
# Requests over 272k input tokens are billed at the long-context rate, so the context must stay under 250k. The gap
# to that limit leaves room for the tool results of one step, which arrive after the last compaction.
COMPACT_TOKENS = 200_000
_MAX_RESULT_CHARS = 60_000
_RETRY_AFTER_S = (0.0, 1.0)  # a dropped connection needs no wait; an overloaded server does
_CLOSE_S = 1.0  # taking back control must not wait for a server that does not answer
_TEMPORARY = frozenset({
    "previous_response_not_found", "websocket_connection_limit_reached", "server_error", "server_is_overloaded", "slow_down",
})
_OLD_SCREENSHOT = "[older screenshot removed]"
_WARM_INPUT = [{"role": "user", "content": [{"type": "input_text", "text": "Reply with OK."}]}]
_TRIM_AT = 120  # history items; trimmed back to about half at the next user message
_RATE_LIMIT_RETRIES = 3
_RATE_LIMIT_MAX_WAIT_S = 65.0  # per-minute quotas reset within a minute; longer waits mean a daily quota



@dataclass(frozen=True)
class Heard:
    """One finished stretch of the user's speech: a transcript, or raw audio for a model that hears."""

    text: str | None = None
    audio: bytes | None = None  # WAV


@dataclass(frozen=True)
class Call:
    id: str
    name: str
    args: dict[str, Any]


@dataclass(frozen=True)
class Outcome:
    call: Call
    result: dict[str, Any]
    jpeg: bytes | None = None


OnText = Callable[[str], None]
OnCall = Callable[[Call], None]


class ModelError(Exception):
    def __init__(self, message: str, *, code: str | None = None, status_code: int | None = None) -> None:
        super().__init__(message)
        self.code = code
        self.status_code = status_code


class Brain(Protocol):
    async def warm(self) -> None:
        """Get ready for the first request, so that it does not wait for a connection."""
        ...

    def hear(self, heard: list[Heard], notes: list[str], jpeg: bytes | None) -> None: ...

    def results(self, outcomes: list[Outcome]) -> None: ...

    async def think(self, on_text: OnText, on_call: OnCall) -> None:
        """One model request. If it fails or is cancelled, history keeps the reply up to the last call handed over."""
        ...

    async def close(self) -> None: ...


def _data_url(jpeg: bytes) -> str:
    return "data:image/jpeg;base64," + base64.b64encode(jpeg).decode()


def json_schema(schema: Any) -> Any:
    """Gemini declarations spell types in capitals ("STRING"); JSON Schema wants them lower case."""
    if isinstance(schema, dict):
        return {k: v.lower() if k == "type" and isinstance(v, str) else json_schema(v) for k, v in schema.items()}
    if isinstance(schema, list):
        return [json_schema(v) for v in schema]
    return schema


def openai_tool(decl: dict) -> dict:
    parameters = decl.get("parameters_json_schema") or json_schema(decl.get("parameters")) or {"type": "object", "properties": {}}
    return {"type": "function", "name": decl["name"], "description": decl.get("description", ""), "parameters": parameters, "strict": False}


def _count_screenshots(items: list[dict[str, Any]]) -> int:
    parts = (part for item in items for part in (item.get("content") or item.get("output") or []) if isinstance(part, dict))
    return sum(part.get("type") == "input_image" for part in parts)


def _through_last_call(items: list[dict[str, Any]]) -> list[dict[str, Any]]:
    last = max((i for i, item in enumerate(items) if item["type"] == "function_call"), default=-1)
    return items[: last + 1]


def _readable(items: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """History items for the debug log: the words, the calls and reasoning summaries, without screenshots or encrypted reasoning."""
    lines: list[dict[str, Any]] = []
    for item in items:
        kind = item.get("type")
        if kind == "function_call":
            lines.append({"call": item.get("name"), "args": item.get("arguments")})
            continue
        if kind == "reasoning":
            if summary := [part.get("text") for part in item.get("summary") or []]:
                lines.append({"thinking": summary})
            continue
        parts = item.get("content") or item.get("output") or []
        texts = [part.get("text", "[screenshot]") for part in parts if isinstance(part, dict)] if isinstance(parts, list) else [str(parts)]
        if kind == "function_call_output":
            lines.append({"result": texts})
        elif item.get("role"):
            lines.append({item["role"]: texts})
    return lines


_SHOTS_KEPT = 300


def _save_shot(items: list[dict[str, Any]]) -> str | None:
    """Debug log only: write the newest screenshot of a request beside the log. Returns the file's name."""
    parts = [part for item in items for part in (item.get("content") or item.get("output") or []) if isinstance(part, dict)]
    urls = [part["image_url"] for part in parts if part.get("type") == "input_image"]
    log = next((getattr(handler, "baseFilename", None) for handler in transcript.handlers), None)
    if not urls or log is None:
        return None
    folder = Path(log).with_name("debug-shots")
    name = time.strftime("%H%M%S") + f"-{time.monotonic_ns() // 1_000_000 % 1000:03d}.jpg"
    try:
        folder.mkdir(exist_ok=True)
        (folder / name).write_bytes(base64.b64decode(urls[-1].partition(",")[2]))
        # ponytail: the folder is listed on every request; fine for a few hundred files.
        for old in sorted(folder.glob("*.jpg"), key=lambda path: path.stat().st_mtime)[:-_SHOTS_KEPT]:
            old.unlink()
    except OSError:
        return None
    return name


def _openai_error(event: Any) -> ModelError:
    if event.type == "error":
        error = getattr(event, "error", None) or event
        return ModelError(error.message, code=error.code, status_code=getattr(event, "status", None))
    error = event.response.error
    if error is not None:
        limited = error.code == "rate_limit_exceeded"
        return ModelError(error.message, code=error.code, status_code=429 if limited else None)
    return ModelError(f"response {event.response.status}: {event.response.incomplete_details}")


def _worth_retrying(error: Exception) -> bool:
    if not isinstance(error, ModelError):
        return True  # the connection failed or dropped, for example after an hour or a sleep
    return error.code in _TEMPORARY or (error.status_code is not None and error.status_code >= 500)


async def _receive_reply(
    connection: AsyncResponsesConnection, output: list[dict[str, Any]], on_text: OnText, on_call: OnCall,
) -> Any:
    """Read one reply into output, handing over its text and calls as they arrive. Returns the finished response."""
    caption = ""
    while True:
        event: Any = await connection.recv()
        if event.type == "response.output_text.delta":
            caption += event.delta
            on_text(caption)
        elif event.type == "response.output_item.done":
            item = event.item
            if item.type != "function_call":
                output.append(item.model_dump(exclude_none=True))
            elif item.status in (None, "completed"):
                call = Call(item.call_id, item.name, json.loads(item.arguments or "{}"))
                output.append(item.model_dump(exclude_none=True))
                on_call(call)
        elif event.type == "response.completed":
            return event.response
        elif event.type in {"response.failed", "response.incomplete", "error"}:
            raise _openai_error(event)


class OpenAIBrain:
    """Keeps one WebSocket open and sends only what is new; the server continues from its previous response.

    The full history also stays here, because the server's copy lives only as long as the connection.
    """

    def __init__(
        self, client: AsyncOpenAI, model: str, instructions: str, declarations: list[dict], reasoning: str, *, fast: bool = False,
    ) -> None:
        self.client = client
        self.model = model
        self.items: list[dict[str, Any]] = []
        self._request: dict[str, Any] = {
            "type": "response.create",
            "model": model,
            "instructions": instructions,
            "tools": [openai_tool(d) for d in declarations],
            "parallel_tool_calls": True,
            # The debug log asks for a summary of the model's reasoning; nothing else does, since it only adds output.
            "reasoning": {"effort": reasoning} if transcript.disabled else {"effort": reasoning, "summary": "auto"},
            "store": False,
            "include": ["reasoning.encrypted_content"],
            "context_management": [{"type": "compaction", "compact_threshold": COMPACT_TOKENS}],
            **({"service_tier": "priority"} if fast else {}),
        }
        self._connection: AsyncResponsesConnection | None = None
        self._connecting = asyncio.Lock()
        self._replying = asyncio.Lock()  # one reply at a time on the connection
        self._previous: str | None = None  # the response to continue from; None sends the whole history
        self._sent = 0  # how many items the server already has
        self._closing: set[asyncio.Task[None]] = set()

    def hear(self, heard: list[Heard], notes: list[str], jpeg: bytes | None) -> None:
        text = "\n".join([*notes, *(h.text for h in heard if h.text)])
        if not text:
            return
        if len(self.items) > _TRIM_AT:
            summary = [item for item in self.items[:1] if item.get("type") == "compaction"]
            self.items = self.items[len(self.items) // 2 :]
            while self.items and self.items[0].get("role") != "user":  # never start mid tool call
                self.items.pop(0)
            self.items = summary + self.items
            self._previous = None
        content: list[dict[str, Any]] = [{"type": "input_text", "text": text}]
        if jpeg is not None:
            content.append({"type": "input_image", "image_url": _data_url(jpeg), "detail": "high"})
        self.items.append({"role": "user", "content": content})

    def results(self, outcomes: list[Outcome]) -> None:
        for outcome in outcomes:
            text = json.dumps(outcome.result, default=str)
            if len(text) > _MAX_RESULT_CHARS:
                text = text[:_MAX_RESULT_CHARS] + " [cut: result too long]"
            output: list[dict[str, Any]] = [{"type": "input_text", "text": text}]
            if outcome.jpeg is not None:
                output.append({"type": "input_image", "image_url": _data_url(outcome.jpeg), "detail": "high"})
            self.items.append({"type": "function_call_output", "call_id": outcome.call.id, "output": output})

    def _prune(self) -> None:
        kept = 0
        for item in reversed(self.items):
            parts = item.get("content") if item.get("role") == "user" else item.get("output")
            if not isinstance(parts, list):
                continue
            for i, part in enumerate(parts):
                if part.get("type") == "input_image":
                    kept += 1
                    if kept > KEEP_SCREENSHOTS:
                        parts[i] = {"type": "input_text", "text": _OLD_SCREENSHOT}
                    elif kept > 1:
                        part["detail"] = "low"

    def _next_request(self) -> dict[str, Any]:
        if self._previous is None or _count_screenshots(self.items) > CHAIN_SCREENSHOTS:
            if self._sent:
                logger.info("history resent", extra={"reason": "screenshots" if self._previous else "reset"})
            self._prune()
            self._previous = None
            self._sent = 0
        chain = {"previous_response_id": self._previous} if self._previous else {}
        return {**self._request, **chain, "input": self.items[self._sent :]}

    async def _connect(self) -> AsyncResponsesConnection:
        async with self._connecting:
            if self._connection is None:
                # Pings notice a connection that died while the PC slept, instead of waiting on it.
                options: Any = {"ping_interval": 10, "ping_timeout": 20}
                self._connection = await self.client.responses.connect(websocket_connection_options=options).enter()
            return self._connection

    async def warm(self) -> None:
        started = time.monotonic()
        try:
            connection = await self._connect()
            async with self._replying:
                if self.items:
                    return  # the user was quicker: their request does the warming
                # A throwaway request. The provider then holds the instructions and tools ready, which the first
                # request of a session otherwise waits a second or two for. It joins neither history nor chain.
                request: Any = {**self._request, "input": _WARM_INPUT, "tool_choice": "none"}
                await connection.send(request)
                await _receive_reply(connection, [], lambda text: None, lambda call: None)
            logger.info("model warmed", extra={"total_ms": round((time.monotonic() - started) * 1000)})
        except Exception as error:  # noqa: BLE001 - the first request connects again and reports what is wrong
            self._disconnect()
            logger.warning("could not warm the model up", extra={"error_type": type(error).__name__})

    def _disconnect(self) -> None:
        # Closing ends a reply still being written. It waits for the server, so it must not hold up the next request.
        self._previous = None
        if self._connection is not None:
            task = asyncio.create_task(self._connection.close())
            self._closing.add(task)
            task.add_done_callback(self._closed)
            self._connection = None

    def _closed(self, task: asyncio.Task[None]) -> None:
        self._closing.discard(task)
        if not task.cancelled() and task.exception() is not None:
            logger.debug("model connection did not close cleanly")

    def _remember(self, output: list[dict[str, Any]]) -> None:
        summary = max((i for i, item in enumerate(output) if item["type"] == "compaction"), default=None)
        if summary is None:
            self.items.extend(output)
        else:
            logger.info("conversation compacted")
            self.items = output[summary:]  # it stands in for everything before it

    async def think(self, on_text: OnText, on_call: OnCall) -> None:
        output: list[dict[str, Any]] = []
        for wait_s in (*_RETRY_AFTER_S, None):
            try:
                await self._stream(output, on_text, on_call)
                return
            except (ModelError, ConnectionClosed, OSError) as error:
                if wait_s is None or _through_last_call(output) or not _worth_retrying(error):
                    raise
                code = error.code if isinstance(error, ModelError) else None
                logger.warning("model request interrupted, retrying", extra={"error_type": type(error).__name__, "code": code})
                await asyncio.sleep(wait_s)
                output.clear()

    async def _stream(self, output: list[dict[str, Any]], on_text: OnText, on_call: OnCall) -> None:
        first_call_ms: list[int] = []

        def timed(call: Call) -> None:
            first_call_ms.append(round((time.monotonic() - started) * 1000))
            on_call(call)

        try:
            async with self._replying:
                started = time.monotonic()  # a warm-up still in flight is not part of this reply's time
                connection = await self._connect()
                request: Any = self._next_request()
                await connection.send(request)
                if not transcript.disabled:
                    transcript.info("request", extra={"input": _readable(request["input"]), "shot": _save_shot(request["input"])})
                response = await _receive_reply(connection, output, on_text, timed)
        except BaseException:
            self._disconnect()
            self._remember(_through_last_call(output))
            raise
        if not transcript.disabled:
            transcript.info("reply", extra={"output": _readable(output)})
        self._remember(output)
        self._previous = response.id
        self._sent = len(self.items)
        usage = response.usage
        logger.info("model reply", extra={
            "first_call_ms": first_call_ms[0] if first_call_ms else None,
            "total_ms": round((time.monotonic() - started) * 1000),
            "sent_items": len(request["input"]),
            "input_tokens": usage.input_tokens if usage else None,
            "cached_tokens": usage.input_tokens_details.cached_tokens if usage else None,
            "service_tier": response.service_tier,
        })

    async def close(self) -> None:
        self._disconnect()
        if self._closing:
            await asyncio.wait(self._closing, timeout=_CLOSE_S)
        await self.client.close()


def retry_delay(error: errors.APIError) -> float | None:
    """Seconds to wait before retrying a per-minute quota error, or None if waiting will not help."""
    if error.code != 429:
        return None
    body = error.details.get("error", {}) if isinstance(error.details, dict) else {}
    delay = None
    for detail in body.get("details") or []:
        kind = detail.get("@type", "")
        if kind.endswith("google.rpc.QuotaFailure"):
            if any("PerDay" in v.get("quotaId", "") for v in detail.get("violations") or []):
                return None
        elif kind.endswith("google.rpc.RetryInfo"):
            try:
                delay = float(str(detail.get("retryDelay", "")).removesuffix("s"))
            except ValueError:
                pass
    if delay is None or delay > _RATE_LIMIT_MAX_WAIT_S:
        return None
    return delay + 1.0  # the server rounds the delay down


class GeminiBrain:
    def __init__(self, client: genai.Client, model: str, instructions: str, declarations: list[dict]) -> None:
        self.client = client.aio
        self.model = model
        self.config = types.GenerateContentConfig(
            system_instruction=instructions,
            tools=[types.Tool(function_declarations=[types.FunctionDeclaration.model_validate(d) for d in declarations])],
            automatic_function_calling=types.AutomaticFunctionCallingConfig(disable=True),
            thinking_config=(
                types.ThinkingConfig(thinking_level=types.ThinkingLevel.LOW)
                if model.removeprefix("models/") == DEFAULT_STANDARD_MODEL else None
            ),
        )
        self.history: list[types.Content] = []

    async def warm(self) -> None:
        pass  # plain HTTP requests: nothing to open ahead of time

    def hear(self, heard: list[Heard], notes: list[str], jpeg: bytes | None) -> None:
        parts = [types.Part(text=n) for n in notes]
        for h in heard:
            if h.text:
                parts.append(types.Part(text=h.text))
            elif h.audio:
                parts.append(types.Part.from_bytes(data=h.audio, mime_type="audio/wav"))
        if not parts:
            return
        if len(self.history) > _TRIM_AT:
            self.history = self.history[len(self.history) // 2 :]
            while self.history and not _is_user_message(self.history[0]):
                self.history.pop(0)
        if jpeg is not None:
            parts.append(types.Part.from_bytes(data=jpeg, mime_type="image/jpeg"))
        self.history.append(types.Content(role="user", parts=parts))

    def results(self, outcomes: list[Outcome]) -> None:
        self.history.append(types.Content(role="user", parts=[
            types.Part(function_response=types.FunctionResponse(
                id=o.call.id or None, name=o.call.name, response=o.result,
                parts=[types.FunctionResponsePart(
                    inline_data=types.FunctionResponseBlob(data=o.jpeg, mime_type="image/jpeg"),
                )] if o.jpeg is not None else None,
            ))
            for o in outcomes
        ]))

    def _prune(self) -> None:
        kept = 0
        for content in reversed(self.history):
            if content.role != "user":
                continue
            for i, part in enumerate(content.parts or []):
                response = part.function_response
                if response is not None and response.parts:
                    kept += 1
                    if kept > KEEP_SCREENSHOTS:
                        response.parts = None
                        response.response = {**(response.response or {}), "screenshot": _OLD_SCREENSHOT}
                elif part.inline_data is not None and (part.inline_data.mime_type or "").startswith("image/"):
                    kept += 1
                    if kept > KEEP_SCREENSHOTS and content.parts is not None:
                        content.parts[i] = types.Part(text=_OLD_SCREENSHOT)

    async def think(self, on_text: OnText, on_call: OnCall) -> None:
        self._prune()
        for attempt in range(_RATE_LIMIT_RETRIES + 1):
            handed_over = len(self.history)
            try:
                await self._stream(on_text, on_call)
                return
            except errors.APIError as error:
                delay = retry_delay(error) if len(self.history) == handed_over else None
                if delay is None or attempt == _RATE_LIMIT_RETRIES:
                    raise
                logger.warning("model rate limited", extra={"model": self.model, "retry_in_s": round(delay)})
                overlay.text(
                    _native,
                    f"Gemini rate limit reached. Continuing in {round(delay)} s.",
                    round(delay * 1000),
                    kind="notice",
                )
                await asyncio.sleep(delay)

    async def _stream(self, on_text: OnText, on_call: OnCall) -> None:
        parts: list[types.Part] = []
        finish_reason = None
        started = time.monotonic()
        try:
            finish_reason = await self._receive(parts, on_text, on_call)
        finally:
            if finish_reason != types.FinishReason.STOP:
                last_call = max((i for i, part in enumerate(parts) if part.function_call), default=-1)
                parts = parts[: last_call + 1]
            if parts:
                # Keeps the function calls with their thought signatures.
                self.history.append(types.Content(role="model", parts=parts))
        if finish_reason != types.FinishReason.STOP:
            logger.warning("model response incomplete", extra={"finish_reason": finish_reason})
        logger.info("model reply", extra={"total_ms": round((time.monotonic() - started) * 1000)})

    async def _receive(self, parts: list[types.Part], on_text: OnText, on_call: OnCall) -> types.FinishReason | None:
        """Read one reply into parts, handing over its text and calls as they arrive. Returns why it ended."""
        caption = ""
        finish_reason = None
        stream = await self.client.models.generate_content_stream(model=self.model, config=self.config, contents=self.history)
        try:
            async for chunk in stream:
                if not chunk.candidates:
                    continue
                finish_reason = chunk.candidates[0].finish_reason or finish_reason
                for part in _parts(chunk.candidates[0]):
                    parts.append(part)
                    if part.function_call:
                        call = part.function_call
                        on_call(Call(call.id or "", call.name or "", dict(call.args or {})))
                    elif part.text and not part.thought:
                        caption += part.text
                        on_text(caption)
        finally:
            await stream.aclose()
        return finish_reason

    async def close(self) -> None:
        try:
            await self.client.aio.aclose()
        finally:
            self.client.close()


def _parts(candidate: types.Candidate) -> list[types.Part]:
    return (candidate.content.parts or []) if candidate.content else []


def _is_user_message(content: types.Content) -> bool:
    return content.role == "user" and not any(p.function_response for p in content.parts or [])


def make_brain(settings: Settings, instructions: str, declarations: list[dict]) -> Brain:
    if settings.provider == "openai":
        return OpenAIBrain(AsyncOpenAI(api_key=settings.api_key), settings.model, instructions, declarations, settings.reasoning, fast=settings.fast)
    return GeminiBrain(genai.Client(api_key=settings.api_key), settings.model, instructions, declarations)
