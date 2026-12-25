import asyncio
from types import ModuleType, SimpleNamespace
from typing import cast

from desksurf import _native
from desksurf.browser import Browser, to_declarations
from desksurf.tools import (
    _BACKGROUND,
    _DRAWS,
    _OBSERVES,
    POWERSHELL_DECLARATION,
    RAYCAST_DECLARATION,
    TOOL_DECLARATIONS,
    FrameLike,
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


DECLARED = {d["name"] for d in [*TOOL_DECLARATIONS, POWERSHELL_DECLARATION, RAYCAST_DECLARATION]}


def test_every_declared_tool_is_executable() -> None:
    assert {name for name in DECLARED if not _native.handles_tool(name)} == set()


def test_registry_sets_name_only_declared_tools() -> None:
    assert DECLARED >= _OBSERVES | _DRAWS | _BACKGROUND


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
