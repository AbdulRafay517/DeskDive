using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text.Json;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using Windows.Graphics;

namespace DeskSurf.Windows;

internal static class FirstRun
{
    private static readonly string Folder =
        System.IO.Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "DeskSurf");
    private static readonly string Marker = System.IO.Path.Combine(Folder, "setup-complete");

    // Settings saved by a build from before the setup guide count as set up.
    internal static bool Needed => !File.Exists(Marker) && !File.Exists(System.IO.Path.Combine(Folder, "settings.json"));

    internal static void Complete()
    {
        Directory.CreateDirectory(Folder);
        File.WriteAllText(Marker, Updates.Version);
    }
}

public sealed class SetupWindow : Window
{
    private const string ModelKey = "DESKSURF_MODEL";
    private const string BackendKey = "DESKSURF_BACKEND";
    private const string PreferredGemini = "gemini-4-live";

    private static readonly string[] Titles =
        ["Welcome to DeskSurf", "Connect a model", "Before you start", "How to use DeskSurf"];

    private readonly SettingsStore _store;
    private readonly Func<IReadOnlyDictionary<string, string?>, Task<SettingsIssue?>> _validate;
    private readonly Func<bool> _userControl;
    private readonly TextBlock _progress = new();
    private readonly TextBlock _title = new();
    private readonly ScrollViewer _page = new() { VerticalScrollBarVisibility = ScrollBarVisibility.Auto };
    private readonly InfoBar _notice = new() { IsClosable = true };
    private readonly Button _back = new() { Content = "Back", MinWidth = 96 };
    private readonly Button _next = new() { Content = "Next", MinWidth = 120 };
    private readonly Button _skip = new() { Content = "Skip setup" };
    private readonly RadioButtons _provider = new();
    private readonly PasswordBox _key = new() { PlaceholderText = "Paste your API key", MaxWidth = 420, HorizontalAlignment = HorizontalAlignment.Left };
    private readonly HyperlinkButton _keyLink = new() { Padding = new Thickness(0) };
    private readonly TextBlock _keyHint = new() { TextWrapping = TextWrapping.Wrap };
    private readonly ProgressRing _checking = new() { Width = 20, Height = 20, IsActive = false };
    private readonly CheckBox _startup = new() { Content = "Start DeskSurf when I sign in to Windows" };
    private readonly StackPanel[] _pages;
    private int _step;

    internal SetupWindow(
        SettingsStore store,
        Func<IReadOnlyDictionary<string, string?>, Task<SettingsIssue?>> validate,
        Func<bool> userControl)
    {
        _store = store;
        _validate = validate;
        _userControl = userControl;
        Title = "DeskSurf Setup";
        SystemBackdrop = new MicaBackdrop();
        ExtendsContentIntoTitleBar = true;
        AppWindow.TitleBar.PreferredHeightOption = TitleBarHeightOption.Tall;
        double scale = GetDpiForWindow(WinRT.Interop.WindowNative.GetWindowHandle(this)) / 96.0;
        AppWindow.Resize(new SizeInt32((int)(760 * scale), (int)(680 * scale)));

        Grid titleBar = new() { Height = 48, Padding = new Thickness(16, 0, 0, 0) };
        titleBar.Children.Add(new TextBlock
        {
            Text = "DeskSurf Setup",
            VerticalAlignment = VerticalAlignment.Center,
            Style = Resource<Style>("CaptionTextBlockStyle"),
        });
        SetTitleBar(titleBar);

        _pages = [WelcomePage(), ConnectPage(), PreparePage(), GuidePage()];

        _progress.Style = Resource<Style>("CaptionTextBlockStyle");
        _progress.Foreground = Resource<Brush>("TextFillColorSecondaryBrush");
        _title.Style = Resource<Style>("TitleTextBlockStyle");
        StackPanel header = new() { Padding = new Thickness(36, 8, 36, 8), Spacing = 4 };
        header.Children.Add(_progress);
        header.Children.Add(_title);
        header.Children.Add(_notice);

        _next.Style = Resource<Style>("AccentButtonStyle");
        Grid footer = new() { Padding = new Thickness(36, 16, 36, 24), ColumnSpacing = 12 };
        footer.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        footer.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        footer.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        footer.Children.Add(_skip);
        Grid.SetColumn(_back, 1);
        footer.Children.Add(_back);
        Grid.SetColumn(_next, 2);
        footer.Children.Add(_next);

        Grid root = new();
        root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        root.RowDefinitions.Add(new RowDefinition { Height = new GridLength(1, GridUnitType.Star) });
        root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        root.Children.Add(titleBar);
        Grid.SetRow(header, 1);
        root.Children.Add(header);
        Grid.SetRow(_page, 2);
        root.Children.Add(_page);
        Grid.SetRow(footer, 3);
        root.Children.Add(footer);
        Content = root;

        _back.Click += (_, _) => ShowStep(_step - 1);
        _next.Click += OnNext;
        _skip.Click += (_, _) => Finish(applyStartup: false);
        ShowStep(0);
    }

