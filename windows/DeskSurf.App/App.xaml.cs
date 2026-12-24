using System.Security.Cryptography;
using System.Text.Json;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.Windows.AppLifecycle;
using Velopack;

namespace DeskSurf.Windows;

public partial class App : Application
{
    private readonly DispatcherQueue _dispatcher = DispatcherQueue.GetForCurrentThread();
    private readonly SettingsStore _store = new();
    private readonly AppInstance _instance;
    private MainWindow? _window;
    private StatusOverlay? _overlay;
    private DesktopOverlay? _desktopOverlay;
    private GlobalHotkey? _hotkey;
    private SetupWindow? _setup;
    private UpdateInfo? _update;
    private TrayIcon? _tray;
    private WorkerClient? _worker;
    private WorkerState _state = WorkerState.Offline;
    private bool _sessionAvailable = true;
    private bool _enablePending;
    private bool _quitting;
    private bool _recovering;
    private int _workerGeneration;

    internal App(AppInstance instance)
    {
        _instance = instance;
        InitializeComponent();
        _instance.Activated += OnRedirected;
    }

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        try
        {
            _tray = new TrayIcon(Toggle, ShowSettings, Quit, () => _ = RequestUserControlAsync(), SetSessionAvailable);
        }
        catch (IOException)
        {
            ShowSettings();
            _window?.SetRuntimeState("DeskSurf could not create its tray icon.");
            return;
        }
        try
        {
            _overlay = new StatusOverlay();
            _desktopOverlay = new DesktopOverlay();
        }
        catch (Exception exc) when (exc is InvalidOperationException or UnauthorizedAccessException or System.Runtime.InteropServices.COMException)
        {
            // Keep the native overlay renderer if the host cannot create protected overlay windows.
            _desktopOverlay?.Close();
            _desktopOverlay = null;
            _overlay?.Close();
            _overlay = null;
        }
        try
        {
            _hotkey = new GlobalHotkey(StartAgentControlFromHotkey);
            RegisterSavedStartHotkey();
        }
        catch (IOException)
        {
            _hotkey = null;
        }
        StartWorker();
        if (FirstRun.Needed)
            ShowSetup();
        else if (!_tray.IsAvailable || !Environment.GetCommandLineArgs().Contains("--background", StringComparer.OrdinalIgnoreCase))
            ShowSettings();
        _ = DownloadUpdateAsync();
    }

    private async Task DownloadUpdateAsync()
    {
        try
        {
            _update = await Updates.DownloadAsync();
        }
        catch (Exception exc) when (exc is HttpRequestException or IOException or InvalidOperationException
                                        or OperationCanceledException or JsonException or UnauthorizedAccessException)
        {
            return; // ponytail: offline or GitHub unreachable; the next launch checks again.
        }
        if (_update is not null)
            _window?.ShowUpdate(_update.TargetFullRelease.Version.ToString());
    }

    private void ApplyUpdate()
    {
        if (_update is null || _quitting)
            return;
        Updates.ApplyAfterExit(_update);
        Quit();
    }

    private void ShowSetup()
    {
        if (_quitting)
            return;
        if (_setup is null)
        {
            _ = RequestUserControlAsync();
            _setup = new SetupWindow(_store, ValidateAsync, () => _sessionAvailable && !_enablePending && _state.HasUserControl);
            _setup.Closed += (_, _) =>
            {
                _setup = null;
                _window?.Reload();
            };
        }
        _setup.AppWindow.Show();
        _setup.Activate();
    }

    private void OnRedirected(object? source, AppActivationArguments args) => _dispatcher.TryEnqueue(ShowSettings);

    private void StartWorker()
    {
        if (_worker is not null || _quitting)
            return;
        try
        {
            int generation = ++_workerGeneration;
            bool hostOverlay = _overlay is not null && _desktopOverlay is not null;
            _worker = new WorkerClient(
                state => _dispatcher.TryEnqueue(() => ApplyState(generation, state)),
                hostOverlay,
                hostOverlay ? command => _dispatcher.TryEnqueue(() => _desktopOverlay?.Apply(command)) : null);
            _state = new(0, "user", "starting", null, null);
            UpdateControls();
        }
        catch (Exception exc) when (exc is IOException or System.ComponentModel.Win32Exception or InvalidOperationException)
        {
            _state = WorkerState.Offline;
            UpdateControls();
        }
    }

    private async void ApplyState(int generation, WorkerState state)
    {
        if (_quitting || _recovering || generation != _workerGeneration)
            return;
        if (!ReferenceEquals(state, WorkerState.Offline) || _worker is null)
        {
            if (!ReferenceEquals(state, WorkerState.Offline) && state.Generation < _state.Generation)
                return;
            // Tool labels can change many times during a single tray state.
            bool detailOnly = (_state with { Detail = state.Detail }) == state;
            _state = state;
            if (ReferenceEquals(state, WorkerState.Offline) || state.Phase == "error")
                _desktopOverlay?.ClearAll();
            if (detailOnly)
                _overlay?.Update(state);
            else
                UpdateControls();
            return;
        }

        _recovering = true;
        _desktopOverlay?.ClearAll();
        _state = new(state.Generation, "user", "stopping", null, null);
        UpdateControls();
        WorkerClient worker = _worker;
        try { await worker.DisposeAsync(); }
        catch (Exception exc) when (exc is IOException or InvalidOperationException or System.ComponentModel.Win32Exception) { }
        finally
        {
            if (_worker == worker && worker.ExitConfirmed)
            {
                _worker = null;
                _recovering = false;
                _state = WorkerState.Offline;
                UpdateControls();
            }
        }
    }

    private void UpdateControls()
    {
        _overlay?.Update(_state);
        _tray?.SetState(_state);
        _window?.SetUserControl(_sessionAvailable && !_enablePending && _state.HasUserControl);
        _window?.SetRuntimeState(_state.Label);
    }

    private async Task<SettingsIssue?> ValidateAsync(IReadOnlyDictionary<string, string?> settings)
    {
        if (_worker is null)
            StartWorker();
        if (_worker is null)
            return new("", "The DeskSurf worker is unavailable.");
        return await _worker.ValidateAsync(settings);
    }

    private void ShowSettings()
    {
        if (_quitting)
            return;
        if (_window is null)
        {
            _window = new MainWindow(
                _store,
                ValidateAsync,
                ShowSetup,
                ApplyUpdate,
                ApplyStartHotkey,
                SetHotkeyRecording,
                GetHotkeyStatus);
            if (_update is not null)
                _window.ShowUpdate(_update.TargetFullRelease.Version.ToString());
            _window.AppWindow.Closing += (_, args) =>
            {
                if (_quitting)
                    return;
                args.Cancel = true;
                if (_tray?.IsAvailable == true)
                    _window.AppWindow.Hide();
                else
                    Quit();
            };
        }
        UpdateControls();
        _window.AppWindow.Show();
        _window.Activate();
    }

    private void RegisterSavedStartHotkey()
    {
        if (_hotkey is null)
            return;
        string? savedStart = null;
        string? savedRaycast = null;
        try
        {
            SettingsDraft draft = _store.Load();
            savedStart = draft.Text.GetValueOrDefault(GlobalHotkey.SettingKey);
            savedRaycast = draft.Text.GetValueOrDefault("DESKSURF_RAYCAST_HOTKEY");
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or JsonException or UnauthorizedAccessException)
        {
            // Fall back to environment or default shortcut when saved settings cannot be read.
        }
        string startText = GlobalHotkey.EffectiveStartText(savedStart, Environment.GetEnvironmentVariable(GlobalHotkey.SettingKey));
        string raycastText = GlobalHotkey.EffectiveRaycastText(savedRaycast, Environment.GetEnvironmentVariable("DESKSURF_RAYCAST_HOTKEY"));
        _hotkey.Apply(startText, raycastText, rollbackOnFailure: false);
    }

    private string? ApplyStartHotkey(string? rawStart, string? rawRaycast)
    {
        string startText = GlobalHotkey.EffectiveStartText(rawStart, Environment.GetEnvironmentVariable(GlobalHotkey.SettingKey));
        string raycastText = GlobalHotkey.EffectiveRaycastText(rawRaycast, Environment.GetEnvironmentVariable("DESKSURF_RAYCAST_HOTKEY"));
        if (_hotkey is null)
        {
            HotkeyRegistrationResult check = GlobalHotkey.ValidateConfiguration(startText, raycastText);
            return check.Kind == HotkeyStatusKind.Conflict ? check.Message : "DeskSurf could not register global shortcuts in this session.";
        }
        HotkeyRegistrationResult result = _hotkey.Apply(startText, raycastText, rollbackOnFailure: true);
        return result.Kind == HotkeyStatusKind.Conflict ? result.Message : null;
    }

    private void SetHotkeyRecording(bool recording) => _hotkey?.SetSuspended(recording);

    private (string? ActiveDisplay, string? ConflictMessage) GetHotkeyStatus() =>
        _hotkey is null
            ? (null, "DeskSurf could not register global shortcuts in this session.")
            : (_hotkey.Active?.Display, _hotkey.ConflictMessage);

    // Global shortcut strictly starts agent control; stopping remains double-Esc (or tray click).
    private async void StartAgentControlFromHotkey() => await StartAgentControlAsync();

    private async void Toggle()
    {
        if (_quitting || !_sessionAvailable || _tray?.IsAvailable != true)
            return;
        if (_enablePending || _state.Mode == "agent")
        {
            await RequestUserControlAsync();
            return;
        }
        await StartAgentControlAsync();
    }

    private async Task StartAgentControlAsync()
    {
        if (_quitting || !_sessionAvailable || _tray?.IsAvailable != true)
            return;
        if (_enablePending || _state.Mode == "agent" || _state.Phase is "stopping" or "starting")
            return;
        if (_worker is null)
        {
            StartWorker();
            if (_worker is not null)
                return;
            ShowStatus("The DeskSurf worker is unavailable.");
            return;
        }
        if (ReferenceEquals(_state, WorkerState.Offline))
            return;
        _enablePending = true;
        UpdateControls();
        string? failure = null;
        try
        {
            SettingsIssue? issue = await _worker.SetModeAsync("agent", _store.Load().Resolve());
            failure = issue?.Message;
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or InvalidOperationException or TimeoutException or CryptographicException or FormatException or JsonException or UnauthorizedAccessException)
        {
            failure = "DeskSurf could not start the agent. Check Settings.";
        }
        finally
        {
            _enablePending = false;
            UpdateControls();
            if (failure is not null)
                ShowStatus(failure);
        }
    }

    private async Task RequestUserControlAsync()
    {
        if (_worker is null)
            return;
        try
        {
            await _worker.SetModeAsync("user");
        }
        catch (Exception exc) when (exc is IOException or InvalidOperationException or TimeoutException)
        {
            ShowStatus("DeskSurf lost its worker connection.");
        }
    }

    private async void SetSessionAvailable(bool available)
    {
        _sessionAvailable = available;
        UpdateControls();
        if (!available)
            await RequestUserControlAsync();
    }

    private void ShowStatus(string message)
    {
        ShowSettings();
        _window?.SetRuntimeState(message);
    }

    private async void Quit()
    {
        if (_quitting)
            return;
        _quitting = true;
        _window?.SetUserControl(false);
        _hotkey?.Dispose();
        _hotkey = null;
        _desktopOverlay?.Close();
        _desktopOverlay = null;
        _overlay?.Close();
        _overlay = null;
        _tray?.Dispose();
        _setup?.Close();
        try
        {
            if (_worker is not null)
                await _worker.DisposeAsync();
        }
        catch (Exception exc) when (exc is IOException or InvalidOperationException or System.ComponentModel.Win32Exception) { }
        finally
        {
            _instance.Activated -= OnRedirected;
            _instance.UnregisterKey();
            Exit();
        }
    }
}
