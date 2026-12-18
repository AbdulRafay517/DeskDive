import asyncio
import contextlib

from deskdive.logging_config import setup_logging
from deskdive.session import run
from deskdive.settings import Settings


def main() -> None:
    setup_logging()
    settings = Settings.from_env()
    with contextlib.suppress(KeyboardInterrupt):
        asyncio.run(run(settings))


if __name__ == "__main__":
    main()
