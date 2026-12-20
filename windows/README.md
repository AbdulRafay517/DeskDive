# DeskDive for Windows

## Build the Windows x64 folder

Use Windows 11 x64, the .NET 10 SDK, the Visual Studio C++ build tools and Windows SDK, Rust with the MSVC target, and an x64 CPython 3.12 or later installation with pip and Maturin 1.x. Keep the source checkout on a local Windows drive for the native tools. Download the matching **Windows embeddable package (64-bit)** for the interpreter version you build with.

From PowerShell in the repository:

```powershell
.\windows\deployment\Build-DeskDive.ps1 `
    -BuildPython 'C:\Python312\python.exe' `
    -EmbeddedPythonZip 'C:\Downloads\python-3.12.10-embed-amd64.zip' `
    -OutputDirectory 'C:\Builds\DeskDive'
```

Use a new output directory. The build publishes .NET and Windows App SDK app-locally, builds the Rust/Python wheel with Maturin, and vendors that wheel and its dependencies into the bundled CPython runtime. The dependency report records the resolved Python distributions. An optional `-Wheelhouse` points pip at cached dependency wheels. NuGet and Cargo have separate restore and cache requirements.

Distribute the entire output folder. Keep the executable next to the bundled runtime files. [Windows App SDK self-contained deployment](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/self-contained-deploy/deploy-self-contained-apps), [Python embeddable distribution](https://docs.python.org/3/using/windows.html#the-embeddable-package)

## Install and uninstall

From the unpacked distribution folder, run `.\Install-DeskDive.ps1` as the signed-in user, then open **DeskDive** from Start. The default install folder is `%LOCALAPPDATA%\DeskDive\App`. The app starts in User control. Enable sign-in startup from the DeskDive tray menu if desired.

For an isolated install, pass `-InstallDirectory` with a new path and `-NoShortcut` to skip creating the Start menu shortcut. Run `DeskDive.App.exe` from that folder.

To uninstall or replace a build, choose **Quit** from the DeskDive tray menu, then run `Uninstall-DeskDive.ps1` from the installed folder. The script removes the application's sign-in entry if it points to that install. Your saved settings remain under your Windows account.
