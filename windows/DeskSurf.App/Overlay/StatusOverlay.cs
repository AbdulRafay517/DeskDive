using System.Runtime.InteropServices;
using Microsoft.UI;
using Microsoft.UI.Composition;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Windows.Graphics;
using Windows.UI;

namespace DeskSurf.Windows;

// A small, non-activating window. The worker still owns annotations and confirmation input.
internal sealed class StatusOverlay : Window
{
    private readonly TextBlock _text = new()
    {
        FontFamily = new FontFamily("Segoe UI Variable"),
        FontWeight = Microsoft.UI.Text.FontWeights.Medium,
        FontSize = 13,
        Foreground = new SolidColorBrush(Colors.White),
        TextTrimming = TextTrimming.CharacterEllipsis,
        MaxLines = 1,
        MaxWidth = 300,
    };
    private readonly GradientStop _tint = new() { Offset = 1 };
    private readonly GradientStop _highlight = new();
    private readonly nint _hwnd;
    private readonly Border _label;
    private const double IconSize = 38;
    private const double Gap = 3;
    private readonly global::Windows.UI.ViewManagement.UISettings _settings = new();
    private readonly TranslateTransform _slide = new();
    private readonly System.Diagnostics.Stopwatch _transition = new();
    private Color _fromColor, _toColor;
    private double _fromWidth, _toWidth, _scale;
    private int _windowWidth;
    private string _nextText = "";
    private double _fromOpacity;

    internal StatusOverlay()
    {
        _text.RenderTransform = _slide;
        Closed += (_, _) => StopTransition();
        _hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
        var presenter = OverlappedPresenter.Create();
        presenter.IsResizable = presenter.IsMaximizable = presenter.IsMinimizable = false;
        presenter.SetBorderAndTitleBar(false, false);
        presenter.IsAlwaysOnTop = true;
        AppWindow.SetPresenter(presenter);
        AppWindow.IsShownInSwitchers = false;
        OverlayWindow.KeepRestored(AppWindow, presenter);
        OverlayWindow.RefuseCloseRequests(AppWindow);
        DispatcherQueue.EnsureSystemDispatcherQueue();
        SystemBackdrop = new ClearBackdrop();

        var disc = new Grid
        {
            Width = IconSize, Height = IconSize, CornerRadius = new CornerRadius(IconSize / 2),
            Background = new LinearGradientBrush
            {
                StartPoint = new(0.5, 0), EndPoint = new(0.5, 1),
                GradientStops = { _highlight, _tint },
            },
            BorderBrush = new SolidColorBrush(Color.FromArgb(95, 255, 255, 255)),
            BorderThickness = new Thickness(1),
        };
        var wave = new Microsoft.UI.Xaml.Shapes.Path
        {
            Stroke = new SolidColorBrush(Color.FromArgb(255, 14, 32, 50)),
            StrokeThickness = 3,
            StrokeStartLineCap = PenLineCap.Round, StrokeEndLineCap = PenLineCap.Round,
            HorizontalAlignment = HorizontalAlignment.Center, VerticalAlignment = VerticalAlignment.Center,
            Width = 24, Height = 14,
            Data = new PathGeometry
            {
                Figures = { new PathFigure
                {
                    StartPoint = new(3, 9),
                    Segments = { new BezierSegment { Point1 = new(10, 16), Point2 = new(14, -2), Point3 = new(21, 5) } },
                } },
            },
        };
        disc.Children.Add(wave);
        _label = new Border
        {
            Background = new SolidColorBrush(Color.FromArgb(214, 32, 34, 39)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(32, 255, 255, 255)),
            BorderThickness = new Thickness(1), CornerRadius = new CornerRadius(15),
            Padding = new Thickness(11, 4, 11, 5),
            HorizontalAlignment = HorizontalAlignment.Center, Child = _text,
        };
        Content = new StackPanel
        {
            Spacing = Gap, IsHitTestVisible = false, Children = { disc, _label },
        };

        // Suppress the compositor's rectangular outline, including when accent borders are enabled.
        uint noBorder = 0xfffffffe;
        DwmSetWindowAttribute(_hwnd, 34, ref noBorder, sizeof(uint));
        const int exStyle = -20;
        const long layered = 0x80000, transparent = 0x20, noActivate = 0x08000000, toolWindow = 0x80;
        var styles = GetWindowLongPtrW(_hwnd, exStyle).ToInt64();
        SetWindowLongPtrW(_hwnd, exStyle, (nint)(styles | layered | transparent | noActivate | toolWindow));
        if (!SetLayeredWindowAttributes(_hwnd, 0, 255, 2) || !SetWindowDisplayAffinity(_hwnd, 0x11))
            throw new InvalidOperationException("Could not configure the status overlay.");
    }

