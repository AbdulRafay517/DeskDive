using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text.Json;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Windows.Graphics;

namespace DeskSurf.Windows;

public sealed class MainWindow : Window
{
    private const string ModelKey = "DESKSURF_MODEL";
    private const string BackendKey = "DESKSURF_BACKEND";
    private const string ReasoningKey = "DESKSURF_REASONING";
    private const string SpeedKey = "DESKSURF_SPEED";
    private const string TranscribeKey = "DESKSURF_TRANSCRIBE_MODEL";
    private const string HotkeyKey = "DESKSURF_RAYCAST_HOTKEY";
    private const string StartHotkeyKey = GlobalHotkey.SettingKey;
    private const string OpenAiKey = "OPENAI_API_KEY";
    private const string GeminiKey = "GEMINI_API_KEY";

    private enum SecretAction { Keep, Replace, Clear, UseEnvironment }

    private sealed class SecretEditor(PasswordBox input, TextBlock source)
    {
        internal PasswordBox Input { get; } = input;
        internal TextBlock Source { get; } = source;
        internal Button Options { get; init; } = null!;
        internal string SavedState { get; set; } = string.Empty;
        internal SecretAction Pending { get; set; }
        internal SecretAction Action => Input.Password.Trim().Length > 0 ? SecretAction.Replace : Pending;
    }

    private sealed record Choice(string Label, string Value)
    {
        public override string ToString() => Label;
    }

    private readonly SettingsStore _store;
    private readonly Func<IReadOnlyDictionary<string, string?>, Task<SettingsIssue?>>? _validate;
    private readonly Func<string?, string?, string?>? _applyStartHotkey;
    private readonly Action<bool>? _setHotkeyRecording;
    private readonly Func<(string? ActiveDisplay, string? ConflictMessage)>? _getHotkeyStatus;
    private readonly Dictionary<string, SecretEditor> _secrets = [];
    private readonly Dictionary<string, Control> _fields = [];
    private readonly Dictionary<string, bool> _modelLive = [];
    private readonly InfoBar _notice = new() { IsClosable = true };
    private readonly TextBlock _runtime = new() { TextWrapping = TextWrapping.Wrap };
    private readonly ComboBox _provider = Choices(
        new("Automatic (GPT-6.1 Terra)", ""), new("Google Gemini", "gemini"), new("OpenAI", "openai"));
    private readonly ComboBox _model = new() { IsEditable = true, Width = 280, PlaceholderText = "Select a model" };
    private readonly ComboBox _backend = Choices(new("Automatic", ""), new("Live (voice, streaming)", "live"), new("Standard", "standard"));
    private readonly ComboBox _reasoning = Choices(
        new("Automatic", ""), new("None", "none"), new("Minimal", "minimal"), new("Low", "low"),
        new("Medium", "medium"), new("High", "high"), new("Extra high", "xhigh"), new("Maximum", "max"));
    private readonly ComboBox _speed = Choices(
        new("Automatic (standard)", ""), new("Standard", "standard"), new("Fast (higher price)", "fast"));
    private readonly ComboBox _transcribe = new() { IsEditable = true, Width = 280, PlaceholderText = "Automatic" };
    private readonly TextBox _startHotkey = new() { Width = 172, PlaceholderText = $"Default ({GlobalHotkey.DefaultShortcut})" };
    private readonly ToggleButton _recordStartHotkey = new() { Content = "Record", MinWidth = 72 };
    private readonly Button _startHotkeyOptions = new() { Content = new FontIcon { Glyph = "\uE712", FontSize = 14 } };
    private readonly TextBlock _startHotkeyHint = new();
    private readonly TextBox _hotkey = new() { Width = 280, PlaceholderText = "Default (Win+Alt+Space)" };
    private readonly TextBlock _modelStatus = new();
    private readonly TextBlock _providerHint = new();
    private readonly ProgressRing _modelProgress = new() { Width = 20, Height = 20, IsActive = false };
    private readonly Button _refresh = new();
    private readonly Button _save = new() { Content = "Save" };
    private readonly Button _update = new() { Content = "Restart to update", Visibility = Visibility.Collapsed };
    private readonly TextBlock _version = new() { Text = $"Version {Updates.Version}" };
    private FrameworkElement _modelCard = null!;
    private FrameworkElement _backendCard = null!;
    private CancellationTokenSource? _modelLoad;
    private SettingsDraft _loaded = new();
    private bool _transcribeLoaded;
    private bool _reloading;
    private bool _userControl = true;
    private bool _canSave;
    private bool _saving;

