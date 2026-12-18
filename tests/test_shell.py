import subprocess

import pytest
from deskdive import shell


def test_runs_command_and_returns_output() -> None:
    result = shell.run_powershell("Write-Output (6 * 7)")
    assert result["exit_code"] == 0 and str(result["output"]).strip() == "42"


def test_reports_failure_with_errors() -> None:
    result = shell.run_powershell("Get-Item 'C:\\definitely\\not\\here'")
    assert result["exit_code"] != 0 and result["errors"]


@pytest.mark.parametrize("command", ["Start-Process notepad -Verb RunAs", "sudo net user", "runas /user:admin cmd"])
def test_refuses_commands_that_ask_for_admin(command: str) -> None:
    assert shell.run_powershell(command)["error"] == "refused"


@pytest.mark.parametrize(
    "command",
    [
        'Stop-Process -Name "explorer" -Force -ErrorAction SilentlyContinue; Start-Process "spotify:"',
        "Get-Process explorer | Stop-Process",
        "taskkill /f /im explorer.exe",
        "(Get-Process explorer).Kill()",
    ],
)
def test_refuses_to_stop_the_windows_shell(command: str) -> None:
    assert shell.run_powershell(command)["error"] == "refused"


def test_other_uses_of_explorer_and_stop_process_still_run(monkeypatch: pytest.MonkeyPatch) -> None:
    ran: list[object] = []
    monkeypatch.setattr(shell.subprocess, "run", lambda *a, **k: ran.append(a) or subprocess.CompletedProcess[bytes](["powershell"], 0, stdout=b"", stderr=b""))
    for command in ('Start-Process explorer "$HOME\\Downloads"', "Stop-Process -Name notepad; Start-Process explorer"):
        assert "error" not in shell.run_powershell(command)
    assert len(ran) == 2


def test_times_out(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(shell, "_TIMEOUT_S", 1)
    assert shell.run_powershell("Start-Sleep -Seconds 5")["error"] == "timeout"


def test_runs_hidden_without_a_window(monkeypatch: pytest.MonkeyPatch) -> None:
    seen: dict[str, object] = {}

    def fake_run(*args: object, **kwargs: object) -> subprocess.CompletedProcess[bytes]:
        seen.update(kwargs)
        return subprocess.CompletedProcess[bytes](["powershell"], 0, stdout=b"", stderr=b"")

    monkeypatch.setattr(shell.subprocess, "run", fake_run)
    shell.run_powershell("Get-Date")
    assert isinstance(seen["creationflags"], int) and seen["creationflags"] & subprocess.CREATE_NO_WINDOW
