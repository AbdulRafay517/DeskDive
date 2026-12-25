from desksurf.prompt import build_instruction


def test_raycast_section_only_when_installed() -> None:
    assert "raycast" in build_instruction(raycast=True, powershell=True)
    assert "raycast" not in build_instruction(raycast=False, powershell=True)


def test_powershell_comes_first_when_available() -> None:
    text = build_instruction(raycast=True, powershell=True)
    assert text.index("run_powershell") < text.index("raycast") < text.index("launch_app")
    assert "run_powershell" not in build_instruction(raycast=False, powershell=False)


def test_file_search_uses_everything_only_when_installed() -> None:
    assert "es.exe" in build_instruction(raycast=False, powershell=True, everything=True)
    without = build_instruction(raycast=False, powershell=True, everything=False)
    assert "es.exe" not in without
    assert "Get-ChildItem" in without


def test_closing_is_about_one_window_and_never_its_process() -> None:
    for powershell in (True, False):
        text = build_instruction(raycast=False, powershell=powershell)
        assert "a window is not its app" in text and "call close_window" in text
        assert "Get-Process" not in text
        assert ("NEVER close a window through its app or process" in text) == powershell


def test_window_tools_are_offered_with_and_without_powershell() -> None:
    for powershell in (True, False):
        text = build_instruction(raycast=False, powershell=powershell)
        assert "list_windows" in text and "focus_window" in text


def test_only_the_live_prompt_asks_for_one_action_at_a_time() -> None:
    one_at_a_time = "Take one action toward a goal"
    assert one_at_a_time in build_instruction(raycast=False, powershell=True)
    standard = build_instruction(raycast=False, powershell=True, standard=True)
    assert one_at_a_time not in standard and "Batch predictable" in standard


def test_error_recovery_is_included_for_both_backends() -> None:
    for standard in (False, True):
        text = build_instruction(raycast=False, powershell=True, standard=standard)
        assert "at most three attempts in total" in text
        assert "without a fixed retry limit" in text
        assert "honor the user's stop, takeover" in text


def test_an_unchanged_screen_is_explained_to_both_backends() -> None:
    for standard in (False, True):
        assert '"screen": "unchanged"' in build_instruction(raycast=False, powershell=True, standard=standard)
