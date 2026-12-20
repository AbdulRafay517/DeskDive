using System.Runtime.InteropServices;
using Microsoft.Win32;

namespace DeskSurf.Windows;

internal sealed class TrayIcon : IDisposable
{
    private const uint Callback = 0x8001;
    private const uint WtsChange = 0x02B1;
    private const uint ContextMenu = 0x007B;
    private const uint NinSelect = 0x0400;
    private const uint NinKeySelect = 0x0401;
    private const uint LeftButtonUp = 0x0202;
    private const string RunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string RunName = "DeskSurf";
    private readonly WindowProc _proc;
    private readonly nint _module;
    private readonly nint _window;
    private readonly uint _taskbarCreated;
    private readonly Action _toggle;
    private readonly Action _settings;
    private readonly Action _quit;
    private readonly Action _unavailable;
    private readonly Action<bool> _sessionAvailable;
    private readonly string _class = $"DeskSurfTray{Environment.ProcessId}";
    private WorkerState _state = WorkerState.Offline;
    private long _lastActivation = -10_000;
    private long _lastMouseRelease = -10_000;
    private nint _icon;
    private bool _added;
    private bool _disposed;

    internal TrayIcon(Action toggle, Action settings, Action quit, Action unavailable, Action<bool> sessionAvailable)
    {
        _toggle = toggle;
        _settings = settings;
        _quit = quit;
        _unavailable = unavailable;
        _sessionAvailable = sessionAvailable;
        _proc = OnMessage;
        _module = GetModuleHandle(null);
        WindowClass windowClass = new() { Instance = _module, ClassName = _class, Proc = _proc };
        if (RegisterClass(ref windowClass) == 0)
            throw new IOException("Could not register DeskSurf's tray window.");
        _window = CreateWindowEx(0, _class, null, 0, 0, 0, 0, 0, 0, 0, _module, 0);
        if (_window == 0)
        {
            UnregisterClass(_class, _module);
            throw new IOException("Could not create DeskSurf's tray window.");
        }
        _taskbarCreated = RegisterWindowMessage("TaskbarCreated");
        ReloadIcon();
        if (!WTSRegisterSessionNotification(_window, 0))
        {
            Dispose();
            throw new IOException("Could not subscribe to Windows session changes.");
        }
        if (!Add())
            SetTimer(_window, 2, 2000, 0);
    }

    private IconData Data() => new()
    {
        Size = (uint)Marshal.SizeOf<IconData>(),
        Window = _window,
        Id = 1,
        Flags = 0x01 | 0x02 | 0x04 | 0x80,
        Message = Callback,
        Icon = _icon != 0 ? _icon : LoadIcon(0, 32512),
        Tip = $"DeskSurf · {_state.Label}",
    };

    // Red: the agent has control. Yellow: starting up or handing control back. Blue: off, the user has control.
    internal static uint Color(WorkerState state) =>
        state.Phase is "starting" or "stopping" ? 0xF5B800u : state.Mode == "agent" ? 0xE53935u : 0x1E88E5u;

    // A 32-bit icon resource: header, straight-alpha BGRA rows, then an empty AND mask.
    internal static byte[] Dot(int size, uint rgb)
    {
        using MemoryStream stream = new();
        using BinaryWriter writer = new(stream);
        writer.Write(40); writer.Write(size); writer.Write(size * 2);
        writer.Write((short)1); writer.Write((short)32);
        writer.Write(new byte[24]);
        float center = size / 2f, radius = size / 2f - 1;
        for (int y = 0; y < size; y++)
            for (int x = 0; x < size; x++)
            {
                float distance = MathF.Sqrt((x + 0.5f - center) * (x + 0.5f - center) + (y + 0.5f - center) * (y + 0.5f - center));
                writer.Write((byte)rgb); writer.Write((byte)(rgb >> 8)); writer.Write((byte)(rgb >> 16));
                writer.Write((byte)(Math.Clamp(radius - distance + 0.5f, 0, 1) * 255));
            }
        writer.Write(new byte[(size + 31) / 32 * 4 * size]);
        return stream.ToArray();
    }