    internal MainWindow(
        SettingsStore store,
        Func<IReadOnlyDictionary<string, string?>, Task<SettingsIssue?>>? validate = null,
        Action? runSetup = null,
        Action? applyUpdate = null,
        Func<string?, string?, string?>? applyStartHotkey = null,
        Action<bool>? setHotkeyRecording = null,
        Func<(string? ActiveDisplay, string? ConflictMessage)>? getHotkeyStatus = null)
    {
        _store = store;
        _validate = validate;
        _applyStartHotkey = applyStartHotkey;
        _setHotkeyRecording = setHotkeyRecording;
        _getHotkeyStatus = getHotkeyStatus;
        Title = "DeskSurf Settings";
        SystemBackdrop = new MicaBackdrop();
        ExtendsContentIntoTitleBar = true;
        AppWindow.TitleBar.PreferredHeightOption = TitleBarHeightOption.Tall;
        // AppWindow sizes are physical pixels; scale the 96-DPI layout size for HiDPI displays.
        double scale = GetDpiForWindow(WinRT.Interop.WindowNative.GetWindowHandle(this)) / 96.0;
        AppWindow.Resize(new SizeInt32((int)(880 * scale), (int)(780 * scale)));

        Grid titleBar = new() { Height = 48, Padding = new Thickness(16, 0, 0, 0) };
        titleBar.Children.Add(new TextBlock
        {
            Text = "DeskSurf",
            VerticalAlignment = VerticalAlignment.Center,
            Style = Resource<Style>("CaptionTextBlockStyle"),
        });
        SetTitleBar(titleBar);

        StackPanel form = new()
        {
            Spacing = 4,
            Padding = new Thickness(36, 8, 36, 36),
            MaxWidth = 1000,
        };
        form.Children.Add(new TextBlock
        {
            Text = "Settings",
            Style = Resource<Style>("TitleTextBlockStyle"),
            Margin = new Thickness(0, 0, 0, 16),
        });
        AutomationProperties.SetLiveSetting(_runtime, AutomationLiveSetting.Polite);
        form.Children.Add(_notice);
        form.Children.Add(Card("\uE7EF", "Agent status", _runtime, null));

        Section(form, "Model");
        form.Children.Add(Card("\uE950", "Provider", _providerHint, _provider));
        _refresh.Content = new FontIcon { Glyph = "\uE72C", FontSize = 14 };
        ToolTipService.SetToolTip(_refresh, "Reload models");
        AutomationProperties.SetName(_refresh, "Reload models");
        StackPanel modelPicker = new() { Orientation = Orientation.Horizontal, Spacing = 8 };
        modelPicker.Children.Add(_modelProgress);
        modelPicker.Children.Add(_model);
        modelPicker.Children.Add(_refresh);
        _modelCard = Card("\uE8F1", "Model", _modelStatus, modelPicker, automationTarget: _model);
        form.Children.Add(_modelCard);
        _backendCard = Card("\uE968", "Connection", Caption("Live streams voice and screen; Standard works with every model."), _backend);
        form.Children.Add(_backendCard);
        form.Children.Add(Card("\uE9D9", "Reasoning", Caption("Higher levels think longer before acting."), _reasoning));
        form.Children.Add(Card("\uEC4A", "Speed", Caption("OpenAI only. Fast mode replies sooner and costs more per token."), _speed));

        Section(form, "Voice and shortcuts");
        form.Children.Add(Card("\uE720", "Transcription model", Caption("Uses your OpenAI key. Leave on Automatic unless you need a specific model."), _transcribe));
        form.Children.Add(BuildStartHotkeyCard());
        form.Children.Add(Card("\uE765", "Raycast hotkey", Caption("Shortcut DeskSurf presses to open Raycast."), _hotkey));

        Section(form, "Connections");
        AddSecret(form, "\uE8D7", GeminiKey, "Gemini API key", "Paste a new key");
        AddSecret(form, "\uE8D7", OpenAiKey, "OpenAI API key", "Paste a new key");
        AddSecret(form, "\uE774", "DESKSURF_BROWSER_MCP_URL", "Browser MCP URL", "Enter a new URL");

        Section(form, "Help and updates");
        Button setup = new() { Content = "Run setup again" };
        setup.Click += (_, _) => runSetup?.Invoke();
        form.Children.Add(Card("\uE897", "Setup guide", Caption("Connect a model and learn the controls again."), setup));
        _update.Click += (_, _) => applyUpdate?.Invoke();
        form.Children.Add(Card("\uE946", "DeskSurf", _version, _update));

        _save.Style = Resource<Style>("AccentButtonStyle");
        _save.MinWidth = 120;
        StackPanel footer = new()
        {
            Orientation = Orientation.Horizontal,
            HorizontalAlignment = HorizontalAlignment.Right,
            Spacing = 12,
            Margin = new Thickness(0, 24, 0, 0),
        };
        footer.Children.Add(new TextBlock
        {
            Text = "Changes apply to the next agent session.",
            VerticalAlignment = VerticalAlignment.Center,
            Foreground = Resource<Brush>("TextFillColorSecondaryBrush"),
        });
        footer.Children.Add(_save);
        form.Children.Add(footer);

        _fields[ModelKey] = _model;
        _fields[BackendKey] = _backend;
        _fields[ReasoningKey] = _reasoning;
        _fields[SpeedKey] = _speed;
        _fields[TranscribeKey] = _transcribe;
        _fields[StartHotkeyKey] = _startHotkey;
        _fields[HotkeyKey] = _hotkey;

        _provider.SelectionChanged += (_, _) =>
        {
            if (!_reloading)
                ApplyProvider();
        };
        _model.SelectionChanged += (_, _) => MatchBackendToModel();
        _refresh.Click += (_, _) => LoadModels();
        _transcribe.DropDownOpened += (_, _) => LoadTranscribeModels();
        _save.Click += SaveAsync;
        Closed += (_, _) => StopRecordingStartHotkey();

        Grid root = new();
        root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        root.RowDefinitions.Add(new RowDefinition { Height = new GridLength(1, GridUnitType.Star) });
        ScrollViewer scroll = new() { Content = form, VerticalScrollBarVisibility = ScrollBarVisibility.Auto };
        Grid.SetRow(scroll, 1);
        root.Children.Add(titleBar);
        root.Children.Add(scroll);
        Content = root;
        Reload();
    }

