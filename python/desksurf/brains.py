"""Model adapters for the standard backend: one request per step, history kept on our side.

Each adapter keeps the provider's own history items, so reasoning state (OpenAI encrypted reasoning, Gemini thought
signatures) goes back to the model untouched. Only the newest screenshots stay in that history; older ones are
replaced with a short note so a long task does not resend every frame it has seen.
"""

import asyncio
import base64
import json
import logging
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any, Protocol

from google import genai
from google.genai import errors, types
from openai import AsyncOpenAI

from desksurf import _native
from desksurf.settings import DEFAULT_STANDARD_MODEL, Settings

logger = logging.getLogger(__name__)

KEEP_SCREENSHOTS = 3
_OLD_SCREENSHOT = "[older screenshot removed]"
_TRIM_AT = 120  # history items; trimmed back to about half at the next user message
_RATE_LIMIT_RETRIES = 3
_RATE_LIMIT_MAX_WAIT_S = 65.0  # per-minute quotas reset within a minute; longer waits mean a daily quota

OnText = Callable[[str], None]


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
class Reply:
    text: str
    calls: list[Call]


@dataclass(frozen=True)
class Outcome:
    call: Call
    result: dict[str, Any]
    jpeg: bytes | None = None


class Brain(Protocol):
    def hear(self, heard: list[Heard], notes: list[str], jpeg: bytes | None) -> None: ...

    def results(self, outcomes: list[Outcome]) -> None: ...

    async def think(self, on_text: OnText) -> Reply:
        """One model request. History gains the reply only if this returns; a cancelled request leaves no trace."""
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


class OpenAIBrain:
    def __init__(self, client: AsyncOpenAI, model: str, instructions: str, declarations: list[dict], reasoning: str) -> None:
        self.client = client
        self.model = model
        self.instructions = instructions
        self.tools = [openai_tool(d) for d in declarations]
        self.reasoning = reasoning
        self.items: list[dict[str, Any]] = []

    def hear(self, heard: list[Heard], notes: list[str], jpeg: bytes | None) -> None:
        text = "\n".join([*notes, *(h.text for h in heard if h.text)])
        if not text:
            return
        if len(self.items) > _TRIM_AT:
            self.items = self.items[len(self.items) // 2 :]
            while self.items and self.items[0].get("role") != "user":  # never start mid tool call
                self.items.pop(0)
        content: list[dict[str, Any]] = [{"type": "input_text", "text": text}]
        if jpeg is not None:
            content.append({"type": "input_image", "image_url": _data_url(jpeg), "detail": "high"})
        self.items.append({"role": "user", "content": content})

    def results(self, outcomes: list[Outcome]) -> None:
        for outcome in outcomes:
            output: list[dict[str, Any]] = [{"type": "input_text", "text": json.dumps(outcome.result, default=str)}]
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

    async def think(self, on_text: OnText) -> Reply:
        self._prune()
        caption = ""
        async with self.client.responses.stream(
            model=self.model,
            instructions=self.instructions,
            input=self.items,  # type: ignore[arg-type]
            tools=self.tools,  # type: ignore[arg-type]
            parallel_tool_calls=True,
            reasoning={"effort": self.reasoning},  # type: ignore[typeddict-item]
            store=False,
            include=["reasoning.encrypted_content"],
        ) as stream:
            async for event in stream:
                if event.type == "response.output_text.delta":
                    caption += event.delta
                    on_text(caption)
            response = await stream.get_final_response()
        if response.status != "completed":
            logger.warning("model response incomplete", extra={"status": response.status, "details": response.incomplete_details})
            return Reply("", [])
        self.items.extend(item.model_dump(exclude_none=True) for item in response.output)
        calls = [
            Call(item.call_id, item.name, json.loads(item.arguments or "{}"))
            for item in response.output if item.type == "function_call"
        ]
        return Reply(response.output_text or "", calls)

    async def close(self) -> None:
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

    async def think(self, on_text: OnText) -> Reply:
        self._prune()
        for attempt in range(_RATE_LIMIT_RETRIES + 1):
            try:
                content = await self._request(on_text)
                break
            except errors.APIError as error:
                delay = retry_delay(error)
                if delay is None or attempt == _RATE_LIMIT_RETRIES:
                    raise
                logger.warning("model rate limited", extra={"model": self.model, "retry_in_s": round(delay)})
                _native.overlay_text(
                    f"Gemini rate limit reached. Continuing in {round(delay)} s.",
                    round(delay * 1000),
                    kind="notice",
                )
                await asyncio.sleep(delay)
        else:
            raise AssertionError("unreachable")
        if not content.parts:
            return Reply("", [])
        self.history.append(content)  # keeps the function calls with their thought signatures
        calls = [
            Call(p.function_call.id or "", p.function_call.name or "", dict(p.function_call.args or {}))
            for p in content.parts if p.function_call
        ]
        text = "".join(p.text or "" for p in content.parts if p.text and not p.thought)
        return Reply(text, calls)

    async def _request(self, on_text: OnText) -> types.Content:
        parts: list[types.Part] = []
        caption = ""
        finish_reason = None
        stream = await self.client.models.generate_content_stream(model=self.model, config=self.config, contents=self.history)
        try:
            async for chunk in stream:
                if not chunk.candidates:
                    continue
                candidate = chunk.candidates[0]
                if candidate.finish_reason:
                    finish_reason = candidate.finish_reason
                for part in (candidate.content.parts or []) if candidate.content else []:
                    parts.append(part)
                    if part.text and not part.thought:
                        caption += part.text
                        on_text(caption)
        finally:
            await stream.aclose()
        if finish_reason != types.FinishReason.STOP:
            logger.warning("model response incomplete", extra={"finish_reason": finish_reason})
            return types.Content(role="model", parts=[])
        return types.Content(role="model", parts=parts)

    async def close(self) -> None:
        try:
            await self.client.aio.aclose()
        finally:
            self.client.close()


def _is_user_message(content: types.Content) -> bool:
    return content.role == "user" and not any(p.function_response for p in content.parts or [])


def make_brain(settings: Settings, instructions: str, declarations: list[dict]) -> Brain:
    if settings.provider == "openai":
        return OpenAIBrain(AsyncOpenAI(api_key=settings.api_key), settings.model, instructions, declarations, settings.reasoning)
    return GeminiBrain(genai.Client(api_key=settings.api_key), settings.model, instructions, declarations)
