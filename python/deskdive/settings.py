import os
from dataclasses import dataclass, field

DEFAULT_MODEL = "gemini-3.8-live"


@dataclass(frozen=True)
class Settings:
    api_key: str = field(repr=False)
    model: str
    full_duplex: bool

    @classmethod
    def from_env(cls) -> "Settings":
        api_key = os.environ.get("GEMINI_API_KEY", "").strip()
        if not api_key:
            raise SystemExit("deskdive: GEMINI_API_KEY is not set. Set it to your Gemini API key and run again.")
        return cls(
            api_key=api_key,
            model=os.environ.get("DESKDIVE_MODEL", "").strip() or DEFAULT_MODEL,
            full_duplex=os.environ.get("DESKDIVE_FULL_DUPLEX") == "1",
        )
