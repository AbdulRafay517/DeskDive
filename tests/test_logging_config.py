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
