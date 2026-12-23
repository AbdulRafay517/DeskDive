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


def test_closing_by_name_is_offered_only_with_powershell() -> None:
    with_shell = build_instruction(raycast=False, powershell=True)
    assert "CloseMainWindow" in with_shell and "MainWindowTitle" in with_shell and "AppActivate" in with_shell
    without = build_instruction(raycast=False, powershell=False)
    assert "CloseMainWindow" not in without and "Get-Process" not in without
    assert "alt+f4" in without


def test_only_the_live_prompt_asks_for_one_action_at_a_time() -> None:
    one_at_a_time = "Take one action toward a goal"
    assert one_at_a_time in build_instruction(raycast=False, powershell=True)
    standard = build_instruction(raycast=False, powershell=True, standard=True)
    assert one_at_a_time not in standard and "Batch predictable" in standard
