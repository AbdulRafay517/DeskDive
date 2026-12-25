import asyncio
import itertools
from types import ModuleType, SimpleNamespace
from typing import cast

import pytest
from desksurf import tools as tools_mod
from desksurf.apps import StartApp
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

APPS = [StartApp("Visual Studio Code", "vsc"), StartApp("Code Writer", "cw"), StartApp("Notepad", "np")]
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
    fields["find_elements"] = lambda name, limit=10: [("Send", "Button", 1280, 720)]
    fields.update(overrides)
    native = SimpleNamespace(Blocked=Blocked, **fields)
    return ToolContext(cast(ModuleType, native), cast(FrameLike | None, frame), APPS), calls


def test_click_converts_to_screen() -> None:
    ctx, calls = make_ctx()
    assert asyncio.run(dispatch("click", {"x": 500, "y": 500}, ctx)) == {"ok": True}
    assert calls == [("click", 1280, 720, "left", False)]


def test_hover_moves_to_the_same_point_as_click_without_clicking() -> None:
    moves: list[tuple[int, int]] = []
    ctx, calls = make_ctx(hover=lambda x, y: moves.append((x, y)))
    assert asyncio.run(dispatch("hover", {"x": 500, "y": 500}, ctx)) == {"ok": True}
    assert moves == [(1280, 720)] and calls == []


def test_list_windows_result_shape_is_unchanged() -> None:
    ctx, _ = make_ctx(list_windows=lambda: [(7, "Notepad", "a.txt", False, True)])
    assert asyncio.run(dispatch("list_windows", {}, ctx)) == {
        "ok": True, "windows": [{"id": 7, "app": "Notepad", "title": "a.txt", "minimized": False, "in_front": True}],
    }


def test_two_windows_of_one_app_are_listed_and_the_minimized_one_can_be_focused() -> None:
    windows = [(11, "brave", "First", False, True), (22, "brave", "Second", True, False)]
    focused: list[int] = []
    ctx, _ = make_ctx(list_windows=lambda: windows, focus_window=lambda handle: focused.append(handle) or handle == 22)
    listed = asyncio.run(dispatch("list_windows", {}, ctx))["windows"]
    assert listed[1] == {"id": 22, "app": "brave", "title": "Second", "minimized": True, "in_front": False}
    assert asyncio.run(dispatch("focus_window", {"id": 22}, ctx)) == {"ok": True, "window_in_front": "Second"}
    assert asyncio.run(dispatch("focus_window", {"id": 11}, ctx))["error"] == "not_in_front"
    assert asyncio.run(dispatch("focus_window", {"id": 99}, ctx)) == {"error": "window_not_found"}
    assert focused == [22, 11]


def test_closing_a_window_names_that_window_and_says_when_it_stays_open() -> None:
    windows = [(11, "Code", "First", False, True), (22, "Code", "Second", True, False)]
    closed: list[int] = []
    ctx, _ = make_ctx(list_windows=lambda: windows, close_window=lambda handle: closed.append(handle) or handle == 22)
    assert asyncio.run(dispatch("close_window", {"id": 22}, ctx)) == {"ok": True, "closed": "Second"}
    assert asyncio.run(dispatch("close_window", {"id": 11}, ctx)) == {"ok": True, "still_open": "First"}
    assert asyncio.run(dispatch("close_window", {"id": 99}, ctx)) == {"error": "window_not_found"}
    assert closed == [22, 11]


