import os
from dataclasses import dataclass, field

DEFAULT_MODEL = "gemini-4-live"
DEFAULT_RAYCAST_HOTKEY = "win+alt+space"


@dataclass(frozen=True)
class Settings:
    api_key: str = field(repr=False)
    model: str
    browser_mcp_url: str | None
    raycast_hotkey: str

    @classmethod
    def from_env(cls) -> "Settings":
        api_key = os.environ.get("GEMINI_API_KEY", "").strip()
        if not api_key:
            raise SystemExit("deskdive: GEMINI_API_KEY is not set. Set it to your Gemini API key and run again.")
        return cls(
            api_key=api_key,
            model=os.environ.get("DESKDIVE_MODEL", "").strip() or DEFAULT_MODEL,
            browser_mcp_url=os.environ.get("DESKDIVE_BROWSER_MCP_URL", "").strip() or None,
            raycast_hotkey=os.environ.get("DESKDIVE_RAYCAST_HOTKEY", "").strip() or DEFAULT_RAYCAST_HOTKEY,
        )