    private static T Resource<T>(string key) => (T)Application.Current.Resources[key];

    private static ComboBox Choices(params Choice[] choices)
    {
        ComboBox box = new() { Width = 280 };
        foreach (Choice choice in choices)
            box.Items.Add(choice);
        return box;
    }

    private static string SelectedValue(ComboBox box) => (box.SelectedItem as Choice)?.Value ?? string.Empty;

    private static void Select(ComboBox box, string? value)
    {
        string wanted = (value ?? string.Empty).Trim().ToLowerInvariant();
        box.SelectedItem = box.Items.OfType<Choice>().FirstOrDefault(choice => choice.Value == wanted) ?? box.Items[0];
    }

    private static TextBlock Caption(string text) => new() { Text = text };

    private static void Section(StackPanel form, string title) =>
        form.Children.Add(new TextBlock
        {
            Text = title,
            Style = Resource<Style>("BodyStrongTextBlockStyle"),
            Margin = new Thickness(1, 24, 0, 6),
        });

    // Windows 11 Settings-style row: icon, title and description on the left, control on the right.
    private static Border Card(string glyph, string title, TextBlock description, FrameworkElement? control, Control? automationTarget = null)
    {
        Grid grid = new() { ColumnSpacing = 16 };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.Children.Add(new FontIcon { Glyph = glyph, FontSize = 20, VerticalAlignment = VerticalAlignment.Center });

        description.TextWrapping = TextWrapping.Wrap;
        description.Style = Resource<Style>("CaptionTextBlockStyle");
        description.Foreground = Resource<Brush>("TextFillColorSecondaryBrush");
        StackPanel text = new() { VerticalAlignment = VerticalAlignment.Center };
        text.Children.Add(new TextBlock { Text = title, TextWrapping = TextWrapping.Wrap });
        text.Children.Add(description);
        Grid.SetColumn(text, 1);
        grid.Children.Add(text);

        if (control is not null)
        {
            control.VerticalAlignment = VerticalAlignment.Center;
            AutomationProperties.SetName(automationTarget ?? control, title);
            Grid.SetColumn(control, 2);
            grid.Children.Add(control);
        }

        return new Border
        {
            Background = Resource<Brush>("CardBackgroundFillColorDefaultBrush"),
            BorderBrush = Resource<Brush>("CardStrokeColorDefaultBrush"),
            BorderThickness = new Thickness(1),
            CornerRadius = new CornerRadius(8),
            Padding = new Thickness(16, 12, 16, 12),
            MinHeight = 68,
            Child = grid,
        };
    }