    private static T Resource<T>(string key) => (T)Application.Current.Resources[key];

    private static TextBlock Paragraph(string text) =>
        new() { Text = text, TextWrapping = TextWrapping.Wrap, Margin = new Thickness(0, 0, 0, 4) };

    private static TextBlock Heading(string text) =>
        new() { Text = text, Style = Resource<Style>("BodyStrongTextBlockStyle"), Margin = new Thickness(0, 12, 0, 2) };

    private static StackPanel Page() => new() { Spacing = 6, Padding = new Thickness(36, 4, 36, 16), MaxWidth = 760 };

    // One row of the guide: an icon or coloured dot on the left, a short title and its explanation on the right.
    private static Grid Row(UIElement mark, string title, string text)
    {
        Grid grid = new() { ColumnSpacing = 14, Margin = new Thickness(0, 6, 0, 6) };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(28) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        grid.Children.Add(mark);
        StackPanel body = new();
        body.Children.Add(new TextBlock { Text = title, Style = Resource<Style>("BodyStrongTextBlockStyle"), TextWrapping = TextWrapping.Wrap });
        body.Children.Add(new TextBlock
        {
            Text = text,
            TextWrapping = TextWrapping.Wrap,
            Foreground = Resource<Brush>("TextFillColorSecondaryBrush"),
        });
        Grid.SetColumn(body, 1);
        grid.Children.Add(body);
        return grid;
    }

    private static FontIcon Glyph(string glyph) =>
        new() { Glyph = glyph, FontSize = 20, VerticalAlignment = VerticalAlignment.Top, Margin = new Thickness(0, 2, 0, 0) };

    private static Ellipse Dot(uint rgb) => new()
    {
        Width = 14,
        Height = 14,
        VerticalAlignment = VerticalAlignment.Top,
        Margin = new Thickness(0, 4, 0, 0),
        Fill = new SolidColorBrush(global::Windows.UI.Color.FromArgb(255, (byte)(rgb >> 16), (byte)(rgb >> 8), (byte)rgb)),
    };

    private static StackPanel WelcomePage()
    {
        StackPanel page = Page();
        page.Children.Add(Paragraph(
            "DeskSurf is a voice assistant for your Windows desktop. Tell it what you want done, and it watches " +
            "your screen and uses the mouse and keyboard to do it, while you watch."));
        page.Children.Add(Row(Glyph("\uE720"), "Talk to it", "Say what you need, like \"open my downloads and find last week's invoice\"."));
        page.Children.Add(Row(Glyph("\uE7B3"), "Watch it work", "DeskSurf answers by writing on your screen and points at what it is doing."));
        page.Children.Add(Row(Glyph("\uE8D7"), "Stay in charge",
            "Move the mouse or press a key and DeskSurf pauses. It asks before it sends, buys or deletes anything."));
        page.Children.Add(Heading("What you need"));
        page.Children.Add(Paragraph("• An OpenAI or Google Gemini API key. Usage is billed by that provider to your account."));
        page.Children.Add(Paragraph("• A microphone."));
        page.Children.Add(Paragraph("Setup takes about two minutes."));
        return page;
    }

    private StackPanel ConnectPage()
    {
        StackPanel page = Page();
        page.Children.Add(Paragraph(
            "DeskSurf needs an AI model to understand what you say and see. Choose a provider and paste your API key. " +
            "The key is encrypted with your Windows account and stays on this PC."));
        _provider.Header = "Provider";
        _provider.Items.Add("OpenAI (recommended)");
        _provider.Items.Add("Google Gemini");
        _provider.SelectionChanged += (_, _) => ShowProvider();
        page.Children.Add(_provider);

        page.Children.Add(Heading("API key"));
        StackPanel keyRow = new() { Orientation = Orientation.Horizontal, Spacing = 8 };
        _key.Width = 420;
        keyRow.Children.Add(_key);
        keyRow.Children.Add(_checking);
        page.Children.Add(keyRow);
        _keyHint.Foreground = Resource<Brush>("TextFillColorSecondaryBrush");
        page.Children.Add(_keyHint);
        page.Children.Add(_keyLink);
        page.Children.Add(Paragraph("You can change the model, reasoning level and other options later in Settings."));
        return page;
    }

