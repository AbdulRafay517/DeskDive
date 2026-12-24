using System.Runtime.InteropServices;

namespace DeskSurf.Windows;

internal sealed record HotkeySpec(uint Modifiers, uint VirtualKey, string Display);

internal enum HotkeyStatusKind { Registered, Disabled, Conflict }

internal sealed record HotkeyRegistrationResult(HotkeyStatusKind Kind, HotkeySpec? Spec, string? Message);

internal sealed class GlobalHotkey : IDisposable
{
    internal const string SettingKey = "DESKSURF_START_HOTKEY";
    internal const string DefaultShortcut = "Ctrl+Alt+Space";
    internal const string DefaultRaycastShortcut = "Win+Alt+Space";
    internal const string DisabledValue = "none";

    internal const uint ModAlt = 0x0001;
    internal const uint ModControl = 0x0002;
    internal const uint ModShift = 0x0004;
    internal const uint ModWin = 0x0008;
    private const uint ModNoRepeat = 0x4000;
    private const int HotkeyId = 0x4453; // "DS"
    private const uint WmHotkey = 0x0312;
    private const int ErrorHotkeyAlreadyRegistered = 1409;

    private static int _nextClassId;
    private readonly WindowProc _proc;
    private readonly nint _module;
    private readonly nint _window;
    private readonly string _class = $"DeskSurfHotkey{Environment.ProcessId}_{Interlocked.Increment(ref _nextClassId)}";
    private readonly Action _onTriggered;
    private HotkeySpec? _registered;
    private HotkeySpec? _suspendedSpec;
    private bool _suspended;
    private bool _disposed;

    internal HotkeySpec? Active => _registered;
    internal string? ConflictMessage { get; private set; }

    internal GlobalHotkey(Action onTriggered)
    {
        _onTriggered = onTriggered;
        _proc = OnMessage;
        _module = GetModuleHandle(null);
        WindowClass wc = new() { Instance = _module, ClassName = _class, Proc = _proc };
        if (RegisterClass(ref wc) == 0)
            throw new IOException("Could not register DeskSurf's hotkey window.");
        _window = CreateWindowEx(0, _class, null, 0, 0, 0, 0, 0, 0, 0, _module, 0);
        if (_window == 0)
        {
            UnregisterClass(_class, _module);
            throw new IOException("Could not create DeskSurf's hotkey window.");
        }
    }

    internal static string EffectiveStartText(string? saved, string? env)
    {
        if (!string.IsNullOrWhiteSpace(saved))
            return saved.Trim();
        if (!string.IsNullOrWhiteSpace(env))
            return env.Trim();
        return DefaultShortcut;
    }

    internal static string EffectiveRaycastText(string? saved, string? env)
    {
        if (!string.IsNullOrWhiteSpace(saved))
            return saved.Trim();
        if (!string.IsNullOrWhiteSpace(env))
            return env.Trim();
        return DefaultRaycastShortcut;
    }

    internal static bool IsDisabledText(string? raw)
    {
        if (string.IsNullOrWhiteSpace(raw))
            return false;
        return raw.Trim().ToLowerInvariant() is "none" or "off" or "disabled";
    }

    internal static bool TryParseStartShortcut(string? raw, out HotkeySpec? spec, out string? error)
    {
        spec = null;
        error = null;
        if (IsDisabledText(raw))
            return true;
        string effective = string.IsNullOrWhiteSpace(raw) ? DefaultShortcut : raw.Trim();
        return TryParseInternal(effective, strict: true, out spec, out error);
    }

    internal static bool TryFromVirtualKey(uint vk, bool ctrl, bool alt, bool shift, bool win, out HotkeySpec? spec, out string? error)
    {
        spec = null;
        error = null;
        if (vk == 0x1B) // VK_ESCAPE
        {
            error = "Escape is reserved for stopping agent control (press Esc twice).";
            return false;
        }
        if (IsModifierKey(vk))
        {
            error = "Include a key along with the modifier keys.";
            return false;
        }
        if (!TryFormatKey(vk, out string keyName))
        {
            error = "That key is not supported as a global shortcut.";
            return false;
        }
        uint mods = (ctrl ? ModControl : 0u) | (alt ? ModAlt : 0u) | (shift ? ModShift : 0u) | (win ? ModWin : 0u);
        if (!ValidateModifiers(mods, vk, out error))
            return false;
        spec = new HotkeySpec(mods, vk, FormatCombo(mods, keyName));
        return true;
    }

