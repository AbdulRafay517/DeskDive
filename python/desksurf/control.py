"""Ownership of one desktop session at a time."""

import asyncio
import logging
import threading
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING

from desksurf import _native, overlay, shell

if TYPE_CHECKING:
    from desksurf.settings import Settings

logger = logging.getLogger(__name__)


@dataclass(frozen=True)
class Status:
    generation: int = 0
    mode: str = "user"
    phase: str = "stopped"
    activity: str | None = None
    error: str | None = None
    detail: str | None = None


def overlay_status_name(status: Status) -> str | None:
    """Map authoritative controller status to the native session indicator."""
    if status.phase == "error":
        return "error"
    if status.phase == "stopping":
        return "handoff"
    if status.mode != "agent" or status.phase == "stopped":
        return None
    if status.phase == "starting":
        return "starting"
    return status.activity


def _sync_overlay(status: Status) -> None:
    if overlay.host_overlay_enabled():
        return
    update = getattr(_native, "overlay_status", None)
    if callable(update):
        update(overlay_status_name(status), status.detail)


class SessionControl:
    def __init__(self, notify: Callable[[str], None]) -> None:
        self._revoked = threading.Event()
        self._admission = threading.Lock()
        self._threads: set[asyncio.Future] = set()
        self._notify = notify
        self._activity = "starting"
        self._operations: dict[object, tuple[str, str | None]] = {}
        self.detail: str | None = None
        self._external_calls = 0

    @property
    def allowed(self) -> bool:
        return not self._revoked.is_set()

    def check(self) -> None:
        if not self.allowed:
            raise _native.Blocked("user_control")

    @contextmanager
    def admit(self) -> Iterator[None]:
        # Serialize synchronous dispatch boundaries. Revocation prevents further
        # admissions and kills the shell to unblock any admitted pipe write.
        # The executor drain waits for admitted calls without blocking the UI.
        with self._admission:
            self.check()
            yield

    def revoke(self) -> None:
        if not self.allowed:
            return
        self._revoked.set()
        _native.set_agent_control(False)
        shell.stop_current()
        if self._external_calls:
            logger.info("takeover stopped local dispatch with external work still in flight")

    def report(self, activity: str) -> None:
        self._activity = activity
        self._emit()

    def _emit(self) -> None:
        if self.allowed:
            # Confirmation wins, then the newest active tool. Calls can finish out of order.
            active = list(self._operations.values())
            visible, self.detail = next(
                (item for item in reversed(active) if item[0] == "confirmation"),
                active[-1] if active else (self._activity, None),
            )
            self._notify(visible)

    @contextmanager
    def operation(self, activity: str, *, detail: str | None = None, external: bool = False) -> Iterator[None]:
        token = object()
        self._operations[token] = (activity, detail)
        self._external_calls += external
        try:
            self._emit()
            yield
        finally:
            del self._operations[token]
            self._external_calls -= external
            self._emit()

    async def to_thread(self, fn, /, *args, **kwargs):
        self.check()

        def admitted():
            self.check()
            return fn(*args, **kwargs)

        future = asyncio.get_running_loop().run_in_executor(None, admitted)
        self._threads.add(future)

        def finished(result: asyncio.Future) -> None:
            self._threads.discard(result)
            if not result.cancelled():
                result.exception()  # a cancelled awaiter no longer consumes exceptions

        future.add_done_callback(finished)
        return await asyncio.shield(future)

    async def drain(self) -> None:
        if self._threads:
            await asyncio.gather(*self._threads, return_exceptions=True)


class Controller:
    def __init__(self, on_status: Callable[[Status], None]) -> None:
        _native.set_agent_control(False)
        self._on_status = on_status
        self._status = Status()
        self._session: asyncio.Task | None = None
        self._control: SessionControl | None = None
        self._closed = False
        _sync_overlay(self._status)

    @property
    def status(self) -> Status:
        return self._status

    def _publish(self, status: Status) -> None:
        if status.generation < self._status.generation:
            return
        if status != self._status:
            _sync_overlay(status)
            self._status = status
            self._on_status(status)

    async def enable(self, settings: "Settings") -> Status:
        if self._closed or self._session is not None:
            return self.status
        generation = self.status.generation + 1

        def notify(activity: str) -> None:
            status = self.status
            if status.generation == generation and status.mode == "agent":
                phase = "starting" if activity == "starting" else "active"
                self._publish(replace(status, activity=activity, phase=phase, detail=control.detail))

        control = SessionControl(notify)
        _native.set_agent_control(True)
        self._control = control
        self._session = asyncio.create_task(self._run(settings, control))
        self._session.add_done_callback(self._finished)
        self._publish(Status(generation, "agent", "starting", "starting"))
        return self.status

    async def _run(self, settings: "Settings", control: SessionControl) -> None:
        from desksurf.session import run

        try:
            await run(settings, control=control)
        except SystemExit:
            # The CLI uses this for retry exhaustion. Keep the tray worker alive.
            raise RuntimeError("desktop session exited") from None

    def _finished(self, task: asyncio.Task) -> None:
        if task is not self._session:
            return
        assert self._control is not None
        self._control.revoke()
        self._session = None
        self._control = None
        failure = None if task.cancelled() else task.exception()
        if failure is not None:
            logger.error("desktop session failed", extra={"error_type": type(failure).__name__})
        generation = self.status.generation
        if failure is None:
            self._publish(Status(generation))
        else:
            self._publish(Status(generation, "user", "error", "error", "Agent session ended. Check Settings and try again."))

    async def disable(self) -> Status:
        if self._session is not None and self.status.mode == "agent":
            assert self._control is not None
            self._control.revoke()
            self._session.cancel()
            self._publish(Status(self.status.generation, "user", "stopping", "handoff"))
        return self.status

    async def shutdown(self) -> Status:
        self._closed = True
        await self.disable()
        if self._session is not None:
            await asyncio.gather(self._session, return_exceptions=True)
        return self.status