    private StackPanel PreparePage()
    {
        StackPanel page = Page();
        page.Children.Add(Heading("Microphone"));
        page.Children.Add(Paragraph(
            "DeskSurf listens through your default microphone. If Windows blocks it, turn on " +
            "\"Let desktop apps access your microphone\" in Privacy settings."));
        HyperlinkButton microphone = new() { Content = "Open microphone privacy settings", Padding = new Thickness(0) };
        microphone.Click += async (_, _) => await global::Windows.System.Launcher.LaunchUriAsync(new Uri("ms-settings:privacy-microphone"));
        page.Children.Add(microphone);

        page.Children.Add(Heading("Optional extras"));
        page.Children.Add(Paragraph(
            "• Everything finds files instantly. Install it and its command-line tool with: " +
            "winget install voidtools.Everything voidtools.Everything.Cli"));
        page.Children.Add(Paragraph("• Raycast for Windows, if you have it, lets DeskSurf open apps and commands faster."));
        page.Children.Add(Paragraph("DeskSurf works without both, just a little slower."));

        page.Children.Add(Heading("Startup"));
        page.Children.Add(Paragraph("DeskSurf lives in the notification area. Start it with Windows so it is always one click away."));
        try
        {
            _startup.IsChecked = TrayIcon.RunsAtSignIn();
        }
        catch (Exception exc) when (exc is IOException or UnauthorizedAccessException or System.Security.SecurityException)
        {
            _startup.IsEnabled = false;
        }
        page.Children.Add(_startup);
        return page;
    }

    private static StackPanel GuidePage()
    {
        StackPanel page = Page();
        page.Children.Add(Paragraph(
            "DeskSurf's icon sits in the notification area next to the clock. Its dot shows who has control:"));
        WorkerState user = new(1, "user", "stopped", null, null);
        WorkerState agent = new(1, "agent", "running", null, null);
        WorkerState switching = new(1, "user", "starting", null, null);
        page.Children.Add(Row(Dot(TrayIcon.Color(user)), "Blue: you have control", "DeskSurf is idle and not listening."));
        page.Children.Add(Row(Dot(TrayIcon.Color(agent)), "Red: DeskSurf has control", "It is listening and can use your mouse and keyboard."));
        page.Children.Add(Row(Dot(TrayIcon.Color(switching)), "Yellow: switching", "DeskSurf is starting up or handing control back."));

        page.Children.Add(Heading("Everyday use"));
        page.Children.Add(Row(Glyph("\uE8B0"), "Start agent control",
            $"Press {GlobalHotkey.DefaultShortcut} from anywhere (configurable in Settings), or left-click the tray icon."));
        page.Children.Add(Row(Glyph("\uE720"), "Say what you want", "Speak naturally. You can interrupt or change your mind at any time."));
        page.Children.Add(Row(Glyph("\uE7C9"), "Take over at any time",
            "Use your mouse or keyboard and DeskSurf pauses. When you stop, it carries on."));
        page.Children.Add(Row(Glyph("\uE711"), "Press Esc twice to stop", "Two quick presses of Esc end the session and give you control."));
        page.Children.Add(Row(Glyph("\uE73E"), "Approve risky steps",
            "Before sending, buying or deleting, DeskSurf asks on screen. Press Enter to approve or Esc to refuse."));
        page.Children.Add(Row(Glyph("\uE713"), "More options",
            "Right-click the tray icon for Settings, Start with Windows and Quit. You can run this guide again from Settings."));
        return page;
    }

    private void ShowStep(int step)
    {
        _step = step;
        _notice.IsOpen = false;
        _progress.Text = $"Step {step + 1} of {_pages.Length}";
        _title.Text = Titles[step];
        _page.Content = _pages[step];
        _back.Visibility = step == 0 ? Visibility.Collapsed : Visibility.Visible;
        _next.Content = step == _pages.Length - 1 ? "Finish" : "Next";
        if (step == 1)
            LoadConnection();
    }

    private void LoadConnection()
    {
        try
        {
            string model = _store.Load().Text.GetValueOrDefault(ModelKey) ?? string.Empty;
            _provider.SelectedIndex = model.Length == 0 || model.StartsWith("gpt-", StringComparison.Ordinal) ? 0 : 1;
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or JsonException or UnauthorizedAccessException)
        {
            _provider.SelectedIndex = 0;
        }
        ShowProvider();
    }

    private bool IsOpenAi => _provider.SelectedIndex != 1;
    private string KeyName => IsOpenAi ? "OPENAI_API_KEY" : "GEMINI_API_KEY";
    private string ProviderName => IsOpenAi ? "OpenAI" : "Gemini";

    private void ShowProvider()
    {
        _keyLink.Content = IsOpenAi ? "Get an OpenAI API key" : "Get a Gemini API key";
        _keyLink.NavigateUri = new Uri(IsOpenAi ? "https://platform.openai.com/api-keys" : "https://aistudio.google.com/apikey");
        string? saved = null;
        try
        {
            saved = SavedKey(_store.Load());
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or JsonException or UnauthorizedAccessException
                                        or CryptographicException or FormatException)
        {
            // An unreadable key is treated as missing; saving a new one replaces it.
        }
        _keyHint.Text = saved is null
            ? IsOpenAi
                ? "OpenAI also powers voice transcription. DeskSurf uses GPT-6.1 Terra by default."
                : "Gemini Live hears your voice and sees your screen in real time."
            : $"Your {ProviderName} key is already saved. Leave this empty to keep it.";
    }