    internal static bool ConflictsWithRaycast(HotkeySpec startSpec, string? raycastRaw)
    {
        string effective = string.IsNullOrWhiteSpace(raycastRaw) ? DefaultRaycastShortcut : raycastRaw.Trim();
        if (!TryParseInternal(effective, strict: false, out HotkeySpec? raycast, out _) || raycast is null)
            return false;
        return startSpec.Modifiers == raycast.Modifiers && startSpec.VirtualKey == raycast.VirtualKey;
    }

    internal static HotkeyRegistrationResult ValidateConfiguration(string? rawStart, string? rawRaycast)
    {
        if (!TryParseStartShortcut(rawStart, out HotkeySpec? spec, out string? error))
            return new(HotkeyStatusKind.Conflict, null, error ?? "Enter a valid shortcut, such as Ctrl+Alt+Space.");
        if (spec is null)
            return new(HotkeyStatusKind.Disabled, null, null);
        if (ConflictsWithRaycast(spec, rawRaycast))
            return new(HotkeyStatusKind.Conflict, null,
                $"{spec.Display} conflicts with the Raycast hotkey. Choose a different shortcut.");
        return new(HotkeyStatusKind.Registered, spec, null);
    }

    internal HotkeyRegistrationResult Apply(string? rawStart, string? rawRaycast, bool rollbackOnFailure)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        HotkeyRegistrationResult validation = ValidateConfiguration(rawStart, rawRaycast);
        if (validation.Kind == HotkeyStatusKind.Conflict)
        {
            if (!rollbackOnFailure)
            {
                UnregisterCurrent();
                ConflictMessage = validation.Message;
            }
            return validation;
        }

        HotkeySpec? wanted = validation.Spec;
        if (wanted == _registered && !_suspended)
        {
            ConflictMessage = null;
            return wanted is null
                ? new(HotkeyStatusKind.Disabled, null, null)
                : new(HotkeyStatusKind.Registered, wanted, null);
        }

        HotkeySpec? previous = _suspended ? _suspendedSpec : _registered;
        if (_suspended)
        {
            _suspendedSpec = null;
            _suspended = false;
        }
        UnregisterCurrent();

        if (wanted is null)
        {
            ConflictMessage = null;
            return new(HotkeyStatusKind.Disabled, null, null);
        }

        if (RegisterHotKey(_window, HotkeyId, wanted.Modifiers | ModNoRepeat, wanted.VirtualKey))
        {
            _registered = wanted;
            ConflictMessage = null;
            return new(HotkeyStatusKind.Registered, wanted, null);
        }

        int code = Marshal.GetLastWin32Error();
        string message = code == ErrorHotkeyAlreadyRegistered
            ? $"{wanted.Display} is already in use by another app or Windows. Choose a different shortcut or disable it."
            : $"Windows could not register {wanted.Display}. Choose a different shortcut or disable it.";

        if (rollbackOnFailure && previous is not null)
        {
            if (RegisterHotKey(_window, HotkeyId, previous.Modifiers | ModNoRepeat, previous.VirtualKey))
                _registered = previous;
        }
        else if (!rollbackOnFailure)
        {
            ConflictMessage = message;
        }