    private void AddSecret(StackPanel form, string glyph, string key, string label, string placeholder)
    {
        PasswordBox input = new() { Width = 240, PlaceholderText = placeholder };
        AutomationProperties.SetName(input, $"New {label}");
        Button options = new() { Content = new FontIcon { Glyph = "\uE712", FontSize = 14 } };
        ToolTipService.SetToolTip(options, "More options");
        AutomationProperties.SetName(options, $"{label} options");
        SecretEditor editor = new(input, new TextBlock()) { Options = options };

        MenuFlyout menu = new();
        foreach ((string text, SecretAction action) in new[]
                 {
                     ("Keep saved value", SecretAction.Keep),
                     ("Remove and ignore environment", SecretAction.Clear),
                     ("Use environment variable", SecretAction.UseEnvironment),
                 })
        {
            MenuFlyoutItem item = new() { Text = text };
            item.Click += (_, _) =>
            {
                input.Password = string.Empty;
                editor.Pending = action;
                ShowSecretState(editor);
            };
            menu.Items.Add(item);
        }
        options.Flyout = menu;
        input.PasswordChanged += (_, _) => ShowSecretState(editor);
        input.LostFocus += (_, _) =>
        {
            if (key == (SelectedValue(_provider) == "openai" ? OpenAiKey : GeminiKey) && SelectedValue(_provider).Length > 0)
                LoadModels();
            if (key == OpenAiKey)
                _transcribeLoaded = false;
        };

        StackPanel controls = new() { Orientation = Orientation.Horizontal, Spacing = 8 };
        controls.Children.Add(input);
        controls.Children.Add(options);
        _secrets.Add(key, editor);
        _fields[key] = input;
        form.Children.Add(Card(glyph, label, editor.Source, controls, automationTarget: input));
    }

    private static void ShowSecretState(SecretEditor editor) =>
        editor.Source.Text = editor.Action switch
        {
            SecretAction.Replace => "Will be replaced when you save",
            SecretAction.Clear => "Will be removed when you save",
            SecretAction.UseEnvironment => "Will use the environment variable when you save",
            _ => editor.SavedState,
        };

    internal void SetRuntimeState(string state) => _runtime.Text = state;

    internal void SetUserControl(bool userControl)
    {
        _userControl = userControl;
        if (!userControl)
        {
            foreach (SecretEditor editor in _secrets.Values)
            {
                editor.Input.Password = string.Empty;
                editor.Pending = SecretAction.Keep;
                ShowSecretState(editor);
            }
        }
        UpdateEditorAvailability();
    }

    internal void ShowUpdate(string version)
    {
        _version.Text = $"Version {Updates.Version}. Version {version} is ready to install.";
        _update.Visibility = Visibility.Visible;
    }

    internal void Reload()
    {
        _reloading = true;
        try
        {
            _loaded = _store.Load();
            _canSave = true;
            string Saved(string key) => _loaded.Text.GetValueOrDefault(key) ?? string.Empty;

            string model = Saved(ModelKey);
            _model.Text = model;
            Select(_provider, model.Length == 0 ? "" : model.StartsWith("gpt-", StringComparison.Ordinal) ? "openai" : "gemini");
            Select(_backend, Saved(BackendKey));
            Select(_reasoning, Saved(ReasoningKey));
            Select(_speed, Saved(SpeedKey));
            _transcribe.Text = Saved(TranscribeKey);
            _startHotkey.Text = Saved(StartHotkeyKey);
            _hotkey.Text = Saved(HotkeyKey);
            ShowEnvironmentDefault(_provider, ModelKey);
            ShowEnvironmentDefault(_backend, BackendKey);
            ShowEnvironmentDefault(_reasoning, ReasoningKey);
            ShowEnvironmentDefault(_speed, SpeedKey);
            if (Environment.GetEnvironmentVariable(TranscribeKey) is { Length: > 0 } transcribe)
                _transcribe.PlaceholderText = $"Environment: {transcribe}";
            if (Environment.GetEnvironmentVariable(StartHotkeyKey) is { Length: > 0 } startHotkeyEnv)
                _startHotkey.PlaceholderText = $"Environment: {startHotkeyEnv}";
            else
                _startHotkey.PlaceholderText = $"Default ({GlobalHotkey.DefaultShortcut})";
            if (Environment.GetEnvironmentVariable(HotkeyKey) is { Length: > 0 } hotkey)
                _hotkey.PlaceholderText = $"Environment: {hotkey}";
            UpdateStartHotkeyHint(surfaceConflict: true);

            foreach ((string key, SecretEditor editor) in _secrets)
            {
                editor.Input.Password = string.Empty;
                editor.Pending = SecretAction.Keep;
                editor.SavedState = _loaded.Protected.TryGetValue(key, out string? value)
                    ? value is null ? "Removed" : "Saved securely in DeskSurf"
                    : string.IsNullOrWhiteSpace(Environment.GetEnvironmentVariable(key))
                        ? "Not set" : "Using the environment variable";
                ShowSecretState(editor);
            }
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or JsonException or UnauthorizedAccessException)
        {
            _canSave = false;
            ShowNotice("DeskSurf could not read its saved settings.", InfoBarSeverity.Error);
        }
        finally
        {
            _reloading = false;
        }
        ApplyProvider();
        UpdateEditorAvailability();
    }

