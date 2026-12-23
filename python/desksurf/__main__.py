import asyncio
import contextlib
import os
import sys
from pathlib import Path

from desksurf.logging_config import setup_logging
from desksurf.settings import Settings


def main() -> None:
    local = os.environ.get("LOCALAPPDATA")
    logs = Path(local) / "DeskSurf" / "logs" if local else None
    debug = os.environ.get("DESKSURF_DEBUG_LOG", "").strip().lower() in {"1", "true", "yes", "on"}
    setup_logging(
        timing_log=logs / "timing.log" if logs else None,
        debug_log=logs / "debug.log" if logs and debug else None,
    )
    if sys.argv[1:] == ["--desktop-worker"]:
        from desksurf.desktop_worker import main as run_worker

        raise SystemExit(run_worker())

    from desksurf.session import run

    settings = Settings.from_env()
    with contextlib.suppress(KeyboardInterrupt):
        asyncio.run(run(settings))


if __name__ == "__main__":
    main()