        return new(HotkeyStatusKind.Conflict, null, message);
    }

    internal void SetSuspended(bool suspended)
    {
        if (_disposed || _suspended == suspended)
            return;
        _suspended = suspended;
        if (suspended)
        {
            _suspendedSpec = _registered;
            UnregisterCurrent();
        }
        else
        {
            HotkeySpec? restore = _suspendedSpec;
            _suspendedSpec = null;
            if (restore is not null && RegisterHotKey(_window, HotkeyId, restore.Modifiers | ModNoRepeat, restore.VirtualKey))
                _registered = restore;
        }
    }

    private void UnregisterCurrent()
    {
        if (_registered is not null)
        {
            UnregisterHotKey(_window, HotkeyId);
            _registered = null;
        }
    }

    private nint OnMessage(nint window, uint message, nuint wParam, nint lParam)
    {
        if (message == WmHotkey && (int)wParam == HotkeyId && !_suspended && !_disposed)
            _onTriggered();
        return DefWindowProc(window, message, wParam, lParam);
    }

    public void Dispose()
    {
        if (_disposed)
            return;
        _disposed = true;
        UnregisterCurrent();
        DestroyWindow(_window);
        UnregisterClass(_class, _module);
    }

    private static bool TryParseInternal(string raw, bool strict, out HotkeySpec? spec, out string? error)
    {
        spec = null;
        error = null;
        string[] parts = raw.Split('+', StringSplitOptions.TrimEntries);
        if (parts.Length == 0 || parts.Any(string.IsNullOrEmpty))
        {
            error = "Enter a shortcut like Ctrl+Alt+Space, or type none to disable it.";
            return false;
        }

        uint mods = 0;
        uint? vk = null;
        string? keyName = null;

        foreach (string part in parts)
        {
            string token = part.ToLowerInvariant();
            switch (token)
            {
                case "ctrl" or "control": mods |= ModControl; continue;
                case "alt" or "menu": mods |= ModAlt; continue;
                case "shift": mods |= ModShift; continue;
                case "win" or "windows" or "super" or "meta": mods |= ModWin; continue;
            }
            if (vk.HasValue)
            {
                error = "Use modifiers (Ctrl, Alt, Shift, Win) with a single key, such as Ctrl+Alt+Space.";
                return false;
            }
            if (token is "esc" or "escape")
            {
                if (strict)
                {
                    error = "Escape is reserved for stopping agent control (press Esc twice).";
                    return false;
                }
                vk = 0x1B;
                keyName = "Esc";
                continue;
            }
            if (!TryParseKeyToken(token, out uint parsedVk, out string parsedName))
            {
                error = $"Unsupported key \"{part}\". Use a shortcut like Ctrl+Alt+Space.";
                return false;
            }
            vk = parsedVk;
            keyName = parsedName;
        }

        if (!vk.HasValue || keyName is null)
        {
            error = "Include a key along with the modifier keys, such as Ctrl+Alt+Space.";
            return false;
        }
        if (strict && !ValidateModifiers(mods, vk.Value, out error))
            return false;

        spec = new HotkeySpec(mods, vk.Value, FormatCombo(mods, keyName));
        return true;
    }

    private static bool ValidateModifiers(uint mods, uint vk, out string? error)
    {
        error = null;
        bool isExtendedFn = vk is >= 0x7C and <= 0x87; // F13..F24
        if (mods == 0 && !isExtendedFn)
        {
            error = "Include at least one modifier key (Ctrl, Alt, Shift, or Win) so normal typing still works.";
            return false;
        }
        bool isFunctionKey = vk is >= 0x70 and <= 0x87; // F1..F24
        if (mods == ModShift && !isFunctionKey)
        {
            error = "Shift alone cannot be used with this key. Add Ctrl, Alt, or Win.";
            return false;
        }
        return true;
    }

    private static bool IsModifierKey(uint vk) => vk is 0x10 or 0x11 or 0x12 or 0x5B or 0x5C or 0xA0 or 0xA1 or 0xA2 or 0xA3 or 0xA4 or 0xA5;

    private static string FormatCombo(uint mods, string keyName)
    {
        List<string> parts = [];
        if ((mods & ModControl) != 0) parts.Add("Ctrl");
        if ((mods & ModAlt) != 0) parts.Add("Alt");
        if ((mods & ModShift) != 0) parts.Add("Shift");
        if ((mods & ModWin) != 0) parts.Add("Win");
        parts.Add(keyName);
        return string.Join("+", parts);
    }

    private static bool TryParseKeyToken(string token, out uint vk, out string display)
    {
        vk = 0;
        display = string.Empty;
        if (token.Length == 1)
        {
            char ch = token[0];
            if (ch is >= 'a' and <= 'z')
            {
                vk = (uint)char.ToUpperInvariant(ch);
                display = char.ToUpperInvariant(ch).ToString();
                return true;
            }
            if (ch is >= '0' and <= '9')
            {
                vk = ch;
                display = ch.ToString();
                return true;
            }
        }
        if (token.Length is 2 or 3 && token[0] == 'f' && int.TryParse(token.AsSpan(1), out int fn) && fn is >= 1 and <= 24)
        {
            vk = (uint)(0x70 + fn - 1);
            display = $"F{fn}";
            return true;
        }
        (uint code, string name) = token switch
        {
            "space" or "spacebar" => (0x20u, "Space"),
            "enter" or "return" => (0x0Du, "Enter"),
            "tab" => (0x09u, "Tab"),
            "backspace" or "back" => (0x08u, "Backspace"),
            "delete" or "del" => (0x2Eu, "Delete"),
            "insert" or "ins" => (0x2Du, "Insert"),
            "home" => (0x24u, "Home"),
            "end" => (0x23u, "End"),
            "pageup" or "pgup" => (0x21u, "PageUp"),
            "pagedown" or "pgdn" => (0x22u, "PageDown"),
            "up" => (0x26u, "Up"),
            "down" => (0x28u, "Down"),
            "left" => (0x25u, "Left"),
            "right" => (0x27u, "Right"),
            "pause" => (0x13u, "Pause"),
            "printscreen" or "prtsc" => (0x2Cu, "PrintScreen"),
            ";" or "semicolon" => (0xBAu, ";"),
            "=" or "equals" => (0xBBu, "="),
            "," or "comma" => (0xBCu, ","),
            "-" or "minus" => (0xBDu, "-"),
            "." or "period" => (0xBEu, "."),
            "/" or "slash" => (0xBFu, "/"),
            "`" or "backtick" or "grave" => (0xC0u, "`"),
            "[" or "lbracket" => (0xDBu, "["),
            "\\" or "backslash" => (0xDCu, "\\"),
            "]" or "rbracket" => (0xDDu, "]"),
            "'" or "quote" => (0xDEu, "'"),
            _ => (0u, string.Empty),
        };
        if (code == 0)
            return false;
        vk = code;
        display = name;
        return true;
    }

    private static bool TryFormatKey(uint vk, out string display)
    {
        if (vk is >= (uint)'A' and <= (uint)'Z')
        {
            display = ((char)vk).ToString();
            return true;
        }
        if (vk is >= (uint)'0' and <= (uint)'9')
        {
            display = ((char)vk).ToString();
            return true;
        }
        if (vk is >= 0x70 and <= 0x87)
        {
            display = $"F{vk - 0x70 + 1}";
            return true;
        }
        display = vk switch
        {
            0x20 => "Space",
            0x0D => "Enter",
            0x09 => "Tab",
            0x08 => "Backspace",
            0x2E => "Delete",
            0x2D => "Insert",
            0x24 => "Home",
            0x23 => "End",
            0x21 => "PageUp",
            0x22 => "PageDown",
            0x26 => "Up",
            0x28 => "Down",
            0x25 => "Left",
            0x27 => "Right",
            0x13 => "Pause",
            0x2C => "PrintScreen",
            0xBA => ";",
            0xBB => "=",
            0xBC => ",",
            0xBD => "-",
            0xBE => ".",
            0xBF => "/",
            0xC0 => "`",
            0xDB => "[",
            0xDC => "\\",
            0xDD => "]",
            0xDE => "'",
            _ => string.Empty,
        };
        return display.Length > 0;
    }

    [UnmanagedFunctionPointer(CallingConvention.Winapi)]
    private delegate nint WindowProc(nint window, uint message, nuint wParam, nint lParam);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct WindowClass
    {
        public uint Style;
        public WindowProc Proc;
        public int ClassExtra, WindowExtra;
        public nint Instance, Icon, Cursor, Background;
        public string? MenuName, ClassName;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] private static extern nint GetModuleHandle(string? name);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern ushort RegisterClass(ref WindowClass data);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern bool UnregisterClass(string name, nint instance);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern nint CreateWindowEx(uint exStyle, string className, string? title, uint style, int x, int y, int width, int height, nint parent, nint menu, nint instance, nint data);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern nint DefWindowProc(nint window, uint message, nuint wParam, nint lParam);
    [DllImport("user32.dll")] private static extern bool DestroyWindow(nint window);
    [DllImport("user32.dll", SetLastError = true)] private static extern bool RegisterHotKey(nint window, int id, uint modifiers, uint vk);
    [DllImport("user32.dll", SetLastError = true)] private static extern bool UnregisterHotKey(nint window, int id);
}