    private static void ShowEnvironmentDefault(ComboBox box, string key)
    {
        if (Environment.GetEnvironmentVariable(key) is not { Length: > 0 } inherited || box.Items[0] is not Choice automatic)
            return;
        bool selected = box.SelectedIndex == 0;
        box.Items[0] = automatic with { Label = $"Automatic (environment: {inherited})" };
        if (selected)
            box.SelectedIndex = 0;
    }

    private void ApplyProvider()
    {
        string provider = SelectedValue(_provider);
        _providerHint.Text = provider switch
        {
            "gemini" => "Uses your Gemini API key. Choose a model below.",
            "openai" => "Uses your OpenAI API key. Choose a model below.",
            _ => "Automatic uses GPT-6.1 Terra with your OpenAI key.",
        };
        _modelCard.Visibility = provider.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        _backendCard.Visibility = provider == "gemini" ? Visibility.Visible : Visibility.Collapsed;
        if (provider.Length == 0)
        {
            _modelLoad?.Cancel();
            _modelProgress.IsActive = false;
            return;
        }
        string current = _model.Text.Trim();
        if (current.Length > 0 && current.StartsWith("gpt-", StringComparison.Ordinal) != (provider == "openai"))
            _model.Text = string.Empty;
        LoadModels();
    }

    private string? CurrentSecret(string key)
    {
        SecretEditor editor = _secrets[key];
        return editor.Action switch
        {
            SecretAction.Replace => editor.Input.Password.Trim(),
            SecretAction.Clear => null,
            SecretAction.Keep when _loaded.Protected.ContainsKey(key) => _loaded.Resolve().GetValueOrDefault(key),
            _ => Environment.GetEnvironmentVariable(key),
        };
    }

    private async void LoadModels()
    {
        string provider = SelectedValue(_provider);
        if (provider.Length == 0)
            return;
        _modelLoad?.Cancel();
        CancellationTokenSource cancel = new();
        _modelLoad = cancel;
        bool openai = provider == "openai";
        string providerName = openai ? "OpenAI" : "Gemini";
        string current = _model.Text.Trim();
        _model.Items.Clear();
        _modelLive.Clear();
        _model.Text = current;

        string? key;
        try
        {
            key = CurrentSecret(openai ? OpenAiKey : GeminiKey);
        }
        catch (Exception exc) when (exc is CryptographicException or FormatException)
        {
            key = null;
        }
        if (string.IsNullOrWhiteSpace(key))
        {
            _modelProgress.IsActive = false;
            _modelStatus.Text = $"Add your {providerName} API key under Connections to see available models.";
            return;
        }

        _modelStatus.Text = $"Loading {providerName} models…";
        _modelProgress.IsActive = true;
        _refresh.IsEnabled = false;
        try
        {
            (IReadOnlyList<ModelOption> models, bool isChecked) = await ModelCatalog.LoadAsync(provider, key.Trim(), cancel.Token);
            if (cancel.IsCancellationRequested)
                return;
            foreach (ModelOption option in models)
            {
                _model.Items.Add(option.Id);
                _modelLive[option.Id] = option.Live;
            }
            string preferred = current.Length > 0 ? current : openai ? "gpt-6.1-terra" : "gemini-4-live";
            if (_modelLive.ContainsKey(preferred))
                _model.SelectedItem = preferred;
            else
                _model.Text = current;
            _modelStatus.Text = models.Count == 0
                ? $"No compatible models were found for this {providerName} key. You can type a model name."
                : isChecked
                    ? $"{models.Count} models that DeskSurf can use with your {providerName} key."
                    : $"{models.Count} models with your {providerName} key. Couldn't check which ones DeskSurf can use.";
        }
        catch (OperationCanceledException) when (cancel.IsCancellationRequested)
        {
            // A newer load replaced this one.
        }
        catch (UnauthorizedAccessException)
        {
            _modelStatus.Text = $"{providerName} rejected this API key. Check it under Connections.";
        }
        catch (Exception exc) when (exc is HttpRequestException or OperationCanceledException or JsonException or KeyNotFoundException or InvalidOperationException)
        {
            _modelStatus.Text = $"Couldn't load {providerName} models. Check your connection, or type a model name.";
        }
        finally
        {
            if (_modelLoad == cancel)
            {
                _modelProgress.IsActive = false;
                _refresh.IsEnabled = _canSave && !_saving;
            }
        }
    }

