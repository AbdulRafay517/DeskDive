from deskdive.prompt import build_instruction


def test_raycast_section_only_when_installed() -> None:
    assert "raycast" in build_instruction(raycast=True, powershell=True)
    assert "raycast" not in build_instruction(raycast=False, powershell=True)


def test_powershell_comes_first_when_available() -> None:
    text = build_instruction(raycast=True, powershell=True)
    assert text.index("run_powershell") < text.index("raycast") < text.index("launch_app")
    assert "run_powershell" not in build_instruction(raycast=False, powershell=False)
