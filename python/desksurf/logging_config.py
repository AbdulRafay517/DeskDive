import json
import logging
import sys

_STD_ATTRS = set(vars(logging.makeLogRecord({}))) | {"message", "asctime"}
# These log every request URL at INFO, and the browser bridge URL carries a secret.
_URL_LOGGERS = ("httpx", "httpx2", "httpcore", "mcp")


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


def setup_logging(level: int = logging.INFO) -> None:
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(_JsonFormatter())
    logging.basicConfig(level=level, handlers=[handler], force=True)
    for name in _URL_LOGGERS:
        logging.getLogger(name).setLevel(logging.WARNING)
