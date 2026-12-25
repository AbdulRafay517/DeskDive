import json
import math
from itertools import product
from pathlib import Path
from typing import Any

import numpy as np
from desksurf.audio import wav
from desksurf.brains import openai_tool
from desksurf.ear import to_realtime_rate, transcription_session
from desksurf.prompt import build_instruction
from desksurf.settings import Settings, SettingsError
from desksurf.tools import (
    POWERSHELL_DECLARATION,
    RAYCAST_DECLARATION,
    TOOL_DECLARATIONS,
    tool_status,
)

HERE = Path(__file__).parent
KEYS = {"GEMINI_API_KEY": "g-key", "OPENAI_API_KEY": "o-key"}
LONG = "a name that is far too long to fit in the caption"

STATUS_CASES: list[tuple[str, dict[str, Any]]] = [
    ("show_text", {"text": "hi"}),
    ("request_confirmation", {"action": "send"}),
    ("launch_app", {"name": "Notepad"}),
    ("launch_app", {}),
    ("launch_app", {"name": LONG}),
    ("launch_app", {"name": "  two\n words "}),
    ("run_powershell", {"command": "x"}),
    ("wait", {}),
    ("look", {}),
    ("list_windows", {}),
    ("focus_window", {"id": 1}),
    ("close_window", {"id": 1}),
    ("hover", {"x": 1, "y": 1}),
    ("raycast", {"query": "calc"}),
    ("raycast", {}),
    ("click_named", {"name": "Save"}),
    ("click_named", {}),
    ("click", {"x": 1, "y": 1}),
    ("click_all", {"points": [1, 1]}),
    ("type_text", {"text": "secret"}),
    ("press_keys", {"combo": "ctrl+s"}),
    ("press_keys", {}),
    ("scroll", {"x": 1, "y": 1, "notches": 1}),
    ("find_element", {"name": "Save"}),
    ("find_element", {}),
    ("new_page", {}),
    ("navigate_page", {}),
    ("read_page", {}),
    ("click_element", {}),
    ("fill_element", {}),
    ("point_at", {}),
    ("annotate", {}),
    ("some_browser_tool", {}),
]

SETTINGS_CASES: list[tuple[dict[str, str | None], dict[str, str], bool]] = [
    ({}, {}, False),
    ({}, {}, True),
    ({}, KEYS, True),
    ({"DESKSURF_MODEL": "gemini-4-live"}, KEYS, True),
    ({"DESKSURF_MODEL": "gemini-4-live"}, {}, True),
    ({"DESKSURF_MODEL": "gemini-4-live", "GEMINI_API_KEY": None}, KEYS, True),
    ({"DESKSURF_MODEL": "gemini-4-live", "DESKSURF_BACKEND": "standard"}, KEYS, True),
    ({"DESKSURF_MODEL": "gemini-4-hydrogen"}, KEYS, True),
    ({"DESKSURF_MODEL": "models/gemini-4-hydrogen"}, KEYS, True),
    ({"DESKSURF_MODEL": "gemini-4-hydrogen", "DESKSURF_BACKEND": "live"}, KEYS, True),
    ({"DESKSURF_MODEL": "gpt-custom", "DESKSURF_BACKEND": "live"}, KEYS, True),
    ({"DESKSURF_MODEL": " gpt-custom ", "DESKSURF_BACKEND": " STANDARD "}, KEYS, True),
    ({"DESKSURF_BACKEND": "nope"}, KEYS, True),
    ({"DESKSURF_REASONING": "High"}, KEYS, True),
    ({"DESKSURF_REASONING": "extreme"}, KEYS, True),
    ({"DESKSURF_SPEED": "Fast"}, KEYS, True),
    ({"DESKSURF_SPEED": "standard"}, KEYS, True),
    ({"DESKSURF_SPEED": "warp"}, KEYS, True),
    ({"DESKSURF_BROWSER_MCP_URL": "http://127.0.0.1:1/mcp", "DESKSURF_RAYCAST_HOTKEY": "win+space"}, KEYS, True),
    ({"DESKSURF_TRANSCRIBE_MODEL": "other"}, {**KEYS, "DESKSURF_BROWSER_MCP_URL": "http://env/mcp"}, True),
    ({"DESKSURF_BROWSER_MCP_URL": None}, {**KEYS, "DESKSURF_BROWSER_MCP_URL": "http://env/mcp"}, True),
]


def _settings_outcome(values: dict[str, str | None], environ: dict[str, str], require: bool) -> dict[str, Any]:
    try:
        settings = Settings.from_values(values, environ=environ, require_credentials=require)
    except SettingsError as error:
        return {"field": error.field, "message": str(error)}
    return {**vars(settings), "provider": settings.provider}


def _write_json(name: str, value: object) -> None:
    (HERE / name).write_text(json.dumps(value, indent=1, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")


def main() -> None:
    _write_json("declarations.json", TOOL_DECLARATIONS)
    _write_json("declaration_powershell.json", POWERSHELL_DECLARATION)
    _write_json("declaration_raycast.json", RAYCAST_DECLARATION)
    everything = [*TOOL_DECLARATIONS, POWERSHELL_DECLARATION, RAYCAST_DECLARATION]
    _write_json("openai_tools.json", [openai_tool(d) for d in everything])
    for raycast, powershell, es, standard in product((False, True), repeat=4):
        text = build_instruction(raycast=raycast, powershell=powershell, everything=es, standard=standard)
        name = f"instruction_{raycast:d}{powershell:d}{es:d}{standard:d}.txt"
        (HERE / name).write_text(text, encoding="utf-8", newline="\n")
    _write_json("tool_status.json", [[name, args, tool_status(name, args)] for name, args in STATUS_CASES])
    _write_json("settings.json", [[*case, _settings_outcome(*case)] for case in SETTINGS_CASES])
    _write_json("transcription_session.json", transcription_session("gpt-live-transcribe"))
    sine = np.array([round(12000 * math.sin(2 * math.pi * 440 * i / 16000)) for i in range(16000)], dtype=np.int16).tobytes()
    (HERE / "resample_in.bin").write_bytes(sine)
    (HERE / "resample_out.bin").write_bytes(to_realtime_rate(sine))
    (HERE / "wav.bin").write_bytes(wav(sine[:320]))


if __name__ == "__main__":
    main()
