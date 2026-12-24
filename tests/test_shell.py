import subprocess

import pytest
from desksurf import shell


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
    ran: list[str] = []

    class FakeWorker:
        def alive(self) -> bool:
            return True

        def run(self, command: str, timeout: float) -> dict[str, object]:
            ran.append(command)
            return {"exit_code": 0, "output": "", "errors": ""}

        def close(self) -> None:
            pass

    shell.close_shell()
    monkeypatch.setattr(shell, "_get_worker", lambda: FakeWorker())
    for command in ('Start-Process explorer "$HOME\\Downloads"', "Stop-Process -Name notepad; Start-Process explorer"):
        assert "error" not in shell.run_powershell(command)
    assert len(ran) == 2


def test_times_out(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(shell, "_TIMEOUT_S", 1.0)
    assert shell.run_powershell("Start-Sleep -Seconds 5")["error"] == "timeout"
    # Worker is replaced after a timeout so the next call still works (allow time for cold worker respawn).
    monkeypatch.setattr(shell, "_TIMEOUT_S", 10.0)
    assert shell.run_powershell("Write-Output 'ok'")["output"] == "ok"


def test_runs_hidden_without_a_window(monkeypatch: pytest.MonkeyPatch) -> None:
    seen: dict[str, object] = {}

    class FakeProc:
        stdin = None
        stdout = iter([])

        def poll(self) -> None:
            return None

        def kill(self) -> None:
            pass

        def wait(self, timeout: float | None = None) -> int:
            return 0

    def fake_popen(*args: object, **kwargs: object) -> FakeProc:
        seen.update(kwargs)
        return FakeProc()

    shell.close_shell()
    monkeypatch.setattr(shell.subprocess, "Popen", fake_popen)
    worker = shell._PowerShellWorker()
    worker.close()
    assert isinstance(seen["creationflags"], int) and seen["creationflags"] & subprocess.CREATE_NO_WINDOW


def test_formatted_window_listing_survives_pipeline() -> None:
    result = shell.run_powershell(
        "Get-Process -Id $PID | Select-Object Id,ProcessName | Format-Table -AutoSize"
    )
    assert result["exit_code"] == 0
    assert "ProcessName" in result["output"]


def test_write_host_and_warnings_reach_the_output_in_order() -> None:
    result = shell.run_powershell("Write-Host 'one'; Write-Output 'two'; Write-Warning 'three'")
    assert result["exit_code"] == 0
    assert [line.strip() for line in str(result["output"]).splitlines()] == ["one", "two", "three"]


def test_errors_stay_out_of_the_output() -> None:
    result = shell.run_powershell("Write-Host 'shown'; Write-Error 'broken'")
    assert result["exit_code"] == 1
    assert str(result["output"]).strip() == "shown" and "broken" in str(result["errors"])
