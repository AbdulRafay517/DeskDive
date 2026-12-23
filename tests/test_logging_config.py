import json
import logging
from pathlib import Path

from desksurf.logging_config import setup_logging


def test_http_client_logs_cannot_leak_secret_urls() -> None:
    # httpx logs every request URL at INFO; the browser bridge URL carries a secret.
    setup_logging()
    for name in ("httpx", "httpx2", "httpcore", "mcp"):
        assert not logging.getLogger(name).isEnabledFor(logging.INFO), name


def test_timing_log_keeps_timings_but_never_what_was_said_or_done(tmp_path: Path) -> None:
    path = tmp_path / "logs" / "timing.log"
    setup_logging(timing_log=path)
    try:
        logger = logging.getLogger("desksurf.test")
        logger.info("heard", extra={"text": "my private words"})
        logger.info("tool call", extra={"tool": "type_text", "error": "secret detail", "ran_ms": 12})
        logger.info("something private in an unknown message")
        logger.warning("model request failed", exc_info=ValueError("sk-secret"))
        lines = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
    finally:
        setup_logging()
    assert [{k: v for k, v in line.items() if k != "ts"} for line in lines] == [
        {"msg": "heard"},
        {"msg": "tool call", "tool": "type_text", "ran_ms": 12},
    ]


def test_an_unwritable_timing_log_does_not_stop_the_agent(tmp_path: Path) -> None:
    blocker = tmp_path / "file"
    blocker.write_text("")
    setup_logging(timing_log=blocker / "timing.log")
    setup_logging()


def test_the_transcript_is_written_only_when_a_debug_log_is_asked_for(tmp_path: Path) -> None:
    from desksurf.logging_config import TRANSCRIPT

    transcript = logging.getLogger(TRANSCRIPT)
    path = tmp_path / "logs" / "debug.log"
    setup_logging()
    assert transcript.disabled and not transcript.propagate and not transcript.handlers
    setup_logging(debug_log=path)
    try:
        transcript.info("reply", extra={"output": [{"assistant": ["Opening Notepad."]}]})
        line = json.loads(path.read_text(encoding="utf-8"))
    finally:
        setup_logging()
    assert (line["msg"], line["output"]) == ("reply", [{"assistant": ["Opening Notepad."]}])
    assert transcript.disabled


def test_readable_history_has_no_screenshots_or_reasoning() -> None:
    from desksurf.brains import _readable

    items = [
        {"role": "user", "content": [{"type": "input_text", "text": "open notepad"}, {"type": "input_image", "image_url": "data:x"}]},
        {"type": "reasoning", "encrypted_content": "secret"},
        {"type": "reasoning", "encrypted_content": "secret", "summary": [{"type": "summary_text", "text": "Notepad is not open."}]},
        {"type": "function_call", "name": "launch_app", "arguments": '{"name": "Notepad"}', "call_id": "c1"},
        {"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": '{"ok": true}'}]},
    ]
    assert _readable(items) == [
        {"user": ["open notepad", "[screenshot]"]},
        {"thinking": ["Notepad is not open."]},
        {"call": "launch_app", "args": '{"name": "Notepad"}'},
        {"result": ['{"ok": true}']},
    ]


def test_the_debug_log_keeps_the_newest_screenshot_of_a_request(tmp_path: Path) -> None:
    import base64

    from desksurf.brains import _save_shot

    def shot(jpeg: bytes) -> dict:
        return {"type": "input_image", "image_url": "data:image/jpeg;base64," + base64.b64encode(jpeg).decode()}

    items = [
        {"role": "user", "content": [{"type": "input_text", "text": "hi"}, shot(b"old")]},
        {"type": "function_call_output", "call_id": "c1", "output": [shot(b"new")]},
        {"type": "function_call_output", "call_id": "c2", "output": "plain"},
    ]
    assert _save_shot(items) is None  # no debug log: nothing is written
    setup_logging(debug_log=tmp_path / "debug.log")
    try:
        name = _save_shot(items)
        assert _save_shot([{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]) is None
    finally:
        setup_logging()
    assert name is not None and (tmp_path / "debug-shots" / name).read_bytes() == b"new"
