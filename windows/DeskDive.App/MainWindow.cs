using System.Security.Cryptography;
using System.Text.Json;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Controls;

namespace DeskDive.Windows;

public sealed class MainWindow : Window
{
    private readonly SettingsStore _store;
    private readonly Func<IReadOnlyDictionary<string, string?>, Task<SettingsIssue?>>? _validate;
    private readonly Dictionary<string, TextBox> _text = [];
    private readonly Dictionary<string, SecretEditor> _secrets = [];
    private readonly InfoBar _notice = new()
    {
        IsClosable = false,
    };
    private readonly TextBlock _runtime = new() { TextWrapping = TextWrapping.Wrap };
    private readonly Button _save = new() { Content = "Save settings" };
    private SettingsDraft _loaded = new();
    private bool _userControl = true;
    private bool _canSave;
    private bool _saving;

    private sealed record SecretEditor(PasswordBox Input, ComboBox Action, TextBlock Source);

    internal MainWindow(
        SettingsStore store,
        Func<IReadOnlyDictionary<string, string?>, Task<SettingsIssue?>>? validate = null)
    {
        _store = store;
        _validate = validate;
        Title = "DeskDive Settings";

        StackPanel form = new()
        {
            Spacing = 12,
            Padding = new Thickness(24),
            MaxWidth = 680,
        };
        form.Children.Add(new TextBlock
        {
            Text = "Settings",
            FontSize = 28,
            TextWrapping = TextWrapping.Wrap,
            FontWeight = Microsoft.UI.Text.FontWeights.SemiBold,
        });
        AutomationProperties.SetLiveSetting(_runtime, AutomationLiveSetting.Polite);
        form.Children.Add(_runtime);
        form.Children.Add(_notice);
        AddText(form, "DESKDIVE_MODEL", "Model", "Automatic");
        AddText(form, "DESKDIVE_BACKEND", "Backend", "Automatic, live, or standard");
        AddText(form, "DESKDIVE_REASONING", "Reasoning", "Automatic");
        AddText(form, "DESKDIVE_TRANSCRIBE_MODEL", "Transcription model", "Automatic");
        AddText(form, "DESKDIVE_RAYCAST_HOTKEY", "Raycast hotkey", "Default");

        AddSecret(form, "GEMINI_API_KEY", "Gemini API key");
        AddSecret(form, "OPENAI_API_KEY", "OpenAI API key");
        AddSecret(form, "DESKDIVE_BROWSER_MCP_URL", "Browser MCP URL");
        form.Children.Add(_save);
        _save.Click += SaveAsync;
        Content = new ScrollViewer { Content = form, VerticalScrollBarVisibility = ScrollBarVisibility.Auto };
        Reload();
    }

    private void AddText(StackPanel form, string key, string label, string placeholder)
    {
        TextBox input = new() { Header = label, PlaceholderText = placeholder };
        AutomationProperties.SetName(input, label);
        _text.Add(key, input);
        form.Children.Add(input);
    }

    private void AddSecret(StackPanel form, string key, string label)
    {
        ComboBox action = new() { Header = label };
        foreach (string option in new[] { "Keep current", "Replace", "Clear and ignore environment", "Use environment" })
            action.Items.Add(option);
        AutomationProperties.SetName(action, $"{label} action");

        TextBlock source = new() { TextWrapping = TextWrapping.Wrap };
        PasswordBox input = new() { Header = $"New {label}", PasswordRevealMode = PasswordRevealMode.Hidden };
        AutomationProperties.SetName(input, $"New {label}");
        action.SelectionChanged += (_, _) =>
        {
            input.Visibility = action.SelectedIndex == 1 ? Visibility.Visible : Visibility.Collapsed;
            if (action.SelectedIndex != 1)
                input.Password = string.Empty;
        };

        _secrets.Add(key, new(input, action, source));
        form.Children.Add(action);
        form.Children.Add(source);
        form.Children.Add(input);
    }

    internal void SetRuntimeState(string state) => _runtime.Text = state;