    private string? SavedKey(SettingsDraft draft)
    {
        string? key = draft.Protected.ContainsKey(KeyName)
            ? draft.Resolve().GetValueOrDefault(KeyName)
            : Environment.GetEnvironmentVariable(KeyName);
        return string.IsNullOrWhiteSpace(key) ? null : key.Trim();
    }

    private async void OnNext(object sender, RoutedEventArgs args)
    {
        if (_step == 1)
        {
            SetBusy(true);
            bool saved = await SaveConnectionAsync();
            SetBusy(false);
            if (!saved)
                return;
        }
        if (_step == _pages.Length - 1)
            Finish(applyStartup: true);
        else
            ShowStep(_step + 1);
    }

    private void SetBusy(bool busy)
    {
        _checking.IsActive = busy;
        _next.IsEnabled = !busy;
        _back.IsEnabled = !busy;
        _skip.IsEnabled = !busy;
        _key.IsEnabled = !busy;
        _provider.IsEnabled = !busy;
    }

    private void ShowError(string message)
    {
        _notice.Message = message;
        _notice.Severity = InfoBarSeverity.Error;
        _notice.IsOpen = true;
    }

    private async Task<bool> SaveConnectionAsync()
    {
        string typed = _key.Password.Trim();
        // Same rule as Settings: never accept a key while the agent could be typing into this window.
        if (typed.Length > 0 && !_userControl())
        {
            ShowError("DeskSurf is starting or has control. Wait for the blue tray dot, then try again.");
            return false;
        }

        SettingsDraft draft;
        string? key;
        try
        {
            draft = _store.Load();
            key = typed.Length > 0 ? typed : SavedKey(draft);
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or JsonException or UnauthorizedAccessException
                                        or CryptographicException or FormatException)
        {
            ShowError("DeskSurf could not read its saved settings.");
            return false;
        }
        if (key is null)
        {
            ShowError($"Paste your {ProviderName} API key to continue.");
            _key.Focus(FocusState.Programmatic);
            return false;
        }

        IReadOnlyList<ModelOption> models;
        try
        {
            models = (await ModelCatalog.LoadAsync(IsOpenAi ? "openai" : "gemini", key, CancellationToken.None)).Models;
        }
        catch (UnauthorizedAccessException)
        {
            ShowError($"{ProviderName} rejected this key. Check that you copied all of it.");
            return false;
        }
        catch (Exception exc) when (exc is HttpRequestException or OperationCanceledException or JsonException
                                        or KeyNotFoundException or InvalidOperationException)
        {
            ShowError($"Couldn't reach {ProviderName} to check the key. Check your internet connection and try again.");
            return false;
        }

        if (IsOpenAi)
        {
            // Automatic: the worker's default OpenAI model.
            draft.Text.Remove(ModelKey);
            draft.Text.Remove(BackendKey);
        }
        else
        {
            ModelOption? model = models.FirstOrDefault(option => option.Id == PreferredGemini)
                ?? models.FirstOrDefault(option => option.Live) ?? models.FirstOrDefault();
            if (model is null)
            {
                ShowError("This Gemini key has no models DeskSurf can use.");
                return false;
            }
            draft.Text[ModelKey] = model.Id;
            if (model.Live)
                draft.Text.Remove(BackendKey);
            else
                draft.Text[BackendKey] = "standard";
        }

        try
        {
            if (typed.Length > 0)
                draft.SetSecret(KeyName, typed);
            SettingsIssue? issue = await _validate(draft.Resolve());
            if (issue is not null)
            {
                ShowError(issue.Message);
                return false;
            }
            _store.Save(draft);
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or UnauthorizedAccessException
                                        or CryptographicException or FormatException or TimeoutException or InvalidOperationException)
        {
            ShowError("DeskSurf could not save the key. Try again.");
            return false;
        }
        _key.Password = string.Empty;
        ShowProvider();
        return true;
    }

    private void Finish(bool applyStartup)
    {
        try
        {
            if (applyStartup && _startup.IsEnabled && _startup.IsChecked != TrayIcon.RunsAtSignIn())
                TrayIcon.ToggleStartup();
            FirstRun.Complete();
        }
        catch (Exception exc) when (exc is IOException or UnauthorizedAccessException or System.Security.SecurityException)
        {
            ShowError("DeskSurf could not save your startup choice. You can change it from the tray menu.");
            return;
        }
        Close();
    }

    [DllImport("user32.dll")] private static extern uint GetDpiForWindow(nint window);
}
