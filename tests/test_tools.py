import asyncio
from types import ModuleType, SimpleNamespace
from typing import cast

from deskdive.apps import StartApp
from deskdive.coords import FrameLike
from deskdive.tools import TOOL_DECLARATIONS, ToolContext, dispatch

APPS = [StartApp("Visual Studio Code", "vsc"), StartApp("Code Writer", "cw"), StartApp("Notepad", "np")]
FRAME = SimpleNamespace(width=1280, height=720, screen_left=0, screen_top=0, screen_width=2560, screen_height=1440)


class Blocked(RuntimeError):
    pass


def make_ctx(frame: object = FRAME, **overrides: object) -> tuple[ToolContext, list[tuple]]:
    calls: list[tuple] = []

    def rec(name: str):
        return lambda *a: calls.append((name, *a))

    names = ("click", "scroll", "press_keys", "paste_text", "overlay_text", "overlay_circle", "overlay_clear")
    fields = {n: rec(n) for n in names}
    fields["await_decision"] = lambda ms: True
    fields["find_elements"] = lambda name, limit=10: [("Send", "Button", 1280, 720)]
    fields.update(overrides)
    native = SimpleNamespace(Blocked=Blocked, **fields)
    return ToolContext(cast(ModuleType, native), cast(FrameLike | None, frame), APPS), calls


def test_click_converts_to_screen() -> None:
    ctx, calls = make_ctx()
    assert asyncio.run(dispatch("click", {"x": 640, "y": 400}, ctx)) == {"ok": True}
    assert calls == [("click", 1280, 800, "left", False)]


def test_blocked_reported_not_raised() -> None:
    def boom(*_: object) -> None:
        raise Blocked("user_active")

    ctx, _ = make_ctx(click=boom)
    assert asyncio.run(dispatch("click", {"x": 1, "y": 1}, ctx)) == {"error": "blocked", "reason": "user_active"}


def test_click_without_frame() -> None:
    ctx, _ = make_ctx(frame=None)
    assert asyncio.run(dispatch("click", {"x": 1, "y": 1}, ctx)) == {"error": "no_frame"}


def test_ambiguous_app() -> None:
    ctx, _ = make_ctx()
    r = asyncio.run(dispatch("launch_app", {"name": "code"}, ctx))
    candidates = r["candidates"]
    assert r["error"] == "ambiguous" and isinstance(candidates, list) and len(candidates) == 2


def test_confirmation_denied() -> None:
    ctx, calls = make_ctx(await_decision=lambda ms: False)
    assert asyncio.run(dispatch("request_confirmation", {"action": "send"}, ctx)) == {"approved": False}
    assert calls == [("overlay_text", "Allow: send?  Enter = yes, Esc = no", 15000), ("overlay_clear",)]


def test_find_element_maps_to_frame() -> None:
    ctx, _ = make_ctx()
    r = asyncio.run(dispatch("find_element", {"name": "Send"}, ctx))
    assert r["elements"] == [{"name": "Send", "role": "Button", "x": 640, "y": 360}]


def test_find_element_drops_offscreen() -> None:
    ctx, _ = make_ctx(find_elements=lambda name, limit=10: [("Send", "Button", -5, 10), ("Send", "Button", 2560, 10)])
    assert asyncio.run(dispatch("find_element", {"name": "Send"}, ctx)) == {"ok": True, "elements": []}


def test_find_element_without_frame() -> None:
    ctx, _ = make_ctx(frame=None)
    assert asyncio.run(dispatch("find_element", {"name": "Send"}, ctx)) == {"error": "no_frame"}


def test_empty_app_name_not_found() -> None:
    ctx, _ = make_ctx()
    assert asyncio.run(dispatch("launch_app", {"name": "  "}, ctx)) == {"error": "not_found"}


def test_unexpected_error_is_contained() -> None:
    ctx, _ = make_ctx()
    assert asyncio.run(dispatch("click", {"y": 1}, ctx))["error"] == "failed"


def test_declarations_match_dispatch() -> None:
    ctx, _ = make_ctx(frame=None)
    ctx.apps = []
    for decl in TOOL_DECLARATIONS:
        assert asyncio.run(dispatch(decl["name"], {}, ctx)) != {"error": "unknown_tool"}
