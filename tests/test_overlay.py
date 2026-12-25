from types import SimpleNamespace

import pytest
from desksurf import _native, overlay


@pytest.fixture(autouse=True)
def _reset_overlay_sink(monkeypatch: pytest.MonkeyPatch):
    monkeypatch.delenv("DESKSURF_HOST_OVERLAY", raising=False)
    overlay.set_sink(None)
    yield
    overlay.set_sink(None)


def test_cli_fallback_routes_all_overlay_calls_to_native() -> None:
    calls: list[tuple] = []
    native = SimpleNamespace(
        overlay_text=lambda *a, **kw: calls.append(("text", a, kw)),
        overlay_mark=lambda *a, **kw: calls.append(("mark", a, kw)),
        overlay_clear_marks=lambda: calls.append(("clear_marks",)),
        overlay_clear=lambda: calls.append(("clear",)),
    )

    overlay.text(native, "Allow: delete?  Enter = yes, Esc = no", 15000, kind="confirm")
    overlay.mark(native, "circle", [(100, 200)], 2000)
    overlay.clear_marks(native)
    overlay.clear(native)

    assert calls == [
        ("text", ("Allow: delete?  Enter = yes, Esc = no", 15000), {"kind": "confirm"}),
        ("mark", ("circle", [(100, 200)], 2000), {}),
        ("clear_marks",),
        ("clear",),
    ]


def test_host_overlay_routes_text_marks_and_clears_without_native(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("DESKSURF_HOST_OVERLAY", "1")
    emitted: list[dict[str, object]] = []
    overlay.set_sink(emitted.append)
    native_calls: list[str] = []
    native = SimpleNamespace(
        backdrop_luma=lambda cols, rows: [200] * (cols * rows),
        overlay_text=lambda *a, **kw: native_calls.append("text"),
        overlay_mark=lambda *a, **kw: native_calls.append("mark"),
        overlay_clear_marks=lambda: native_calls.append("clear_marks"),
        overlay_clear=lambda: native_calls.append("clear"),
    )

    overlay.text(native, "Hello desktop", 4000, kind="reply")
    overlay.text(native, "Allow: send?  Enter = yes, Esc = no", 15000, kind="confirm")
    overlay.mark(native, "arrow", [(10, 20), (30, 40)], 8000, label="Here")
    overlay.mark(native, "text", [(50, 60)], 3000, color="red", label="Red note", anchor="top-right")
    overlay.clear_marks(native)
    overlay.clear(native)

    assert not native_calls
    assert emitted[0]["action"] == "text"
    assert emitted[0]["text"] == "Hello desktop"
    assert emitted[0]["kind"] == "reply"
    assert isinstance(emitted[0]["luma"], list) and len(emitted[0]["luma"]) == 144

    # Confirmation pill uses fixed palette and omits backdrop luma.
    assert emitted[1] == {
        "action": "text",
        "text": "Allow: send?  Enter = yes, Esc = no",
        "ms": 15000,
        "kind": "confirm",
    }

    assert emitted[2]["action"] == "mark"
    assert emitted[2]["shape"] == "arrow"
    assert emitted[2]["points"] == [[10, 20], [30, 40]]
    assert emitted[2]["label"] == "Here"
    assert isinstance(emitted[2]["luma"], list) and len(emitted[2]["luma"]) == 144

    # Explicit color skips backdrop luma sampling.
    assert emitted[3] == {
        "action": "mark",
        "shape": "text",
        "points": [[50, 60]],
        "ms": 3000,
        "color": "red",
        "label": "Red note",
        "anchor": "top-right",
    }
    assert emitted[4] == {"action": "clear_marks"}
    assert emitted[5] == {"action": "clear"}


def test_host_overlay_clips_oversized_text_and_points(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("DESKSURF_HOST_OVERLAY", "1")
    emitted: list[dict[str, object]] = []
    overlay.set_sink(emitted.append)
    native = SimpleNamespace()

    overlay.text(native, "x" * 5000, 3000, kind="confirm")
    points = [(i, i * 2) for i in range(1000)]
    overlay.mark(native, "freehand", points, 5000)

    assert len(str(emitted[0]["text"])) == 2000
    sent_points = emitted[1]["points"]
    assert isinstance(sent_points, list)
    assert len(sent_points) == 512
    assert sent_points[0] == [0, 0]
    assert sent_points[-1] == [999, 1998]


def test_overlay_tools_draw_through_the_registered_presenter() -> None:
    calls: list[tuple] = []
    presenter = SimpleNamespace(
        text=lambda *a, **kw: calls.append(("text", a, kw)),
        mark=lambda *a, **kw: calls.append(("mark", a, kw)),
        clear_marks=lambda: calls.append(("clear_marks",)),
        clear=lambda: calls.append(("clear",)),
    )
    _native.set_presenter(presenter)
    try:
        assert _native.run_tool("show_text", {"text": "Hi", "color": "red"}, None) == {"ok": True}
    finally:
        _native.set_presenter(None)
    assert calls == [("mark", ("text", [], 4000), {"color": "red", "label": "Hi", "anchor": None})]