    internal void Update(WorkerState state)
    {
        if (state.Phase is "stopped" or "error" || state.Activity == "confirmation" ||
            (state.Mode == "user" && state.Phase != "stopping"))
        {
            StopTransition();
            AppWindow.Hide();
            return;
        }

        string text = state.Phase switch
        {
            "starting" => "Starting voice…",
            "stopping" => "Returning control…",
            _ when state.Activity == "acting" && !string.IsNullOrWhiteSpace(state.Detail) => state.Detail,
            _ => state.Label,
        };
        Color color = state.Phase == "stopping" ? Color.FromArgb(255, 245, 158, 11) : state.Activity switch
        {
            "listening" => Color.FromArgb(255, 45, 212, 191),
            "thinking" or "acting" => Color.FromArgb(255, 168, 85, 247),
            _ => Color.FromArgb(255, 56, 189, 248),
        };
        var display = DisplayArea.Primary.OuterBounds;
        double scale = GetDpiForWindow(_hwnd) / 96.0;
        int width = (int)Math.Ceiling(340 * scale);
        var bounds = new RectInt32(display.X + (display.Width - width) / 2,
            display.Y + (int)(12 * scale), width, (int)Math.Ceiling(84 * scale));
        if (AppWindow.Position.X != bounds.X || AppWindow.Position.Y != bounds.Y ||
            AppWindow.Size.Width != bounds.Width || AppWindow.Size.Height != bounds.Height)
            AppWindow.MoveAndResize(bounds);
        if (AppWindow.IsVisible && text == _nextText && color == _toColor && scale == _scale)
            return;

        StopTransition();
        _windowWidth = width;
        _scale = scale;
        _fromColor = _tint.Color;
        _toColor = color;
        _nextText = text;
        _fromOpacity = _text.Opacity;
        _fromWidth = _label.Width;
        // Measure the incoming label without displaying an intermediate frame.
        string previous = _text.Text;
        _text.Text = text;
        _label.Width = double.NaN;
        _label.Measure(new global::Windows.Foundation.Size(width / scale, double.PositiveInfinity));
        _toWidth = _label.DesiredSize.Width;
        if (!AppWindow.IsVisible || !_settings.AnimationsEnabled || !double.IsFinite(_fromWidth))
        {
            ApplyFrame(1);
            return;
        }

        _text.Text = previous;
        _label.Width = _fromWidth;
        _transition.Restart();
        CompositionTarget.Rendering += Animate;
    }

    private void Animate(object? sender, object args)
    {
        double progress = Math.Min(1, _transition.Elapsed.TotalMilliseconds / 180);
        if (progress >= 1)
            StopTransition();
        ApplyFrame(progress);
    }

    private void StopTransition()
    {
        if (!_transition.IsRunning)
            return;
        CompositionTarget.Rendering -= Animate;
        _transition.Stop();
    }

