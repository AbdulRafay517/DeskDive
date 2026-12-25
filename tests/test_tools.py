import asyncio
from types import ModuleType, SimpleNamespace
from typing import cast

from desksurf import _native
from desksurf.browser import Browser, to_declarations
from desksurf.coords import FrameLike
from desksurf.tools import (
    TOOL_DECLARATIONS,
    ToolContext,
    dispatch,
    optional_declarations,
)
from fakes import fake_frame
from google.genai import types
from mcp.types import Tool

FRAME = fake_frame(screen=(2560, 1440))


class Blocked(RuntimeError):
    pass


def make_ctx(frame: object = FRAME, **overrides: object) -> tuple[ToolContext, list[tuple]]:
    calls: list[tuple] = []

    def rec(name: str):
        return lambda *a, **kw: calls.append((name, *a, kw) if kw else (name, *a))

    names = ("click", "scroll", "press_keys", "paste_text", "overlay_text", "overlay_mark", "overlay_clear")
    fields = {n: rec(n) for n in names}
    fields["await_decision"] = lambda ms: True
    fields["handles_tool"] = _native.handles_tool
    fields["run_tool"] = lambda name, args, seen: calls.append(("run_tool", name, args, seen)) or {"ok": True}
    fields.update(overrides)
    native = SimpleNamespace(Blocked=Blocked, **fields)
    return ToolContext(cast(ModuleType, native), cast(FrameLike | None, frame), []), calls


def test_rust_runs_a_tool_on_the_frame_the_model_saw() -> None:
    ctx, calls = make_ctx()
    assert asyncio.run(dispatch("click", {"x": 500, "y": 500}, ctx)) == {"ok": True}
    assert calls == [("run_tool", "click", {"x": 500, "y": 500}, FRAME)]


def test_confirmation_denied() -> None:
    ctx, calls = make_ctx(await_decision=lambda ms: False)
    assert asyncio.run(dispatch("request_confirmation", {"action": "send"}, ctx)) == {"approved": False}
    assert calls == [
        ("overlay_text", "Allow: send?  Enter = yes, Esc = no", 15000, {"kind": "confirm"}),
        ("overlay_clear",),
    ]


def test_show_text_dynamic_position_and_color() -> None:
    ctx, calls = make_ctx()
    assert asyncio.run(
        dispatch("show_text", {"text": "Click here", "seconds": 3, "x": 500, "y": 250, "color": "red"}, ctx)
    ) == {"ok": True}
    assert calls == [
        ("overlay_mark", "text", [(1280, 360)], 3000, {"color": "red", "label": "Click here", "anchor": None}),
    ]

    ctx2, calls2 = make_ctx()
    assert asyncio.run(dispatch("show_text", {"text": "Top notice", "position": "top-right"}, ctx2)) == {"ok": True}
    assert calls2 == [
        ("overlay_mark", "text", [], 4000, {"color": None, "label": "Top notice", "anchor": "top-right"}),
    ]


def test_annotate_maps_every_point_to_screen() -> None:
    ctx, calls = make_ctx()
    args: dict[str, object] = {"shape": "Steps", "x": 0, "y": 0, "x2": 500, "y2": 500, "points": [1000, 1000, 7], "label": "do these"}
    assert asyncio.run(dispatch("annotate", args, ctx)) == {"ok": True}
    assert calls == [
        ("overlay_mark", "steps", [(0, 0), (1280, 720), (2559, 1439)], 8000, {"color": None, "label": "do these"}),
    ]


def test_annotate_rejects_unknown_shape() -> None:
    ctx, calls = make_ctx()
    r = asyncio.run(dispatch("annotate", {"shape": "star", "x": 1, "y": 1}, ctx))
    assert r["error"] == "unknown_shape" and calls == []


def test_actions_wipe_marks_but_drawing_and_looking_do_not() -> None:
    ctx, calls = make_ctx(overlay_clear_marks=lambda: calls.append(("clear_marks",)))
    asyncio.run(dispatch("annotate", {"shape": "circle", "x": 500, "y": 500}, ctx))
    asyncio.run(dispatch("look", {}, ctx))
    assert ("clear_marks",) not in calls
    asyncio.run(dispatch("click", {"x": 500, "y": 500}, ctx))
    assert calls[-2:] == [("clear_marks",), ("run_tool", "click", {"x": 500, "y": 500}, FRAME)]


def test_declarations_match_dispatch() -> None:
    ctx, _ = make_ctx(frame=None)
    for decl in TOOL_DECLARATIONS:
        assert asyncio.run(dispatch(decl["name"], {}, ctx)) != {"error": "unknown_tool"}


class FakeBrowser:
    def __init__(self) -> None:
        self.names = {"read_page"}
        self.calls: list[tuple[str, dict[str, object]]] = []

    async def call(self, name: str, args: dict[str, object]) -> dict[str, object]:
        self.calls.append((name, args))
        return {"ok": True, "result": "1 link \"Sent\""}


def test_browser_tool_routed_to_bridge() -> None:
    ctx, _ = make_ctx()
    fake = FakeBrowser()
    ctx.browser = cast(Browser, fake)
    assert asyncio.run(dispatch("read_page", {}, ctx)) == {"ok": True, "result": "1 link \"Sent\""}
    assert fake.calls == [("read_page", {})]


def test_browser_tool_unknown_without_bridge() -> None:
    ctx, _ = make_ctx()
    assert asyncio.run(dispatch("read_page", {}, ctx)) == {"error": "unknown_tool"}


def test_mcp_schema_becomes_declaration() -> None:
    schema = {"$schema": "http://json-schema.org/draft-07/schema#", "type": "object", "properties": {"ref": {"type": "number"}}}
    tool = Tool(name="click_element", description="Click", input_schema=schema)
    [decl] = to_declarations([tool])
    types.FunctionDeclaration.model_validate(decl)
    assert "$schema" not in decl["parameters_json_schema"]


def test_optional_tools_follow_what_is_available() -> None:
    ctx, _ = make_ctx()
    assert [d["name"] for d in optional_declarations(ctx)] == ["run_powershell"]
    ctx.raycast_hotkey = "win+alt+space"
    ctx.powershell = False
    names = [d["name"] for d in optional_declarations(ctx)]
    assert names == ["raycast"]
    for d in optional_declarations(ctx):
        types.FunctionDeclaration.model_validate(d)


def test_update_frame_bumps_revision_only_when_geometry_changes() -> None:
    ctx, _ = make_ctx(frame=None)
    seen: list[tuple[bool, int]] = []
    for geometry in (1, 1, 2):
        seen.append((ctx.update_frame(fake_frame(geometry=geometry)), ctx.geometry_revision))
    assert seen == [(False, 0), (False, 0), (True, 1)]
