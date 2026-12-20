import asyncio
import contextlib
import sys

from deskdive.logging_config import setup_logging
from deskdive.settings import Settings


def main() -> None:
    setup_logging()
    if sys.argv[1:] == ["--desktop-worker"]:
        from deskdive.desktop_worker import main as run_worker

        raise SystemExit(run_worker())

    from deskdive.session import run

    settings = Settings.from_env()
    with contextlib.suppress(KeyboardInterrupt):
        asyncio.run(run(settings))


if __name__ == "__main__":
    main()