    internal void SetUserControl(bool userControl)
    {
        _userControl = userControl;
        if (!userControl)
        {
            foreach (SecretEditor editor in _secrets.Values)
                editor.Action.SelectedIndex = 0;
        }
        UpdateEditorAvailability();
    }

    private void Reload()
    {
        try
        {
            _loaded = _store.Load();
            _canSave = true;
            foreach ((string key, TextBox box) in _text)
            {
                box.Text = _loaded.Text.GetValueOrDefault(key) ?? string.Empty;
                string? inherited = Environment.GetEnvironmentVariable(key);
                if (!string.IsNullOrWhiteSpace(inherited))
                    box.PlaceholderText = $"Environment: {inherited}";
            }

            foreach ((string key, SecretEditor editor) in _secrets)
            {
                editor.Action.SelectedIndex = 0;
                editor.Input.Password = string.Empty;
                editor.Source.Text = _loaded.Protected.TryGetValue(key, out string? value)
                    ? value is null ? "Cleared" : "Saved in DeskDive"
                    : string.IsNullOrWhiteSpace(Environment.GetEnvironmentVariable(key))
                        ? "Unset" : "Set in the environment";
            }
        }
        catch (Exception exc) when (exc is IOException or JsonException or UnauthorizedAccessException)
        {
            _canSave = false;
            ShowNotice("DeskDive could not read its saved settings.", InfoBarSeverity.Error);
        }
        UpdateEditorAvailability();
    }

    private void UpdateEditorAvailability()
    {
        _save.IsEnabled = _canSave && !_saving;
        foreach (TextBox field in _text.Values)
            field.IsEnabled = _canSave && !_saving;
        foreach (SecretEditor editor in _secrets.Values)
        {
            editor.Action.IsEnabled = _canSave && !_saving && _userControl;
            editor.Input.IsEnabled = _canSave && !_saving && _userControl;
        }
    }

    private void ShowNotice(string message, InfoBarSeverity severity)
    {
        _notice.Message = message;
        _notice.Severity = severity;
        _notice.IsOpen = true;
    }

    private async void SaveAsync(object sender, RoutedEventArgs args)
    {
        _saving = true;
        UpdateEditorAvailability();
        Control? focusOnError = null;
        try
        {
            SettingsDraft draft = _loaded.Copy();
            foreach ((string key, TextBox box) in _text)
            {
                string value = box.Text.Trim();
                if (value.Length == 0)
                    draft.Text.Remove(key);
                else
                    draft.Text[key] = value;
            }

            bool editsSecret = _secrets.Values.Any(editor => editor.Action.SelectedIndex > 0);
            if (editsSecret && !_userControl)
                return;

            foreach ((string key, SecretEditor editor) in _secrets)
            {
                switch (editor.Action.SelectedIndex)
                {
                    case 1:
                        if (string.IsNullOrWhiteSpace(editor.Input.Password))
                        {
                            ShowNotice("Enter a new value or choose another action.", InfoBarSeverity.Error);
                            focusOnError = editor.Input;
                            return;
                        }
                        draft.SetSecret(key, editor.Input.Password.Trim());
                        break;
                    case 2:
                        draft.Protected[key] = null;
                        break;
                    case 3:
                        draft.Protected.Remove(key);
                        break;
                }
            }

            if (_validate is not null)
            {
                SettingsIssue? issue = await _validate(draft.Resolve());
                if (issue is not null)
                {
                    if (_text.TryGetValue(issue.Field, out TextBox? field))
                        focusOnError = field;
                    ShowNotice(issue.Message, InfoBarSeverity.Error);
                    return;
                }
            }
            if (editsSecret && !_userControl)
                return;

            _store.Save(draft);
            Reload();
            ShowNotice("Settings saved for the next agent session.", InfoBarSeverity.Success);
        }
        catch (Exception exc) when (exc is IOException or UnauthorizedAccessException or CryptographicException or FormatException or TimeoutException or InvalidOperationException)
        {
            ShowNotice("DeskDive could not save these settings. The previous settings are still in use.", InfoBarSeverity.Error);
        }
        finally
        {
            _saving = false;
            UpdateEditorAvailability();
            focusOnError?.Focus(FocusState.Programmatic);
        }
    }
}