    // Python's automatic backend picks Live for Gemini models; switch to Standard for models without Live support.
    private void MatchBackendToModel()
    {
        if (SelectedValue(_provider) == "gemini" && SelectedValue(_backend).Length == 0 &&
            _model.SelectedItem is string id && _modelLive.TryGetValue(id, out bool live) && !live)
            Select(_backend, "standard");
    }

    private async void LoadTranscribeModels()
    {
        if (_transcribeLoaded)
            return;
        _transcribeLoaded = true;
        try
        {
            if (CurrentSecret(OpenAiKey) is not { Length: > 0 } key)
                return;
            string current = _transcribe.Text;
            IReadOnlyList<string> models = await ModelCatalog.LoadOpenAiTranscribeAsync(key.Trim(), CancellationToken.None);
            _transcribe.Items.Clear();
            foreach (string id in models)
                _transcribe.Items.Add(id);
            _transcribe.Text = current;
        }
        catch (Exception exc) when (exc is HttpRequestException or OperationCanceledException or JsonException or KeyNotFoundException
                                        or InvalidOperationException or UnauthorizedAccessException or CryptographicException or FormatException)
        {
            _transcribeLoaded = false; // ponytail: silent; the box still accepts a typed model name.
        }
    }

    private void UpdateEditorAvailability()
    {
        bool editable = _canSave && !_saving;
        _save.IsEnabled = editable;
        _provider.IsEnabled = editable;
        _refresh.IsEnabled = editable && !_modelProgress.IsActive;
        _recordStartHotkey.IsEnabled = editable;
        _startHotkeyOptions.IsEnabled = editable;
        foreach (Control field in _fields.Values)
            field.IsEnabled = editable;
        foreach (SecretEditor editor in _secrets.Values)
        {
            editor.Input.IsEnabled = editable && _userControl;
            editor.Options.IsEnabled = editable && _userControl;
        }
    }

    private void ShowNotice(string message, InfoBarSeverity severity)
    {
        _notice.Message = message;
        _notice.Severity = severity;
        _notice.IsOpen = true;
    }

    private static void SetOrRemove(SettingsDraft draft, string key, string value)
    {
        if (value.Trim().Length == 0)
            draft.Text.Remove(key);
        else
            draft.Text[key] = value.Trim();
    }

    private static string? ModelError(string provider, string model) => provider switch
    {
        "" => null,
        _ when model.Length == 0 => "Choose a model, or set the provider to Automatic.",
        "openai" when !model.StartsWith("gpt-", StringComparison.Ordinal) => "OpenAI models must start with gpt-.",
        "gemini" when model.StartsWith("gpt-", StringComparison.Ordinal) => "Choose a Gemini model, or switch the provider to OpenAI.",
        _ => null,
    };

