import pytest

from deskdive.settings import DEFAULT_OPENAI_MODEL, Settings, SettingsError


def test_desktop_settings_override_environment_and_suppress_url() -> None:
    settings = Settings.from_values(
        {
            "GEMINI_API_KEY": "saved-key",
            "DESKDIVE_MODEL": "models/gemini-4-hydrogen",
            "DESKDIVE_BROWSER_MCP_URL": None,
        },
        environ={
            "GEMINI_API_KEY": "inherited-key",
            "DESKDIVE_MODEL": "gemini-4-live",
            "DESKDIVE_BROWSER_MCP_URL": "https://host/secret",
            "DESKDIVE_RAYCAST_HOTKEY": "win+space",
        },
    )

    assert settings.api_key == "saved-key"
    assert settings.model == "models/gemini-4-hydrogen"
    assert settings.backend == "standard"
    assert settings.browser_mcp_url is None
    assert settings.raycast_hotkey == "win+space"
    assert "saved-key" not in repr(settings)


def test_cleared_key_is_not_recovered_from_environment() -> None:
    with pytest.raises(SettingsError) as caught:
        Settings.from_values({"GEMINI_API_KEY": None, "DESKDIVE_MODEL": "gemini-4-live"}, environ={"GEMINI_API_KEY": "inherited-key"})

    assert caught.value.field == "GEMINI_API_KEY"
    assert "inherited-key" not in str(caught.value)


def test_validation_without_credentials_and_openai_defaults() -> None:
    Settings.from_values({}, environ={}, require_credentials=False)
    settings = Settings.from_values({"OPENAI_API_KEY": "saved-key"}, environ={})
    assert settings.model == DEFAULT_OPENAI_MODEL
    assert settings.backend == "standard"


def test_backend_issue_names_field_without_repeating_user_entry() -> None:
    with pytest.raises(SettingsError) as caught:
        Settings.from_values({"DESKDIVE_MODEL": "gpt-custom", "DESKDIVE_BACKEND": "live"}, environ={})

    assert caught.value.field == "DESKDIVE_BACKEND"
    assert "gpt-custom" not in str(caught.value)


def test_invalid_reasoning_and_browser_url_are_not_echoed() -> None:
    sentinel = "sensitive-sentinel"
    with pytest.raises(SettingsError) as caught:
        Settings.from_values(
            {"DESKDIVE_REASONING": sentinel, "DESKDIVE_BROWSER_MCP_URL": f"https://example.invalid/{sentinel}"},
            environ={},
            require_credentials=False,
        )
    assert caught.value.field == "DESKDIVE_REASONING"
    assert sentinel not in str(caught.value)

    settings = Settings.from_values(
        {"DESKDIVE_BROWSER_MCP_URL": f"https://example.invalid/{sentinel}"},
        environ={},
        require_credentials=False,
    )
    assert sentinel not in repr(settings)


def test_browser_connection_exception_does_not_log_url(monkeypatch, caplog) -> None:
    import asyncio
    from contextlib import AsyncExitStack

    from deskdive import browser

    sentinel = "sensitive-sentinel"

    def refuse(url: str):
        raise RuntimeError(f"Unable to connect to {url}")

    async def connect() -> None:
        async with AsyncExitStack() as stack:
            assert await browser.connect(stack, f"https://example.invalid/{sentinel}") is None

    monkeypatch.setattr(browser.mcp, "Client", refuse)
    asyncio.run(connect())

    assert "cannot reach the Brave MCP bridge" in caplog.text
    assert sentinel not in caplog.text