def test_click_all_clicks_every_point_in_order(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(tools_mod, "_CLICK_GAP_S", 0)
    ctx, calls = make_ctx()
    result = asyncio.run(dispatch("click_all", {"points": [500, 500, 250, 0, 500, 500]}, ctx))
    assert result == {"ok": True, "clicked": 3}
    assert calls == [("click", 1280, 720), ("click", 640, 0), ("click", 1280, 720)]


def test_click_all_stops_as_soon_as_the_user_interrupts(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(tools_mod, "_CLICK_GAP_S", 0)
    clicks: list[tuple[int, int]] = []

    def click(x: int, y: int) -> None:
        clicks.append((x, y))
        ctx.superseded.set()

    ctx, _ = make_ctx(click=click)
    ctx.superseded.set()  # left over from an earlier interruption: must not stop this one
    result = asyncio.run(dispatch("click_all", {"points": [0, 0, 500, 500]}, ctx))
    assert result == {"error": "interrupted", "clicked": 1}
    assert len(clicks) == 1


@pytest.mark.parametrize("points", [[], [500], [1, 2, 3], "1,2"])
def test_click_all_rejects_points_that_are_not_pairs(points: object) -> None:
    ctx, calls = make_ctx()
    assert asyncio.run(dispatch("click_all", {"points": points}, ctx))["error"] == "points_not_in_pairs"
    assert calls == []


def test_click_named_uses_the_exact_accessibility_target() -> None:
    ctx, calls = make_ctx(
        find_elements=lambda name, limit: [
            ("Target settings", "Button", 150, 211),
            ("Target", "Text", 182, 253),
            ("Target", "Button", 173, 229),
        ]
    )
    result = asyncio.run(dispatch("click_named", {"name": "target", "role": "Button"}, ctx))
    assert result == {"ok": True, "clicked": "target"}
    assert calls == [("click", 173, 229, "left", False)]


@pytest.mark.parametrize(
    ("hits", "error"),
    [
        ([("Target settings", "Button", 100, 200), ("Target", "Button", -1, 200)], "element_not_found"),
        ([("Target", "Button", 100, 200), ("Target", "Button", 100, 250)], "element_ambiguous"),
    ],
)
def test_click_named_refuses_uncertain_targets(hits: list[tuple[str, str, int, int]], error: str) -> None:
    ctx, calls = make_ctx(find_elements=lambda name, limit: hits)
    assert asyncio.run(dispatch("click_named", {"name": "Target"}, ctx)) == {"error": error}
    assert calls == []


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
    assert calls[-2:] == [("clear_marks",), ("click", 1280, 720, "left", False)]


def test_find_element_maps_to_frame() -> None:
    ctx, _ = make_ctx()
    r = asyncio.run(dispatch("find_element", {"name": "Send"}, ctx))
    assert r["elements"] == [{"name": "Send", "role": "Button", "x": 500, "y": 500}]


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


def _screens(cells: int) -> tuple[FrameLike, FrameLike]:
    """A frame, and a later one that differs from it by that many cells."""
    return fake_frame(seq=1), fake_frame(seq=2, cells=cells)


def test_wait_compares_frames_natively(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(tools_mod, "_WAIT_POLL_S", 0.05)
    before, after = _screens(7)
    ctx, _ = make_ctx(frame=before)

    async def scenario() -> dict:
        async def load() -> None:
            await asyncio.sleep(0.02)
            ctx.frame = after

        loader = asyncio.create_task(load())
        result = await dispatch("wait", {}, ctx)
        await loader
        return result

    assert asyncio.run(scenario()) == {"screen_changed": True}
    assert ctx.wait_baseline is None


def test_wait_times_out_on_a_screen_that_only_flickers(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(tools_mod, "_WAIT_MAX_S", 0.5)
    before, after = _screens(6)  # a spinner or a caret
    ctx, _ = make_ctx(frame=after)
    ctx.wait_baseline = before
    result = asyncio.run(tools_mod._wait({}, ctx))
    assert result["screen_changed"] is False and "wait again" in str(result["next"])


def test_wait_sees_change_that_happened_between_waits(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(tools_mod, "_WAIT_MAX_S", 0.1)
    before, after = _screens(40)
    ctx, _ = make_ctx(frame=before)
    assert asyncio.run(dispatch("wait", {}, ctx))["screen_changed"] is False
    ctx.frame = after
    assert asyncio.run(dispatch("wait", {}, ctx)) == {"screen_changed": True}


def test_wait_ends_when_a_newer_call_replaces_it() -> None:
    ctx, _ = make_ctx()

    async def scenario() -> dict:
        async def replace() -> None:
            await asyncio.sleep(0.3)
            ctx.superseded.set()

        replacer = asyncio.create_task(replace())
        result = await asyncio.wait_for(dispatch("wait", {}, ctx), 2)
        await replacer
        return result

    assert "interrupted" in asyncio.run(scenario())


def test_type_text_replace_is_one_native_call() -> None:
    ctx, calls = make_ctx()
    assert asyncio.run(dispatch("type_text", {"text": "Jat Abrar-ul-Haq", "replace": True}, ctx)) == {"ok": True}
    assert calls == [("paste_text", "Jat Abrar-ul-Haq", True)]


def test_type_text_inserts_by_default() -> None:
    ctx, calls = make_ctx()
    asyncio.run(dispatch("type_text", {"text": "hello"}, ctx))
    assert calls == [("paste_text", "hello", False)]


def _raycast_ctx() -> tuple[ToolContext, list[tuple], list[tuple]]:
    awaited: list[tuple] = []
    seqs = itertools.count(1)

    def await_screen(after_ms: float, baseline: FrameLike, still_ms: int, timeout_ms: int) -> tuple[FrameLike, bool]:
        awaited.append((after_ms, baseline.seq, still_ms, timeout_ms))
        return fake_frame(seq=next(seqs)), True

    ctx, calls = make_ctx(capture_frame=lambda: fake_frame(seq=next(seqs)), now_ms=lambda: 5.0, await_screen=await_screen)
    ctx.raycast_hotkey = "win+alt+space"
    return ctx, calls, awaited


def test_raycast_waits_for_the_screen_instead_of_sleeping(monkeypatch: pytest.MonkeyPatch) -> None:
    async def no_sleep(seconds: float) -> None:
        raise AssertionError("slept")

    monkeypatch.setattr(tools_mod.asyncio, "sleep", no_sleep)
    ctx, _, awaited = _raycast_ctx()
    assert asyncio.run(dispatch("raycast", {"query": "calculator", "run": True}, ctx)) == {"ok": True}
    # Never longer than the fixed waits these replaced: 0.35 s to open, 0.75 s for the results.
    # The results get longer to hold still: Enter on a half-filled list would run the wrong one.
    assert awaited == [(5.0, 1, 200, 350), (5.0, 2, 500, 750)]

    ctx, _, awaited = _raycast_ctx()
    asyncio.run(dispatch("raycast", {"query": "calculator"}, ctx))
    assert len(awaited) == 1  # the results are left open, and the step's own screenshot waits for them


def test_raycast_opens_types_and_runs() -> None:
    ctx, calls, _ = _raycast_ctx()
    assert asyncio.run(dispatch("raycast", {"query": "calculator", "run": True}, ctx)) == {"ok": True}
    assert calls == [("press_keys", "win+alt+space"), ("paste_text", "calculator", True), ("press_keys", "enter")]


def test_raycast_unavailable_when_not_installed() -> None:
    ctx, _ = make_ctx()
    assert asyncio.run(dispatch("raycast", {"query": "x"}, ctx))["error"] == "unavailable"


def test_optional_tools_follow_what_is_available() -> None:
    ctx, _ = make_ctx()
    assert [d["name"] for d in optional_declarations(ctx)] == ["run_powershell"]
    ctx.raycast_hotkey = "win+alt+space"
    ctx.powershell = False
    names = [d["name"] for d in optional_declarations(ctx)]
    assert names == ["raycast"]
    for d in optional_declarations(ctx):
        types.FunctionDeclaration.model_validate(d)


def test_powershell_unavailable_when_disabled() -> None:
    ctx, _ = make_ctx()
    ctx.powershell = False
    assert asyncio.run(dispatch("run_powershell", {"command": "Get-Date"}, ctx))["error"] == "unavailable"


def test_look_touches_nothing() -> None:
    ctx, calls = make_ctx()
    assert asyncio.run(dispatch("look", {}, ctx)) == {"ok": True}
    assert calls == []


@pytest.mark.parametrize("title", ["Untitled - Notepad", None])
def test_launch_reports_the_window_that_came_to_the_front(title: str | None) -> None:
    launched: list[str] = []
    ctx, _ = make_ctx(
        launch_app=lambda app_id: launched.append(app_id) or 1,  # the window that was in front just before
        wait_for_new_window=lambda before: title if before == 1 else "?",
    )
    result = asyncio.run(dispatch("launch_app", {"name": "Notepad"}, ctx))
    assert (result["launched"], result["window_in_front"]) == ("Notepad", title)
    assert launched == ["np"]


def test_launch_reports_when_the_user_is_in_control() -> None:
    def blocked(app_id: str) -> None:
        raise Blocked("user_active")

    ctx, _ = make_ctx(launch_app=blocked)
    assert asyncio.run(dispatch("launch_app", {"name": "Notepad"}, ctx)) == {"error": "blocked", "reason": "user_active"}


def test_update_frame_bumps_revision_only_when_geometry_changes() -> None:
    ctx, _ = make_ctx(frame=None)
    seen: list[tuple[bool, int]] = []
    for geometry in (1, 1, 2):
        ctx.wait_baseline = fake_frame()
        seen.append((ctx.update_frame(fake_frame(geometry=geometry)), ctx.geometry_revision))
    assert seen == [(False, 0), (False, 0), (True, 1)]
    assert ctx.wait_baseline is None
