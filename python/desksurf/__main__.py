import asyncio
import contextlib
import os
import sys
from pathlib import Path

from desksurf.logging_config import setup_logging
from desksurf.settings import Settings


def main() -> None:
    local = os.environ.get("LOCALAPPDATA")
    setup_logging(timing_log=Path(local) / "DeskSurf" / "logs" / "timing.log" if local else None)
    if sys.argv[1:] == ["--desktop-worker"]:
        from desksurf.desktop_worker import main as run_worker

        raise SystemExit(run_worker())

    from desksurf.session import run

    settings = Settings.from_env()
    with contextlib.suppress(KeyboardInterrupt):
        asyncio.run(run(settings))


if __name__ == "__main__":
    main()