    private void ReloadIcon()
    {
        // Draw at notification-area DPI so the dot stays crisp.
        nint tray = FindWindow("Shell_TrayWnd", null);
        uint dpi = tray == 0 ? GetDpiForSystem() : GetDpiForWindow(tray);
        int size = GetSystemMetricsForDpi(49, dpi); // SM_CXSMICON
        byte[] dot = Dot(size, Color(_state));
        nint icon = CreateIconFromResourceEx(dot, (uint)dot.Length, true, 0x00030000, size, size, 0);
        if (_icon != 0)
            DestroyIcon(_icon);
        _icon = icon;
    }

    internal bool IsAvailable => _added;

    private bool Add()
    {
        // NotificationIcon.cpp registers version 4 after each add, including Explorer restart.
        IconData data = Data();
        if (!ShellNotifyIcon(0, ref data))
            return false;
        data.Version = 4;
        if (!ShellNotifyIcon(4, ref data))
        {
            ShellNotifyIcon(2, ref data);
            return false;
        }
        _added = true;
        KillTimer(_window, 2);
        return true;
    }

    internal void SetState(WorkerState state)
    {
        if (_disposed)
            return;
        bool recolor = Color(state) != Color(_state);
        _state = state;
        if (recolor)
            ReloadIcon();
        IconData data = Data();
        ShellNotifyIcon(1, ref data);
    }

    private nint OnMessage(nint window, uint message, nuint wParam, nint lParam)
    {
        if (message == _taskbarCreated && _taskbarCreated != 0)
        {
            _added = false;
            ReloadIcon();
            if (!Add())
            {
                _unavailable();
                SetTimer(_window, 2, 2000, 0);
            }
        }
        else if (message is 0x02E0 or 0x007E && _added)
        {
            ReloadIcon();
            SetState(_state);
        }
        else if (message == WtsChange)
        {
            if (wParam is 2 or 4 or 6 or 7)
                _sessionAvailable(false);
            else if (wParam is 1 or 3 or 8)
                _sessionAvailable(true);
        }
        else if (message == Callback)
        {
            switch ((uint)lParam & 0xffff)
            {
                case NinSelect:
                case NinKeySelect:
                    ActivateOnce();
                    break;
                case LeftButtonUp:
                    _lastMouseRelease = Environment.TickCount64;
                    SetTimer(_window, 1, 80, 0);
                    break;
                case ContextMenu:
                    Menu(unchecked((short)wParam), unchecked((short)(wParam >> 16)));
                    break;
            }
        }
        else if (message == 0x0113 && wParam == 2)
        {
            Add();
        }
        else if (message == 0x0113 && wParam == 1)
        {
            KillTimer(_window, 1);
            if (_lastActivation < _lastMouseRelease - 80)
                ActivateOnce();
        }
        return DefWindowProc(window, message, wParam, lParam);
    }

    private void ActivateOnce()
    {
        long now = Environment.TickCount64;
        if (now - _lastActivation < GetDoubleClickTime())
            return;
        _lastActivation = now;
        _toggle();
    }

    internal static bool RunsAtSignIn()
    {
        using RegistryKey? key = Registry.CurrentUser.OpenSubKey(RunKey);
        return key?.GetValue(RunName) is string;
    }

    internal static void ToggleStartup()
    {
        using RegistryKey key = Registry.CurrentUser.CreateSubKey(RunKey);
        if (RunsAtSignIn())
            key.DeleteValue(RunName, throwOnMissingValue: false);
        else
        {
            string command = $"\"{Environment.ProcessPath}\" --background";
            if (command.Length > 260)
                throw new IOException("DeskSurf's installed path is too long for Windows startup.");
            key.SetValue(RunName, command);
        }
    }

