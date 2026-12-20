import logging

from desksurf.logging_config import setup_logging


def test_http_client_logs_cannot_leak_secret_urls() -> None:
    # httpx logs every request URL at INFO; the browser bridge URL carries a secret.
    setup_logging()
    for name in ("httpx", "httpx2", "httpcore", "mcp"):
        assert not logging.getLogger(name).isEnabledFor(logging.INFO), name
