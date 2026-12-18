import os
from dataclasses import dataclass, field

DEFAULT_MODEL = "gemini-4-live"
DEFAULT_STANDARD_MODEL = "gemini-4-hydrogen"
DEFAULT_OPENAI_MODEL = "gpt-6.1-terra"
DEFAULT_TRANSCRIBE_MODEL = "gpt-live-transcribe"
DEFAULT_REASONING = "none"
DEFAULT_RAYCAST_HOTKEY = "win+alt+space"
_REASONING_LEVELS = {"none", "minimal", "low", "medium", "high", "xhigh", "max"}


def is_openai_model(model: str) -> bool:
    return model.startswith("gpt-")


@dataclass(frozen=True)
class Settings:
    api_key: str = field(repr=False)  # key for the model's own provider
    model: str
    browser_mcp_url: str | None
    raycast_hotkey: str
    backend: str = "live"
    openai_api_key: str | None = field(default=None, repr=False)  # enables live transcription
    transcribe_model: str = DEFAULT_TRANSCRIBE_MODEL
    reasoning: str = DEFAULT_REASONING

    @property
    def provider(self) -> str:
        return "openai" if is_openai_model(self.model) else "gemini"

    @classmethod
    def from_env(cls) -> "Settings":
        gemini_key = os.environ.get("GEMINI_API_KEY", "").strip()
        openai_key = os.environ.get("OPENAI_API_KEY", "").strip() or None
        model = os.environ.get("DESKDIVE_MODEL", "").strip()
        if not model and openai_key and not gemini_key:
            model = DEFAULT_OPENAI_MODEL
        openai = is_openai_model(model)
        hydrogen = model.removeprefix("models/") == DEFAULT_STANDARD_MODEL
        backend = os.environ.get("DESKDIVE_BACKEND", "").strip().lower() or ("standard" if openai or hydrogen else "live")
        if backend not in {"live", "standard"}:
            raise SystemExit("deskdive: DESKDIVE_BACKEND must be live or standard.")
        if (openai or hydrogen) and backend == "live":
            raise SystemExit(f"deskdive: {model} requires DESKDIVE_BACKEND=standard.")
        if openai:
            if not openai_key:
                raise SystemExit("deskdive: OPENAI_API_KEY is not set. Set it to your OpenAI API key and run again.")
            api_key = openai_key
        else:
            if not gemini_key:
                raise SystemExit("deskdive: GEMINI_API_KEY is not set. Set it to your Gemini API key and run again.")
            api_key = gemini_key
        reasoning = os.environ.get("DESKDIVE_REASONING", "").strip().lower() or DEFAULT_REASONING
        if reasoning not in _REASONING_LEVELS:
            raise SystemExit(f"deskdive: DESKDIVE_REASONING must be one of {', '.join(sorted(_REASONING_LEVELS))}.")
        default_model = DEFAULT_STANDARD_MODEL if backend == "standard" else DEFAULT_MODEL
        return cls(
            api_key=api_key,
            model=model or default_model,
            browser_mcp_url=os.environ.get("DESKDIVE_BROWSER_MCP_URL", "").strip() or None,
            raycast_hotkey=os.environ.get("DESKDIVE_RAYCAST_HOTKEY", "").strip() or DEFAULT_RAYCAST_HOTKEY,
            backend=backend,
            openai_api_key=openai_key,
            transcribe_model=os.environ.get("DESKDIVE_TRANSCRIBE_MODEL", "").strip() or DEFAULT_TRANSCRIBE_MODEL,
            reasoning=reasoning,
        )