    private void ApplyFrame(double progress)
    {
        // Retarget from the displayed width and tint when tools finish in quick succession.
        double ease = progress * progress * (3 - 2 * progress);
        byte Mix(byte a, byte b) => (byte)Math.Round(a + (b - a) * ease);
        Color color = Color.FromArgb(255, Mix(_fromColor.R, _toColor.R),
            Mix(_fromColor.G, _toColor.G), Mix(_fromColor.B, _toColor.B));
        _tint.Color = color;
        _highlight.Color = Color.FromArgb(255, (byte)((color.R + 255) / 2),
            (byte)((color.G + 255) / 2), (byte)((color.B + 255) / 2));
        double labelWidth = progress >= 1 ? _toWidth : _fromWidth + (_toWidth - _fromWidth) * ease;
        _label.Width = labelWidth;
        if (progress < 0.35)
        {
            _text.Opacity = _fromOpacity * (1 - progress / 0.35);
            _slide.Y = -2 * progress / 0.35;
        }
        else
        {
            _text.Text = _nextText;
            double remaining = Math.Pow((1 - progress) / 0.65, 2);
            _text.Opacity = 1 - remaining;
            _slide.Y = 3 * remaining;
        }

        // The native window must track the animated label, including its rounded ends.
        if (!ApplyShape(_windowWidth, _scale, labelWidth))
        {
            StopTransition();
            AppWindow.Hide();
            return;
        }
        if (!AppWindow.IsVisible)
            AppWindow.Show(false);
    }

    private bool ApplyShape(int width, double scale, double logicalWidth)
    {
        int Px(double value) => (int)Math.Round(value * scale);
        int icon = Px(IconSize);
        int left = (width - icon) / 2;
        int top = Px(IconSize + Gap);
        int labelWidth = Px(logicalWidth);
        int height = Px(_label.DesiredSize.Height);
        int x = (width - labelWidth) / 2;
        if (height <= 0 || labelWidth <= 0)
            return false;

        // Stay inside the antialiased edge of the XAML shapes at fractional DPI.
        int inset = Math.Max(1, Px(1));
        nint region = CreateEllipticRgn(left + inset, 2 * inset, left + icon - inset, icon);
        nint caption = CreateRoundRectRgn(x + inset, top + 2 * inset, x + labelWidth - inset, top + height, height - 2 * inset, height - 2 * inset);
        try
        {
            const int union = 2;
            if (region == 0 || caption == 0 || CombineRgn(region, region, caption, union) == 0 ||
                SetWindowRgn(_hwnd, region, true) == 0)
                return false;
            region = 0; // Windows owns the region after a successful SetWindowRgn.
            return true;
        }
        finally
        {
            if (region != 0) DeleteObject(region);
            if (caption != 0) DeleteObject(caption);
        }
    }

    [DllImport("dwmapi.dll")] private static extern int DwmSetWindowAttribute(nint window, int attribute, ref uint value, int size);
    [DllImport("gdi32.dll")] private static extern nint CreateEllipticRgn(int left, int top, int right, int bottom);
    [DllImport("gdi32.dll")] private static extern nint CreateRoundRectRgn(int left, int top, int right, int bottom, int width, int height);
    [DllImport("gdi32.dll")] private static extern int CombineRgn(nint dest, nint first, nint second, int mode);
    [DllImport("gdi32.dll")] private static extern bool DeleteObject(nint handle);
    [DllImport("user32.dll")] private static extern int SetWindowRgn(nint window, nint region, bool redraw);

    private sealed class ClearBackdrop : SystemBackdrop
    {
        private readonly global::Windows.UI.Composition.Compositor _compositor = new();

        protected override void OnTargetConnected(ICompositionSupportsSystemBackdrop target, XamlRoot root)
        {
            base.OnTargetConnected(target, root);
            target.SystemBackdrop = _compositor.CreateColorBrush(Colors.Transparent);
        }

        protected override void OnTargetDisconnected(ICompositionSupportsSystemBackdrop target)
        {
            target.SystemBackdrop = null;
            base.OnTargetDisconnected(target);
        }
    }

    [DllImport("user32.dll")] private static extern uint GetDpiForWindow(nint window);
    [DllImport("user32.dll")] private static extern nint GetWindowLongPtrW(nint window, int index);
    [DllImport("user32.dll")] private static extern nint SetWindowLongPtrW(nint window, int index, nint value);
    [DllImport("user32.dll")] private static extern bool SetLayeredWindowAttributes(nint window, uint key, byte alpha, uint flags);
    [DllImport("user32.dll")] private static extern bool SetWindowDisplayAffinity(nint window, uint affinity);
}
