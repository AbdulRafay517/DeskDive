"""Private stdio control channel for the Windows tray host."""

import asyncio
import io
import json
import logging
import os
import queue
import sys
import threading
from concurrent.futures import CancelledError
from dataclasses import asdict
from typing import BinaryIO

from desksurf import overlay
from desksurf.control import Controller, Status
from desksurf.settings import Settings, SettingsError

_VERSION = 1
_MAX_FRAME = 65536
_SETTINGS = frozenset({
    "GEMINI_API_KEY",
    "OPENAI_API_KEY",
    "DESKSURF_MODEL",
    "DESKSURF_BACKEND",
    "DESKSURF_BROWSER_MCP_URL",
    "DESKSURF_RAYCAST_HOTKEY",
    "DESKSURF_START_HOTKEY",
    "DESKSURF_TRANSCRIBE_MODEL",
    "DESKSURF_REASONING",
    "DESKSURF_SPEED",
})
logger = logging.getLogger(__name__)


class ProtocolError(ValueError):
    """The host sent an invalid frame or the channel cannot carry more frames."""


def _object(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise ProtocolError("duplicate field")
        result[key] = value
    return result


def _read_request(pipe: BinaryIO) -> dict | None:
    frame = pipe.readline(_MAX_FRAME + 1)
    if not frame:
        return None
    if len(frame) > _MAX_FRAME or not frame.endswith(b"\n"):
        raise ProtocolError("invalid frame")
    try:
        request = json.loads(frame.decode("utf-8"), object_pairs_hook=_object)
    except (UnicodeError, ValueError, RecursionError):
        raise ProtocolError("invalid JSON") from None
    if not isinstance(request, dict):
        raise ProtocolError("invalid request")
    version, identifier = request.get("version"), request.get("id")
    if type(version) is not int or version != _VERSION:
        raise ProtocolError("invalid protocol version")
    if type(identifier) is not int or not 0 < identifier <= 2147483647:
        raise ProtocolError("invalid request ID")
    command = request.get("command")
    fields = {"version", "id", "command"}
    if command == "set_mode":
        mode = request.get("mode")
        if mode not in ("user", "agent"):
            raise ProtocolError("invalid mode")
        fields.add("mode")
    elif command not in ("get_state", "validate_settings", "shutdown"):
        raise ProtocolError("invalid command")
    if command == "validate_settings" or (command == "set_mode" and request["mode"] == "agent"):
        fields.add("settings")
    if request.keys() - fields:
        raise ProtocolError("unexpected field")
    if "settings" in request:
        settings = request["settings"]
        if not isinstance(settings, dict) or settings.keys() - _SETTINGS:
            raise ProtocolError("invalid settings")
        if any(value is not None and not isinstance(value, str) for value in settings.values()):
            raise ProtocolError("invalid setting value")
    return request


class _Output:
    def __init__(self, pipe: BinaryIO) -> None:
        self._pipe = pipe
        self._loop = asyncio.get_running_loop()
        self._frames: queue.Queue[bytes | None] = queue.Queue(maxsize=256)
        self.failed = asyncio.Event()
        self._closed = asyncio.Event()
        threading.Thread(target=self._write, daemon=True, name="desktop-replies").start()

    def emit(self, kind: str, status: Status, **fields: object) -> None:
        frame = json.dumps(
            {"version": _VERSION, "type": kind, "state": asdict(status), **fields},
            separators=(",", ":"),
        ).encode("utf-8") + b"\n"
        try:
            self._frames.put_nowait(frame)
        except queue.Full:
            self.failed.set()

    def emit_overlay(self, payload: dict[str, object]) -> None:
        frame = json.dumps(
            {"version": _VERSION, "type": "overlay", "overlay": payload},
            separators=(",", ":"),
        ).encode("utf-8") + b"\n"
        if len(frame) > _MAX_FRAME:
            logger.warning("dropped oversized overlay frame", extra={"bytes": len(frame)})
            return
        try:
            self._frames.put_nowait(frame)
        except queue.Full:
            self.failed.set()

    def _write(self) -> None:
        try:
            while (frame := self._frames.get()) is not None:
                remaining = memoryview(frame)
                while remaining:
                    written = self._pipe.write(remaining)
                    if not written:
                        raise OSError("incomplete reply")
                    remaining = remaining[written:]
                self._pipe.flush()
        except (OSError, ValueError):
            self._signal(self.failed)
        finally:
            self._signal(self._closed)

    def _signal(self, event: asyncio.Event) -> None:
        try:
            self._loop.call_soon_threadsafe(event.set)
        except RuntimeError:
            pass  # the worker already stopped

    async def finish(self) -> None:
        try:
            self._frames.put_nowait(None)
        except queue.Full:
            return
        try:
            await asyncio.wait_for(self._closed.wait(), timeout=1)
        except TimeoutError:
            pass


def _start_reader(pipe: BinaryIO, requests: asyncio.Queue) -> None:
    loop = asyncio.get_running_loop()

    def read() -> None:
        while True:
            try:
                request = _read_request(pipe)
            except (ProtocolError, OSError):
                request = ProtocolError("control channel read failed")
            enqueue = requests.put(request)
            try:
                pending = asyncio.run_coroutine_threadsafe(enqueue, loop)
            except RuntimeError:
                enqueue.close()
                return
            try:
                pending.result()
            except CancelledError:
                return
            if request is None or isinstance(request, ProtocolError):
                return

    threading.Thread(target=read, daemon=True, name="desktop-requests").start()


async def _handle(request: dict, controller: Controller) -> dict:
    command = request["command"]
    if command == "shutdown" or (command == "set_mode" and request["mode"] == "user"):
        await controller.disable()
    elif command in ("validate_settings", "set_mode"):
        try:
            settings = Settings.from_values(
                request.get("settings", {}), require_credentials=command == "set_mode",
            )
        except SettingsError as exc:
            return {"issue": {"field": exc.field, "message": str(exc)}}
        if command == "set_mode":
            await controller.enable(settings)
    return {}


async def serve(input_pipe: BinaryIO, output_pipe: BinaryIO) -> int:
    requests: asyncio.Queue = asyncio.Queue(maxsize=1)
    output = _Output(output_pipe)
    if overlay.host_overlay_enabled():
        overlay.set_sink(output.emit_overlay)
    controller = Controller(lambda status: output.emit("state", status))
    output.emit("hello", controller.status)
    _start_reader(input_pipe, requests)
    failed = asyncio.create_task(output.failed.wait())
    next_request = asyncio.create_task(requests.get())
    result = 0
    try:
        while True:
            await asyncio.wait((failed, next_request), return_when=asyncio.FIRST_COMPLETED)
            if failed.done():
                result = 1
                break
            request = next_request.result()
            if isinstance(request, ProtocolError):
                result = 1
                break
            if request is None:
                break
            fields = await _handle(request, controller)
            output.emit("reply", controller.status, id=request["id"], **fields)
            if request["command"] == "shutdown":
                break
            next_request = asyncio.create_task(requests.get())
    finally:
        failed.cancel()
        next_request.cancel()
        try:
            await controller.shutdown()
        finally:
            overlay.set_sink(None)
        await output.finish()
    if result:
        logger.warning("desktop control channel closed unexpectedly")
    return result


def main() -> int:
    # Keep the protocol handles private even if a dependency prints or launches a child.
    input_pipe = io.BufferedReader(io.FileIO(os.dup(sys.stdin.fileno()), "rb"))
    output_pipe = io.FileIO(os.dup(sys.stdout.fileno()), "wb")
    with open(os.devnull, "rb", buffering=0) as null:
        os.dup2(null.fileno(), sys.stdin.fileno(), inheritable=False)
    os.dup2(sys.stderr.fileno(), sys.stdout.fileno(), inheritable=False)
    sys.stdout = sys.stderr
    return asyncio.run(serve(input_pipe, output_pipe))
