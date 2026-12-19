import os
from collections.abc import Mapping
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


class SettingsError(ValueError):
    def __init__(self, field: str, message: str) -> None:
        super().__init__(message)
        self.field = field


@dataclass(frozen=True)
class Settings:
    api_key: str = field(repr=False)  # key for the model's own provider
    model: str
    browser_mcp_url: str | None = field(repr=False)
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
        try:
            return cls.from_values({})
        except SettingsError as exc:
            raise SystemExit(f"deskdive: {exc}") from None

    @classmethod
    def from_values(
        cls, values: Mapping[str, str | None], *,
        environ: Mapping[str, str] | None = None,
        require_credentials: bool = True,
    ) -> "Settings":
        env = os.environ if environ is None else environ

        def read(name: str) -> str:
            return ((values[name] if name in values else env.get(name)) or "").strip()

        gemini_key = read("GEMINI_API_KEY")
        openai_key = read("OPENAI_API_KEY") or None
        model = read("DESKDIVE_MODEL")
        if not model and openai_key and not gemini_key:
            model = DEFAULT_OPENAI_MODEL
        openai = is_openai_model(model)
        hydrogen = model.removeprefix("models/") == DEFAULT_STANDARD_MODEL
        backend = read("DESKDIVE_BACKEND").lower() or ("standard" if openai or hydrogen else "live")
        if backend not in {"live", "standard"}:
            raise SettingsError("DESKDIVE_BACKEND", "DESKDIVE_BACKEND must be live or standard.")
        if (openai or hydrogen) and backend == "live":
            raise SettingsError("DESKDIVE_BACKEND", "The selected model requires DESKDIVE_BACKEND=standard.")
        key_name = "OPENAI_API_KEY" if openai else "GEMINI_API_KEY"
        api_key = (openai_key if openai else gemini_key) or ""
        if require_credentials and not api_key:
            provider = "OpenAI" if openai else "Gemini"
            raise SettingsError(key_name, f"{key_name} is not set. Set it to your {provider} API key and run again.")
        reasoning = read("DESKDIVE_REASONING").lower() or DEFAULT_REASONING
        if reasoning not in _REASONING_LEVELS:
            raise SettingsError("DESKDIVE_REASONING", f"DESKDIVE_REASONING must be one of {', '.join(sorted(_REASONING_LEVELS))}.")
        default_model = DEFAULT_STANDARD_MODEL if backend == "standard" else DEFAULT_MODEL
        return cls(
            api_key=api_key,
            model=model or default_model,
            browser_mcp_url=read("DESKDIVE_BROWSER_MCP_URL") or None,
            raycast_hotkey=read("DESKDIVE_RAYCAST_HOTKEY") or DEFAULT_RAYCAST_HOTKEY,
            backend=backend,
            openai_api_key=openai_key,
            transcribe_model=read("DESKDIVE_TRANSCRIBE_MODEL") or DEFAULT_TRANSCRIBE_MODEL,
            reasoning=reasoning,
        )
