import json
import logging
import sys
from logging.handlers import RotatingFileHandler
from pathlib import Path

_STD_ATTRS = set(vars(logging.makeLogRecord({}))) | {"message", "asctime"}
# These log every request URL at INFO, and the browser bridge URL carries a secret.
_URL_LOGGERS = ("httpx", "httpx2", "httpcore", "mcp")

# The timing log is a file on the user's disk, so it holds only what is listed here: never words, paths or errors.
_TIMED = frozenset({"model selected", "speech started", "speech ended", "heard", "early start", "early end", "history resent", "model warmed",
    "model reply", "tool call", "screen settled", "stale screen", "step",
})
_TIMING_FIELDS = (
    "model", "fast", "words", "first_call_ms", "total_ms", "sent_items", "input_tokens", "cached_tokens", "service_tier",
    "tool", "ran_ms", "calls", "skipped", "matched", "settle_ms", "changed", "cells", "reason",
)
_TIMING_LOG_BYTES = 1_000_000
# What was said, done and answered. It reaches no handler, not even stderr, unless the user asks for a debug log.
TRANSCRIPT = "desksurf.transcript"
_DEBUG_LOG_BYTES = 5_000_000


class _JsonFormatter(logging.Formatter):
    def format(self, record: logging.LogRecord) -> str:
        entry: dict[str, object] = {
            "ts": self.formatTime(record),
            "level": record.levelname,
            "logger": record.name,
            "msg": record.getMessage(),
        }
        entry.update({k: v for k, v in vars(record).items() if k not in _STD_ATTRS})
        if record.exc_info:
            entry["exc"] = self.formatException(record.exc_info)
        return json.dumps(entry, default=str, ensure_ascii=False)


class _TimingFormatter(logging.Formatter):
    def format(self, record: logging.LogRecord) -> str:
        fields = {name: vars(record)[name] for name in _TIMING_FIELDS if name in vars(record)}
        return json.dumps({"ts": self.formatTime(record), "msg": record.msg, **fields}, default=str)


def _timing_handler(path: Path) -> logging.Handler:
    path.parent.mkdir(parents=True, exist_ok=True)
    handler = RotatingFileHandler(path, maxBytes=_TIMING_LOG_BYTES, backupCount=1, encoding="utf-8")
    handler.setFormatter(_TimingFormatter())
    handler.addFilter(lambda record: record.msg in _TIMED)
    return handler


def _debug_handler(path: Path) -> logging.Handler:
    path.parent.mkdir(parents=True, exist_ok=True)
    handler = RotatingFileHandler(path, maxBytes=_DEBUG_LOG_BYTES, backupCount=1, encoding="utf-8")
    handler.setFormatter(_JsonFormatter())
    return handler


def _setup_transcript(debug_log: Path | None) -> None:
    transcript = logging.getLogger(TRANSCRIPT)
    transcript.propagate = False
    for old in transcript.handlers[:]:
        transcript.removeHandler(old)
        old.close()
    transcript.disabled = True
    if debug_log is None:
        return
    try:
        transcript.addHandler(_debug_handler(debug_log))
        transcript.disabled = False
    except OSError as error:
        logging.getLogger(__name__).warning("no debug log", extra={"error_type": type(error).__name__})


def setup_logging(level: int = logging.INFO, *, timing_log: Path | None = None, debug_log: Path | None = None) -> None:
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(_JsonFormatter())
    logging.basicConfig(level=level, handlers=[handler], force=True)
    if timing_log is not None:
        try:
            logging.getLogger().addHandler(_timing_handler(timing_log))
        except OSError as error:
            logging.getLogger(__name__).warning("no timing log", extra={"error_type": type(error).__name__})
    _setup_transcript(debug_log)
    for name in _URL_LOGGERS:
        logging.getLogger(name).setLevel(logging.WARNING)