    private void Menu(int x, int y)
    {
        if (x == -1 && y == -1 && GetCursorPos(out Point cursor))
            (x, y) = (cursor.X, cursor.Y);
        nint menu = CreatePopupMenu();
        if (menu == 0)
            return;
        try
        {
            AppendMenu(menu, 0, 1, _state.Mode == "agent" ? "Switch to user control" : "Switch to agent control");
            AppendMenu(menu, 0, 2, "Settings");
            AppendMenu(menu, RunsAtSignIn() ? 0x08u : 0u, 3, "Start with Windows");
            AppendMenu(menu, 0x0800, 0, null);
            AppendMenu(menu, 0, 4, "Quit");
            SetForegroundWindow(_window);
            uint command = TrackPopupMenu(menu, 0x0100 | 0x0002, x, y, 0, _window, 0);
            PostMessage(_window, 0, 0, 0);
            IconData data = Data();
            ShellNotifyIcon(3, ref data);
            switch (command)
            {
                case 1: _toggle(); break;
                case 2: _settings(); break;
                case 3: ToggleStartup(); break;
                case 4: _quit(); break;
            }
        }
        catch (Exception exc) when (exc is IOException or UnauthorizedAccessException or System.Security.SecurityException)
        {
            _settings();
        }
        finally
        {
            DestroyMenu(menu);
        }
    }

    public void Dispose()
    {
        if (_disposed)
            return;
        _disposed = true;
        IconData data = Data();
        ShellNotifyIcon(2, ref data);
        KillTimer(_window, 1);
        KillTimer(_window, 2);
        if (_icon != 0)
            DestroyIcon(_icon);
        WTSUnRegisterSessionNotification(_window);
        DestroyWindow(_window);
        UnregisterClass(_class, _module);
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

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct IconData
    {
        public uint Size;
        public nint Window;
        public uint Id, Flags, Message;
        public nint Icon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Tip;
        public uint State, StateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string? Info;
        public uint Version;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string? InfoTitle;
        public uint InfoFlags;
        public Guid Guid;
        public nint BalloonIcon;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Point { public int X, Y; }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] private static extern nint GetModuleHandle(string? name);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern ushort RegisterClass(ref WindowClass data);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern bool UnregisterClass(string name, nint instance);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern nint CreateWindowEx(uint exStyle, string className, string? title, uint style, int x, int y, int width, int height, nint parent, nint menu, nint instance, nint data);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern nint DefWindowProc(nint window, uint message, nuint wParam, nint lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern uint RegisterWindowMessage(string name);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern nint LoadIcon(nint instance, nint resource);
    [DllImport("user32.dll")] private static extern nint CreateIconFromResourceEx(byte[] bits, uint size, bool icon, uint version, int width, int height, uint flags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern nint FindWindow(string className, string? title);
    [DllImport("user32.dll")] private static extern uint GetDpiForWindow(nint window);
    [DllImport("user32.dll")] private static extern uint GetDpiForSystem();
    [DllImport("user32.dll")] private static extern int GetSystemMetricsForDpi(int index, uint dpi);
    [DllImport("user32.dll")] private static extern bool DestroyIcon(nint icon);
    [DllImport("user32.dll")] private static extern bool DestroyWindow(nint window);
    [DllImport("user32.dll")] private static extern uint GetDoubleClickTime();
    [DllImport("user32.dll")] private static extern nuint SetTimer(nint window, nuint id, uint milliseconds, nint proc);
    [DllImport("user32.dll")] private static extern bool KillTimer(nint window, nuint id);
    [DllImport("user32.dll")] private static extern nint CreatePopupMenu();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern bool AppendMenu(nint menu, uint flags, nuint id, string? text);
    [DllImport("user32.dll")] private static extern bool DestroyMenu(nint menu);
    [DllImport("user32.dll")] private static extern uint TrackPopupMenu(nint menu, uint flags, int x, int y, int reserved, nint window, nint rectangle);
    [DllImport("user32.dll")] private static extern bool SetForegroundWindow(nint window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern bool PostMessage(nint window, uint msg, nuint wParam, nint lParam);
    [DllImport("user32.dll")] private static extern bool GetCursorPos(out Point point);
    [DllImport("shell32.dll", EntryPoint = "Shell_NotifyIconW")] private static extern bool ShellNotifyIcon(uint action, ref IconData data);
    [DllImport("wtsapi32.dll")] private static extern bool WTSRegisterSessionNotification(nint window, uint flags);
    [DllImport("wtsapi32.dll")] private static extern bool WTSUnRegisterSessionNotification(nint window);
}