    private async void SaveAsync(object sender, RoutedEventArgs args)
    {
        _saving = true;
        UpdateEditorAvailability();
        Control? focusOnError = null;
        try
        {
            string provider = SelectedValue(_provider);
            string model = provider.Length == 0 ? string.Empty : _model.Text.Trim();
            if (ModelError(provider, model) is { } modelError)
            {
                ShowNotice(modelError, InfoBarSeverity.Error);
                focusOnError = _model;
                return;
            }

            SettingsDraft draft = _loaded.Copy();
            SetOrRemove(draft, ModelKey, model);
            SetOrRemove(draft, BackendKey, provider == "gemini" ? SelectedValue(_backend) : string.Empty);
            SetOrRemove(draft, ReasoningKey, SelectedValue(_reasoning));
            SetOrRemove(draft, SpeedKey, SelectedValue(_speed));
            SetOrRemove(draft, TranscribeKey, _transcribe.Text);
            SetOrRemove(draft, HotkeyKey, _hotkey.Text);

            StopRecordingStartHotkey();
            string rawStartInput = _startHotkey.Text.Trim();
            string effectiveStart = GlobalHotkey.EffectiveStartText(
                rawStartInput.Length > 0 ? rawStartInput : null,
                Environment.GetEnvironmentVariable(StartHotkeyKey));
            string effectiveRaycast = GlobalHotkey.EffectiveRaycastText(
                _hotkey.Text.Trim().Length > 0 ? _hotkey.Text.Trim() : null,
                Environment.GetEnvironmentVariable(HotkeyKey));
            HotkeyRegistrationResult hotkeyCheck = GlobalHotkey.ValidateConfiguration(effectiveStart, effectiveRaycast);
            if (hotkeyCheck.Kind == HotkeyStatusKind.Conflict)
            {
                ShowNotice(hotkeyCheck.Message ?? "Enter a valid shortcut.", InfoBarSeverity.Error);
                focusOnError = _startHotkey;
                return;
            }
            string normalizedStart = rawStartInput.Length == 0
                ? string.Empty
                : hotkeyCheck.Kind == HotkeyStatusKind.Disabled
                    ? GlobalHotkey.DisabledValue
                    : hotkeyCheck.Spec!.Display;
            SetOrRemove(draft, StartHotkeyKey, normalizedStart);

            bool editsSecret = _secrets.Values.Any(editor => editor.Action != SecretAction.Keep);
            if (editsSecret && !_userControl)
                return;

            foreach ((string key, SecretEditor editor) in _secrets)
            {
                switch (editor.Action)
                {
                    case SecretAction.Replace:
                        draft.SetSecret(key, editor.Input.Password.Trim());
                        break;
                    case SecretAction.Clear:
                        draft.Protected[key] = null;
                        break;
                    case SecretAction.UseEnvironment:
                        draft.Protected.Remove(key);
                        break;
                }
            }

            if (_validate is not null)
            {
                SettingsIssue? issue = await _validate(draft.Resolve());
                if (issue is not null)
                {
                    focusOnError = _fields.GetValueOrDefault(issue.Field);
                    ShowNotice(issue.Message, InfoBarSeverity.Error);
                    return;
                }
            }
            if (editsSecret && !_userControl)
                return;

            if (_applyStartHotkey is not null)
            {
                string? hotkeyError = _applyStartHotkey(
                    draft.Text.GetValueOrDefault(StartHotkeyKey),
                    draft.Text.GetValueOrDefault(HotkeyKey));
                if (hotkeyError is not null)
                {
                    focusOnError = _startHotkey;
                    ShowNotice(hotkeyError, InfoBarSeverity.Error);
                    UpdateStartHotkeyHint(surfaceConflict: false);
                    return;
                }
            }

            _store.Save(draft);
            Reload();
            ShowNotice("Settings saved. Shortcut changes apply now; other changes apply to the next agent session.", InfoBarSeverity.Success);
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or UnauthorizedAccessException or CryptographicException or FormatException or TimeoutException or InvalidOperationException)
        {
            ShowNotice("DeskSurf could not save these settings. The previous settings are still in use.", InfoBarSeverity.Error);
        }
        finally
        {
            _saving = false;
            UpdateEditorAvailability();
            focusOnError?.Focus(FocusState.Programmatic);
        }
    }

    private Border BuildStartHotkeyCard()
    {
        ToolTipService.SetToolTip(_recordStartHotkey, "Click, then press a key combination");
        AutomationProperties.SetName(_recordStartHotkey, "Record start agent shortcut");
        ToolTipService.SetToolTip(_startHotkeyOptions, "More options");
        AutomationProperties.SetName(_startHotkeyOptions, "Start agent shortcut options");

        MenuFlyout menu = new();
        MenuFlyoutItem resetItem = new() { Text = $"Reset to default ({GlobalHotkey.DefaultShortcut})" };
        resetItem.Click += (_, _) =>
        {
            StopRecordingStartHotkey();
            _startHotkey.Text = string.Empty;
        };
        MenuFlyoutItem disableItem = new() { Text = "Disable shortcut" };
        disableItem.Click += (_, _) =>
        {
            StopRecordingStartHotkey();
            _startHotkey.Text = GlobalHotkey.DisabledValue;
        };
        menu.Items.Add(resetItem);
        menu.Items.Add(disableItem);
        _startHotkeyOptions.Flyout = menu;

        _recordStartHotkey.Checked += (_, _) =>
        {
            _setHotkeyRecording?.Invoke(true);
            _recordStartHotkey.Content = "Press keys…";
            _startHotkey.Focus(FocusState.Programmatic);
        };
        _recordStartHotkey.Unchecked += (_, _) =>
        {
            _recordStartHotkey.Content = "Record";
            _setHotkeyRecording?.Invoke(false);
        };
        _startHotkey.PreviewKeyDown += OnStartHotkeyPreviewKeyDown;
        _startHotkey.LostFocus += (_, _) =>
        {
            if (_recordStartHotkey.IsChecked == true && _recordStartHotkey.FocusState == FocusState.Unfocused)
                StopRecordingStartHotkey();
        };

        StackPanel controls = new() { Orientation = Orientation.Horizontal, Spacing = 8 };
        controls.Children.Add(_startHotkey);
        controls.Children.Add(_recordStartHotkey);
        controls.Children.Add(_startHotkeyOptions);
        return Card("\uE765", "Start agent shortcut", _startHotkeyHint, controls, automationTarget: _startHotkey);
    }

    private void StopRecordingStartHotkey()
    {
        if (_recordStartHotkey.IsChecked == true)
            _recordStartHotkey.IsChecked = false;
    }

    private void OnStartHotkeyPreviewKeyDown(object sender, KeyRoutedEventArgs args)
    {
        if (_recordStartHotkey.IsChecked != true)
            return;
        args.Handled = true;
        uint vk = (uint)args.Key;
        if (vk == 0x1B) // Esc cancels recording
        {
            StopRecordingStartHotkey();
            return;
        }
        bool ctrl = (GetAsyncKeyState(0x11) & 0x8000) != 0;
        bool alt = (GetAsyncKeyState(0x12) & 0x8000) != 0;
        bool shift = (GetAsyncKeyState(0x10) & 0x8000) != 0;
        bool win = (GetAsyncKeyState(0x5B) & 0x8000) != 0 || (GetAsyncKeyState(0x5C) & 0x8000) != 0;
        if (vk is 0x10 or 0x11 or 0x12 or 0x5B or 0x5C or 0xA0 or 0xA1 or 0xA2 or 0xA3 or 0xA4 or 0xA5)
            return; // Wait for the non-modifier key.

        if (GlobalHotkey.TryFromVirtualKey(vk, ctrl, alt, shift, win, out HotkeySpec? spec, out string? error) && spec is not null)
        {
            _startHotkey.Text = spec.Display;
            StopRecordingStartHotkey();
            _notice.IsOpen = false;
        }
        else if (error is not null)
        {
            ShowNotice(error, InfoBarSeverity.Warning);
        }
    }

    private void UpdateStartHotkeyHint(bool surfaceConflict)
    {
        if (_getHotkeyStatus is not null)
        {
            (string? active, string? conflict) = _getHotkeyStatus();
            if (!string.IsNullOrWhiteSpace(conflict))
            {
                _startHotkeyHint.Text = $"{conflict} Press Esc twice to stop.";
                if (surfaceConflict)
                    ShowNotice(conflict, InfoBarSeverity.Warning);
                return;
            }
            if (!string.IsNullOrWhiteSpace(active))
            {
                _startHotkeyHint.Text = $"Press {active} from anywhere to start agent control. Press Esc twice to stop.";
                return;
            }
            _startHotkeyHint.Text = "Global start shortcut is disabled. Click the tray icon to start, or set a shortcut here.";
            return;
        }
        _startHotkeyHint.Text = "Global shortcut to start agent control from anywhere. Press Esc twice to stop.";
    }

    [DllImport("user32.dll")] private static extern uint GetDpiForWindow(nint window);
    [DllImport("user32.dll")] private static extern short GetAsyncKeyState(int vk);
}
