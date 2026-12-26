using System.Diagnostics;
using System.Runtime.InteropServices;
using Microsoft.UI;
using Microsoft.UI.Composition;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Text;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using Windows.Foundation;
using Windows.Graphics;
using Windows.UI;

namespace DeskSurf.Windows;

// Full-screen transparent, click-through, capture-excluded WinUI 3 overlay for
// freehand text, desktop annotations, and confirmation prompts.
internal sealed class DesktopOverlay : Window
{
    private const double FadeSeconds = 0.4;
    private const double WriteCps = 40.0;
    private const double CatchUpChars = 60.0;
    private const double SparkLife = 0.7;
    private const int MaxSparks = 160;
    private const double DimAlpha = 0.55;
    private const double PointerCycle = 2.4;
    private const double EnterSeconds = 0.24;
    private const double ExitSeconds = 0.28;
    private const double PosSmoothRate = 14.0;
    private const double SettleEps = 0.75;
    private const double FocusTtlSeconds = 6.0;
    private const double ConfirmFontSize = 20.0;
    private const double CaptionFontSize = 14.0;
    private const double InkFontSize = 28.0;
    private const int ReplyMaxLines = 4;
    private const int LabelMaxLines = 3;

    private static readonly Point[] CursorVertices =
    [
        new(0, 0), new(0, 17), new(4.5, 13), new(8, 21), new(11, 19.5), new(7.5, 12), new(13, 12),
    ];

    private readonly nint _hwnd;
    private readonly SubclassProc _subclass;
    private readonly nuint _subclassId = 1;
    private readonly Canvas _spotlightLayer = new() { IsHitTestVisible = false };
    private readonly Canvas _marksLayer = new() { IsHitTestVisible = false };
    private readonly Canvas _replyLayer = new() { IsHitTestVisible = false };
    private readonly Canvas _sparkLayer = new() { IsHitTestVisible = false };
    private readonly Canvas _captionLayer = new() { IsHitTestVisible = false };
    private readonly global::Windows.UI.ViewManagement.UISettings _uiSettings = new();
    private readonly DispatcherQueueTimer _wakeTimer;
    private readonly Stopwatch _clock = Stopwatch.StartNew();

    private readonly List<MarkVisual> _marks = [];
    private readonly List<SparkParticle> _sparks = [];
    private MarkVisual? _reply;
    private CaptionVisual? _caption;
    private (Point Pt, double At)? _lastFocus;

    private RectInt32 _monitorBounds;
    private double _scale = 1.0;
    private Size _screenDip = new(1920, 1080);
    private bool _rendering;
    private bool _closed;

    internal DesktopOverlay()
    {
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

        Grid root = new() { Background = null, IsHitTestVisible = false };
        root.Children.Add(_spotlightLayer);
        root.Children.Add(_marksLayer);
        root.Children.Add(_replyLayer);
        root.Children.Add(_sparkLayer);
        root.Children.Add(_captionLayer);
        Content = root;

        uint noBorder = 0xfffffffe;
        DwmSetWindowAttribute(_hwnd, 34, ref noBorder, sizeof(uint));

        var margins = new Margins { Left = -1, Right = -1, Top = -1, Bottom = -1 };
        DwmExtendFrameIntoClientArea(_hwnd, ref margins);

        const int exStyle = -20;
        const long layered = 0x80000, transparent = 0x20, noActivate = 0x08000000, toolWindow = 0x80;
        long styles = GetWindowLongPtrW(_hwnd, exStyle).ToInt64();
        SetWindowLongPtrW(_hwnd, exStyle, (nint)(styles | layered | transparent | noActivate | toolWindow));

        if (!SetLayeredWindowAttributes(_hwnd, 0, 255, 2) || !SetWindowDisplayAffinity(_hwnd, 0x11))
            throw new InvalidOperationException("Could not configure the desktop overlay.");

        _subclass = OnSubclassMessage;
        SetWindowSubclass(_hwnd, _subclass, _subclassId, 0);
        // Recalculate the client area through the subclass, without moving or activating the window.
        SetWindowPos(_hwnd, 0, 0, 0, 0, 0, 0x37);

        _wakeTimer = DispatcherQueue.CreateTimer();
        _wakeTimer.IsRepeating = false;
        _wakeTimer.Tick += (_, _) => EnsureLoop();

        Closed += (_, _) =>
        {
            _closed = true;
            StopLoop();
            _wakeTimer.Stop();
            RemoveWindowSubclass(_hwnd, _subclass, _subclassId);
        };

        SyncDisplayBounds();
        AppWindow.Hide();
    }

    internal void Apply(OverlayCommand command)
    {
        if (_closed)
            return;
        double now = _clock.Elapsed.TotalSeconds;
        SyncDisplayBounds();

        switch (command.Action)
        {
            case "text":
                HandleText(command, now);
                break;
            case "mark":
                HandleMark(command, now);
                break;
            case "clear_marks":
                foreach (MarkVisual mark in _marks)
                    mark.FadeOut(now);
                EnsureLoop();
                break;
            case "clear":
                foreach (MarkVisual mark in _marks)
                    mark.FadeOut(now);
                _reply?.FadeOut(now);
                RemoveCaption();
                EnsureLoop();
                break;
        }
    }

    internal void ClearAll()
    {
        if (_closed)
            return;
        StopLoop();
        _wakeTimer.Stop();
        foreach (MarkVisual mark in _marks)
            mark.Detach(_spotlightLayer, _marksLayer);
        _marks.Clear();
        _reply?.Detach(_spotlightLayer, _replyLayer);
        _reply = null;
        RemoveCaption();
        ClearSparks();
        _lastFocus = null;
        if (AppWindow.IsVisible)
            AppWindow.Hide();
    }

    private void HandleText(OverlayCommand cmd, double now)
    {
        if (string.IsNullOrEmpty(cmd.Text))
            return;
        int ms = Math.Max(1, cmd.Ms ?? 4000);
        double? ax = cmd.X.HasValue ? ToDipX(cmd.X.Value) : null;
        double? ay = cmd.Y.HasValue ? ToDipY(cmd.Y.Value) : null;
        OverlayAnchor anchor = OverlayAnchor.Parse(ax, ay, cmd.Anchor);
        OverlayCaptionKind kind = OverlayGeometry.ParseCaptionKind(cmd.Kind);
        Color? explicitColor = OverlayGeometry.ParseColor(cmd.Color);

        if (kind is OverlayCaptionKind.Reply or OverlayCaptionKind.Notice)
            SetReply(cmd.Text, ms, anchor, explicitColor, cmd.Luma, now);
        else
            SetCaption(cmd.Text, ms, anchor, kind, explicitColor, now);

        ShowWindowIfHidden();
        EnsureLoop();
    }

    private void HandleMark(OverlayCommand cmd, double now)
    {
        if (!OverlayGeometry.TryParseShape(cmd.Shape, out InkShape shape))
            return;
        int ms = Math.Max(1, cmd.Ms ?? 8000);
        List<Point> points = [];
        if (cmd.Points is not null)
        {
            foreach (int[] pair in cmd.Points)
            {
                if (pair.Length >= 2)
                    points.Add(new Point(ToDipX(pair[0]), ToDipY(pair[1])));
            }
        }
        if (points.Count > 0)
            _lastFocus = (points[0], now);

        Color? explicitColor = OverlayGeometry.ParseColor(cmd.Color);
        OverlayAnchor anchor = OverlayAnchor.Parse(null, null, cmd.Anchor);
        string? labelText = string.IsNullOrWhiteSpace(cmd.Label) ? null : cmd.Label;
        double until = now + ms / 1000.0;

        BuiltInk built = OverlayGeometry.BuildShape(shape, points, explicitColor, _screenDip);
        MarkVisual visual = new(built, labelText, explicitColor, anchor, LabelMaxLines, cmd.Luma, now, until);
        visual.Attach(_spotlightLayer, _marksLayer, _screenDip, CurrentCursorDip(), ActiveAvoidPoint(now));
        _marks.Add(visual);

        ShowWindowIfHidden();
        EnsureLoop();
    }

    private void SetReply(string text, int ms, OverlayAnchor anchor, Color? explicitColor, int[]? luma, double now)
    {
        double until = now + ms / 1000.0;
        if (_reply is not null && _reply.Until > now && _reply.Label is not null &&
            OverlayGeometry.IsStreamingContinuation(_reply.Label.FullText, text))
        {
            _reply.Until = until;
            _reply.UpdateLabel(text, explicitColor, luma, _replyLayer, _screenDip, CurrentCursorDip(), ActiveAvoidPoint(now));
            return;
        }

        _reply?.Detach(_spotlightLayer, _replyLayer);
        BuiltInk empty = OverlayGeometry.BuildShape(InkShape.Text, [], explicitColor, _screenDip);
        _reply = new MarkVisual(empty, text, explicitColor, anchor, ReplyMaxLines, luma, now, until);
        _reply.Attach(_spotlightLayer, _replyLayer, _screenDip, CurrentCursorDip(), ActiveAvoidPoint(now));
    }

    private void SetCaption(string text, int ms, OverlayAnchor anchor, OverlayCaptionKind kind, Color? explicitColor, double now)
    {
        double until = now + ms / 1000.0;
        if (anchor.Kind == OverlayAnchorKind.Point)
            _lastFocus = (new Point(anchor.X, anchor.Y), now);

        if (_caption is not null && _caption.Until > now && _caption.Kind == kind)
        {
            _caption.UpdateText(text, until, anchor, explicitColor, now, _screenDip);
            return;
        }

        RemoveCaption();
        _caption = new CaptionVisual(text, kind, anchor, explicitColor, now, until, _screenDip);
        _captionLayer.Children.Add(_caption.Root);
    }

    private void RemoveCaption()
    {
        if (_caption is null)
            return;
        _captionLayer.Children.Remove(_caption.Root);
        _caption = null;
    }

    private void ClearSparks()
    {
        _sparkLayer.Children.Clear();
        _sparks.Clear();
    }

    private void ShowWindowIfHidden()
    {
        if (!AppWindow.IsVisible)
            AppWindow.Show(false);
    }

    private void SyncDisplayBounds()
    {
        RectInt32 bounds = DisplayArea.Primary.OuterBounds;
        double scale = Math.Max(GetDpiForWindow(_hwnd) / 96.0, 1.0);
        if (bounds != _monitorBounds || Math.Abs(scale - _scale) > 0.001)
        {
            _monitorBounds = bounds;
            _scale = scale;
            _screenDip = new Size(bounds.Width / scale, bounds.Height / scale);
            AppWindow.MoveAndResize(bounds);
        }
    }

    private double ToDipX(int screenPx) => (screenPx - _monitorBounds.X) / _scale;
    private double ToDipY(int screenPx) => (screenPx - _monitorBounds.Y) / _scale;

    private Point? CurrentCursorDip() =>
        GetCursorPos(out WinPoint pt) ? new Point(ToDipX(pt.X), ToDipY(pt.Y)) : null;

    private Point? ActiveAvoidPoint(double now)
    {
        if (_lastFocus is { } f && now - f.At <= FocusTtlSeconds)
            return f.Pt;
        _lastFocus = null;
        return null;
    }

    private void EnsureLoop()
    {
        _wakeTimer.Stop();
        if (!_rendering)
        {
            _rendering = true;
            CompositionTarget.Rendering += OnRender;
        }
        Tick();
    }

    private void StopLoop()
    {
        if (!_rendering)
            return;
        CompositionTarget.Rendering -= OnRender;
        _rendering = false;
    }

    private void OnRender(object? sender, object args) => Tick();

    private void Tick()
    {
        if (_closed)
            return;
        double now = _clock.Elapsed.TotalSeconds;
        bool animations = _uiSettings.AnimationsEnabled;
        Point? cursor = CurrentCursorDip();
        Point? avoid = ActiveAvoidPoint(now);

        bool busy = false;
        double? nextWake = null;

        void ConsiderWake(double wakeAt)
        {
            if (wakeAt > now)
                nextWake = nextWake.HasValue ? Math.Min(nextWake.Value, wakeAt) : wakeAt;
        }

        for (int i = _marks.Count - 1; i >= 0; i--)
        {
            MarkVisual mark = _marks[i];
            if (mark.Until <= now)
            {
                mark.Detach(_spotlightLayer, _marksLayer);
                _marks.RemoveAt(i);
                continue;
            }
            if (mark.Step(now, animations, SpawnSparks))
                busy = true;
            else
                ConsiderWake(mark.FadeStart);
        }

        if (_reply is not null)
        {
            if (_reply.Until <= now)
            {
                _reply.Detach(_spotlightLayer, _replyLayer);
                _reply = null;
            }
            else if (_reply.Step(now, animations, SpawnSparks))
            {
                busy = true;
            }
            else
            {
                ConsiderWake(_reply.FadeStart);
            }
        }

        if (_caption is not null)
        {
            if (_caption.Until <= now)
            {
                RemoveCaption();
            }
            else
            {
                double? wakeIn = _caption.Step(now, animations, _screenDip, cursor, avoid);
                if (wakeIn is <= 0.02)
                    busy = true;
                else if (wakeIn is { } seconds)
                    ConsiderWake(now + seconds);
                else
                    ConsiderWake(_caption.FadeStart);
            }
        }

        // Update pen-tip sparks
        for (int i = _sparks.Count - 1; i >= 0; i--)
        {
            SparkParticle sp = _sparks[i];
            double u = (now - sp.Born) / SparkLife;
            if (u >= 1 || u < 0)
            {
                _sparkLayer.Children.Remove(sp.Element);
                _sparks.RemoveAt(i);
                continue;
            }
            sp.Update(now - sp.Born, u);
            busy = true;
        }

        bool hasContent = _marks.Count > 0 || _reply is not null || _caption is not null || _sparks.Count > 0;
        if (!hasContent)
        {
            StopLoop();
            _wakeTimer.Stop();
            if (AppWindow.IsVisible)
                AppWindow.Hide();
            return;
        }

        ShowWindowIfHidden();
        if (!busy)
        {
            StopLoop();
            if (nextWake.HasValue)
            {
                double delayMs = Math.Clamp((nextWake.Value - now) * 1000.0, 16, 60_000);
                _wakeTimer.Interval = TimeSpan.FromMilliseconds(delayMs);
                _wakeTimer.Start();
            }
        }
    }

    private void SpawnSparks(Point tip, int charIndex, double now)
    {
        for (int k = 0; k < 2; k++)
        {
            if (_sparks.Count >= MaxSparks)
                return;
            double ang = Hash01((uint)charIndex, (uint)k) * 2 * Math.PI;
            double v = 20 + 40 * Hash01((uint)charIndex, (uint)(k + 7));
            double dy = (Hash01((uint)charIndex, (uint)(k + 3)) - 0.5) * 14;
            var spark = new SparkParticle(tip.X, tip.Y + dy, Math.Cos(ang) * v, Math.Sin(ang) * v - 25, now);
            _sparks.Add(spark);
            _sparkLayer.Children.Add(spark.Element);
        }
    }

    private static double Hash01(uint i, uint k)
    {
        uint x = unchecked(i * 0x9E37_79B9u ^ k * 0x85EB_CA6Bu);
        x ^= x >> 15;
        x = unchecked(x * 0x2C1B_3C6Du);
        x ^= x >> 12;
        return (x & 0xFFFF) / 65535.0;
    }

    private nint OnSubclassMessage(nint hwnd, uint msg, nuint wParam, nint lParam, nuint id, nuint data)
    {
        const uint wmEraseBkgnd = 0x0014;
        const uint wmMouseActivate = 0x0021;
        const uint wmNcCalcSize = 0x0083;
        const uint wmDisplayChange = 0x007E;
        const uint wmDpiChanged = 0x02E0;
        const nint maNoActivate = 3;

        if (msg == wmEraseBkgnd)
        {
            if (GetClientRect(hwnd, out WinRect rc))
                FillRect((nint)wParam, ref rc, GetStockObject(4)); // BLACK_BRUSH -> alpha 0 under sheet of glass
            return 1;
        }
        // WinUI restores WS_DLGFRAME whenever it positions the window, which draws a line along the screen edge.
        // Claiming the whole window as client area leaves no frame to draw.
        if (msg == wmNcCalcSize && wParam != 0)
            return 0;
        if (msg == wmMouseActivate)
            return maNoActivate;
        if (msg is wmDisplayChange or wmDpiChanged)
            DispatcherQueue.TryEnqueue(SyncDisplayBounds);

        return DefSubclassProc(hwnd, msg, wParam, lParam);
    }

    private sealed class SparkParticle
    {
        private readonly double _x0, _y0, _vx, _vy;
        internal double Born { get; }
        internal Grid Element { get; }
        private readonly TranslateTransform _pos = new();
        private readonly ScaleTransform _scale = new();

        internal SparkParticle(double x, double y, double vx, double vy, double born)
        {
            _x0 = x; _y0 = y; _vx = vx; _vy = vy; Born = born;
            var glow = new Ellipse
            {
                Width = 14, Height = 14,
                Fill = new RadialGradientBrush
                {
                    GradientStops =
                    {
                        new GradientStop { Color = Color.FromArgb(165, 255, 200, 87), Offset = 0 },
                        new GradientStop { Color = Color.FromArgb(0, 255, 200, 87), Offset = 1 },
                    },
                },
            };
            var core = new Ellipse
            {
                Width = 5, Height = 5,
                Fill = new SolidColorBrush(Colors.White),
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Center,
            };
            var group = new TransformGroup();
            group.Children.Add(_scale);
            group.Children.Add(_pos);
            Element = new Grid
            {
                Width = 14, Height = 14,
                IsHitTestVisible = false,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = group,
                Children = { glow, core },
            };
            _pos.X = x - 7;
            _pos.Y = y - 7;
        }

        internal void Update(double dt, double u)
        {
            double x = _x0 + _vx * dt;
            double y = _y0 + _vy * dt + 40 * dt * dt;
            _pos.X = x - 7;
            _pos.Y = y - 7;
            double s = Math.Max(0.15, 1.0 - u);
            _scale.ScaleX = s;
            _scale.ScaleY = s;
            Element.Opacity = 1.0 - u;
        }
    }

    private sealed class StrokeVisual
    {
        internal StrokeSpec Spec { get; }
        internal Microsoft.UI.Xaml.Shapes.Path? HaloPath { get; }
        internal Microsoft.UI.Xaml.Shapes.Path MainPath { get; }
        private readonly PolyLineSegment _mainSeg = new();
        private readonly PathFigure _mainFig = new() { IsClosed = false, IsFilled = false };
        private readonly PolyLineSegment? _haloSeg;
        private readonly PathFigure? _haloFig;
        private bool _completed;

        internal StrokeVisual(StrokeSpec spec)
        {
            Spec = spec;
            _mainFig.Segments.Add(_mainSeg);
            MainPath = new Microsoft.UI.Xaml.Shapes.Path
            {
                Stroke = new SolidColorBrush(spec.Color),
                StrokeThickness = spec.Width,
                StrokeStartLineCap = PenLineCap.Round,
                StrokeEndLineCap = PenLineCap.Round,
                StrokeLineJoin = PenLineJoin.Round,
                Opacity = spec.Opacity,
                IsHitTestVisible = false,
                Data = new PathGeometry { Figures = { _mainFig } },
            };
            if (spec.Halo)
            {
                _haloSeg = new PolyLineSegment();
                _haloFig = new PathFigure { IsClosed = false, IsFilled = false };
                _haloFig.Segments.Add(_haloSeg);
                HaloPath = new Microsoft.UI.Xaml.Shapes.Path
                {
                    Stroke = new SolidColorBrush(OverlayGeometry.HaloFor(spec.Color)),
                    StrokeThickness = spec.Width + 5.5,
                    StrokeStartLineCap = PenLineCap.Round,
                    StrokeEndLineCap = PenLineCap.Round,
                    StrokeLineJoin = PenLineJoin.Round,
                    Opacity = spec.Opacity * 0.28,
                    IsHitTestVisible = false,
                    Data = new PathGeometry { Figures = { _haloFig } },
                };
            }
        }

        internal bool Step(double t, double alpha, bool animations)
        {
            double p = animations ? (t - Spec.StartTime) / Spec.Duration : 1.0;
            if (p <= 0)
            {
                MainPath.Visibility = Visibility.Collapsed;
                if (HaloPath is not null) HaloPath.Visibility = Visibility.Collapsed;
                return true;
            }
            MainPath.Visibility = Visibility.Visible;
            MainPath.Opacity = Spec.Opacity * alpha;
            if (HaloPath is not null)
            {
                HaloPath.Visibility = Visibility.Visible;
                HaloPath.Opacity = Spec.Opacity * 0.28 * alpha;
            }

            bool done = p >= 1.0;
            if (!_completed)
            {
                List<Point> pts = done
                    ? [.. Spec.Points]
                    : OverlayGeometry.TruncatePolyline(Spec.Points, Spec.TotalLength * OverlayGeometry.EaseInOut(p));
                ApplyPoints(_mainFig, _mainSeg, pts);
                if (_haloFig is not null && _haloSeg is not null)
                    ApplyPoints(_haloFig, _haloSeg, pts);
                if (done)
                    _completed = true;
            }
            return !done;
        }

        private static void ApplyPoints(PathFigure fig, PolyLineSegment seg, List<Point> pts)
        {
            if (pts.Count == 0)
                return;
            fig.StartPoint = pts[0];
            seg.Points.Clear();
            if (pts.Count == 1)
            {
                seg.Points.Add(new Point(pts[0].X + 0.1, pts[0].Y));
                return;
            }
            for (int i = 1; i < pts.Count; i++)
                seg.Points.Add(pts[i]);
        }
    }

    private sealed class SpotlightVisual
    {
        private readonly SpotlightSpec _spec;
        internal Microsoft.UI.Xaml.Shapes.Path Element { get; }

        internal SpotlightVisual(SpotlightSpec spec, Size screen)
        {
            _spec = spec;
            Rect c = spec.Cutout;
            double r = Math.Clamp(14, 0, Math.Min(c.Width, c.Height) / 2);

            PathFigure outer = new() { StartPoint = new Point(0, 0), IsClosed = true, IsFilled = true };
            outer.Segments.Add(new LineSegment { Point = new Point(screen.Width, 0) });
            outer.Segments.Add(new LineSegment { Point = new Point(screen.Width, screen.Height) });
            outer.Segments.Add(new LineSegment { Point = new Point(0, screen.Height) });

            PathFigure hole = RoundedRectFigure(c, r);
            PathGeometry geom = new() { FillRule = FillRule.EvenOdd };
            geom.Figures.Add(outer);
            geom.Figures.Add(hole);

            Element = new Microsoft.UI.Xaml.Shapes.Path
            {
                Fill = new SolidColorBrush(Colors.Black),
                Opacity = 0,
                IsHitTestVisible = false,
                Data = geom,
            };
        }

        internal bool Step(double t, double alpha, bool animations)
        {
            double p = animations ? (t - _spec.StartTime) / 0.4 : 1.0;
            Element.Opacity = OverlayGeometry.EaseOutCubic(p) * DimAlpha * alpha;
            return p < 1.0;
        }

        private static PathFigure RoundedRectFigure(Rect c, double r)
        {
            double x0 = c.X, y0 = c.Y, x1 = c.X + c.Width, y1 = c.Y + c.Height;
            PathFigure fig = new() { StartPoint = new Point(x0 + r, y0), IsClosed = true, IsFilled = true };
            fig.Segments.Add(new LineSegment { Point = new Point(x1 - r, y0) });
            if (r > 0) fig.Segments.Add(new ArcSegment { Point = new Point(x1, y0 + r), Size = new Size(r, r), SweepDirection = SweepDirection.Clockwise });
            fig.Segments.Add(new LineSegment { Point = new Point(x1, y1 - r) });
            if (r > 0) fig.Segments.Add(new ArcSegment { Point = new Point(x1 - r, y1), Size = new Size(r, r), SweepDirection = SweepDirection.Clockwise });
            fig.Segments.Add(new LineSegment { Point = new Point(x0 + r, y1) });
            if (r > 0) fig.Segments.Add(new ArcSegment { Point = new Point(x0, y1 - r), Size = new Size(r, r), SweepDirection = SweepDirection.Clockwise });
            fig.Segments.Add(new LineSegment { Point = new Point(x0, y0 + r) });
            if (r > 0) fig.Segments.Add(new ArcSegment { Point = new Point(x0 + r, y0), Size = new Size(r, r), SweepDirection = SweepDirection.Clockwise });
            return fig;
        }
    }

    private sealed class BadgeVisual
    {
        private readonly BadgeSpec _spec;
        private readonly ScaleTransform _scale = new() { ScaleX = 0.01, ScaleY = 0.01 };
        internal Grid Element { get; }

        internal BadgeVisual(BadgeSpec spec)
        {
            _spec = spec;
            double d = spec.Radius * 2 + 6;
            var shadow = new Ellipse
            {
                Width = spec.Radius * 2 + 4, Height = spec.Radius * 2 + 4,
                Fill = new SolidColorBrush(Color.FromArgb(64, 0, 0, 0)),
                RenderTransform = new TranslateTransform { Y = 2 },
            };
            var circle = new Border
            {
                Width = spec.Radius * 2 + 3, Height = spec.Radius * 2 + 3,
                CornerRadius = new CornerRadius(spec.Radius + 2),
                Background = new SolidColorBrush(spec.Color),
                BorderBrush = new SolidColorBrush(Colors.White),
                BorderThickness = new Thickness(1.5),
                Child = new TextBlock
                {
                    Text = spec.Number.ToString(),
                    FontFamily = new FontFamily("Segoe UI Variable"),
                    FontWeight = FontWeights.Bold,
                    FontSize = 14,
                    Foreground = new SolidColorBrush(Colors.White),
                    HorizontalAlignment = HorizontalAlignment.Center,
                    VerticalAlignment = VerticalAlignment.Center,
                },
            };
            Element = new Grid
            {
                Width = d, Height = d,
                IsHitTestVisible = false,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _scale,
                Children = { shadow, circle },
            };
            Canvas.SetLeft(Element, spec.Center.X - d / 2);
            Canvas.SetTop(Element, spec.Center.Y - d / 2);
        }

        internal bool Step(double t, double alpha, bool animations)
        {
            double p = animations ? (t - _spec.StartTime) / 0.35 : 1.0;
            if (p <= 0)
            {
                Element.Visibility = Visibility.Collapsed;
                return true;
            }
            Element.Visibility = Visibility.Visible;
            double s = p >= 1.0 ? 1.0 : OverlayGeometry.EaseOutBack(p);
            _scale.ScaleX = s;
            _scale.ScaleY = s;
            Element.Opacity = Math.Min(1.0, p) * alpha;
            return p < 1.0;
        }
    }

    private sealed class PointerVisual
    {
        private readonly PointerSpec _spec;
        private readonly Polygon _cursor;
        private readonly Ellipse _ripple;
        private readonly TranslateTransform _cursorMove = new();
        private readonly ScaleTransform _cursorScale = new();
        internal Grid Element { get; }

        internal PointerVisual(PointerSpec spec)
        {
            _spec = spec;
            var group = new TransformGroup();
            group.Children.Add(_cursorScale);
            group.Children.Add(_cursorMove);

            PointCollection pts = new();
            foreach (Point v in CursorVertices)
                pts.Add(v);
            _cursor = new Polygon
            {
                Points = pts,
                Fill = new SolidColorBrush(Colors.White),
                Stroke = new SolidColorBrush(spec.Color),
                StrokeThickness = 1.8,
                StrokeLineJoin = PenLineJoin.Round,
                RenderTransform = group,
                IsHitTestVisible = false,
            };
            _ripple = new Ellipse
            {
                Stroke = new SolidColorBrush(spec.Color),
                StrokeThickness = 2.5,
                Fill = null,
                Visibility = Visibility.Collapsed,
                IsHitTestVisible = false,
            };
            Element = new Grid { IsHitTestVisible = false, Children = { _ripple, _cursor } };
        }

        internal bool Step(double t, double alpha, bool animations)
        {
            double cyc = animations ? t % PointerCycle : 0.9;
            double vis = Math.Clamp(Math.Min(cyc / 0.15, (PointerCycle - cyc) / 0.3), 0, 1) * alpha;
            Point from = new(_spec.Target.X - 80, _spec.Target.Y + 60);
            Point pos = OverlayGeometry.Lerp(from, _spec.Target, OverlayGeometry.EaseInOut(cyc / 0.8));
            double press = cyc is >= 0.85 and <= 1.05 ? 0.85 : 1.0;
            double k = 1.3 * press;

            _cursorScale.ScaleX = k;
            _cursorScale.ScaleY = k;
            _cursorMove.X = pos.X;
            _cursorMove.Y = pos.Y;
            _cursor.Opacity = vis;

            if (cyc is >= 0.9 and <= 1.6)
            {
                double u = (cyc - 0.9) / 0.7;
                double r = 8 + 26 * u;
                _ripple.Width = r * 2;
                _ripple.Height = r * 2;
                _ripple.Margin = new Thickness(_spec.Target.X - r, _spec.Target.Y - r, 0, 0);
                _ripple.HorizontalAlignment = HorizontalAlignment.Left;
                _ripple.VerticalAlignment = VerticalAlignment.Top;
                _ripple.Opacity = (1 - u) * vis;
                _ripple.Visibility = Visibility.Visible;
            }
            else
            {
                _ripple.Visibility = Visibility.Collapsed;
            }
            return animations;
        }
    }

    private sealed class InkLabelVisual
    {
        internal string FullText { get; private set; }
        internal Canvas Container { get; } = new() { IsHitTestVisible = false };
        private readonly List<LineVisual> _lines = [];
        private readonly int _maxLines;
        private double _revealed;
        private double? _lastT;
        private int _totalChars;

        private sealed record LineVisual(Grid Root, RectangleGeometry Clip, double Left, double Top, double Width, double Height, int StartIndex, int Length);

        internal InkLabelVisual(
            string text, Color? explicitColor, int maxLines, int[]? luma,
            (Point At, LabelPlace Place)? labelAt, OverlayAnchor anchor,
            Size screen, Point? cursor, Point? avoid)
        {
            FullText = text;
            _maxLines = maxLines;
            Rebuild(text, explicitColor, luma, labelAt, anchor, screen, cursor, avoid);
        }

        internal void Extend(
            string text, Color? explicitColor, int[]? luma,
            (Point At, LabelPlace Place)? labelAt, OverlayAnchor anchor,
            Size screen, Point? cursor, Point? avoid)
        {
            FullText = text;
            Rebuild(text, explicitColor, luma, labelAt, anchor, screen, cursor, avoid);
        }

        private void Rebuild(
            string text, Color? explicitColor, int[]? luma,
            (Point At, LabelPlace Place)? labelAt, OverlayAnchor anchor,
            Size screen, Point? cursor, Point? avoid)
        {
            Container.Children.Clear();
            _lines.Clear();
            _totalChars = text.Length;
            if (string.IsNullOrWhiteSpace(text))
                return;

            double share = _maxLines == ReplyMaxLines ? 0.5 : 0.32;
            double maxW = Math.Max(screen.Width * share, 240);
            List<(int Start, int Length, string Slice, double Width, double Height)> wrapped = WrapText(text, maxW);
            int skip = Math.Max(0, wrapped.Count - _maxLines);
            var visible = wrapped.Skip(skip).ToList();
            if (visible.Count == 0)
                return;

            double step = InkFontSize * 1.25;
            double blockW = visible.Max(v => v.Width);
            double blockH = step * (visible.Count - 1) + visible[^1].Height;

            Point origin;
            if (labelAt is { } la)
            {
                origin = OverlayGeometry.PlaceLabel(la.At, la.Place, blockW, blockH, screen.Width, screen.Height);
            }
            else
            {
                Rect r = OverlayGeometry.ComputeTargetRect(screen.Width, screen.Height, blockW, blockH, anchor, OverlayCaptionKind.Reply, cursor, avoid);
                origin = new Point(r.X, r.Y);
            }

            for (int i = 0; i < visible.Count; i++)
            {
                var item = visible[i];
                double lx = origin.X + (blockW - item.Width) / 2;
                double ly = origin.Y + i * step;
                Color ink = explicitColor ?? OverlayGeometry.InkForBackdrop(
                    OverlayGeometry.SampleBackdropLuma(luma, new Rect(lx, ly, item.Width, item.Height), screen));
                Color halo = OverlayGeometry.HaloFor(ink);

                Grid lineGrid = BuildHandwritingLine(item.Slice, ink, halo);
                var clip = new RectangleGeometry { Rect = new Rect(0, 0, 0, item.Height + 16) };
                lineGrid.Clip = clip;
                Canvas.SetLeft(lineGrid, lx);
                Canvas.SetTop(lineGrid, ly);
                Container.Children.Add(lineGrid);
                _lines.Add(new LineVisual(lineGrid, clip, lx, ly, item.Width + 16, item.Height + 16, item.Start, item.Length));
            }
        }

        private static Grid BuildHandwritingLine(string slice, Color ink, Color halo)
        {
            FontFamily script = new("Segoe Script");
            Grid grid = new() { IsHitTestVisible = false, Padding = new Thickness(6, 2, 10, 4) };
            // Layered soft contrasting halo keeps Segoe Script legible on busy light or dark desktops.
            (double dx, double dy, double op)[] haloOffsets =
            [
                (-1.5, 0, 0.24), (1.5, 0, 0.24), (0, -1.5, 0.24), (0, 1.5, 0.24),
                (-2.4, -1.8, 0.14), (2.4, -1.8, 0.14), (-2.4, 1.8, 0.14), (2.4, 1.8, 0.14),
            ];
            var haloBrush = new SolidColorBrush(halo);
            foreach ((double dx, double dy, double op) in haloOffsets)
            {
                grid.Children.Add(new TextBlock
                {
                    Text = slice,
                    FontFamily = script,
                    FontSize = InkFontSize,
                    Foreground = haloBrush,
                    Opacity = op,
                    RenderTransform = new TranslateTransform { X = dx, Y = dy },
                });
            }
            grid.Children.Add(new TextBlock
            {
                Text = slice,
                FontFamily = script,
                FontSize = InkFontSize,
                Foreground = new SolidColorBrush(ink),
            });
            return grid;
        }

        private static List<(int Start, int Length, string Slice, double Width, double Height)> WrapText(string text, double maxW)
        {
            List<(int Start, int Length, string Slice, double Width, double Height)> result = [];
            FontFamily script = new("Segoe Script");
            TextBlock probe = new() { FontFamily = script, FontSize = InkFontSize };

            Size Measure(string s)
            {
                probe.Text = s;
                probe.Measure(new Size(double.PositiveInfinity, double.PositiveInfinity));
                return new Size(probe.DesiredSize.Width + 16, probe.DesiredSize.Height + 6);
            }

            int paraStart = 0;
            while (paraStart <= text.Length)
            {
                int nl = text.IndexOf('\n', paraStart);
                int paraEnd = nl < 0 ? text.Length : nl;
                int lineStart = paraStart, lineEnd = paraStart, i = paraStart;
                while (i < paraEnd)
                {
                    while (i < paraEnd && text[i] == ' ') i++;
                    if (i >= paraEnd) break;
                    int wordStart = i;
                    while (i < paraEnd && text[i] != ' ') i++;
                    if (lineEnd <= lineStart)
                    {
                        lineStart = wordStart;
                    }
                    else if (Measure(text[lineStart..i]).Width > maxW)
                    {
                        string slice = text[lineStart..lineEnd];
                        Size sz = Measure(slice);
                        result.Add((lineStart, slice.Length, slice, sz.Width, sz.Height));
                        lineStart = wordStart;
                    }
                    lineEnd = i;
                }
                if (lineEnd > lineStart)
                {
                    string slice = text[lineStart..lineEnd];
                    Size sz = Measure(slice);
                    result.Add((lineStart, slice.Length, slice, sz.Width, sz.Height));
                }
                if (nl < 0) break;
                paraStart = nl + 1;
            }
            return result;
        }

        internal bool Step(double t, double alpha, bool animations, Action<Point, int, double> spawnSparks)
        {
            Container.Opacity = alpha;
            if (_lines.Count == 0)
                return false;

            if (!animations)
            {
                _revealed = _totalChars;
                foreach (LineVisual line in _lines)
                    line.Clip.Rect = new Rect(0, 0, line.Width, line.Height);
                return false;
            }

            double dt = _lastT.HasValue ? Math.Max(0, t - _lastT.Value) : 0;
            _lastT = t;
            double first = _lines[0].StartIndex;
            double before = Math.Max(_revealed, first);
            double speed = _totalChars - before > CatchUpChars ? WriteCps * 3 : WriteCps;
            double after = Math.Min(before + dt * speed, _totalChars);

            int cStart = (int)Math.Floor(before);
            int cEnd = (int)Math.Floor(after);
            for (int c = cStart; c < cEnd; c++)
            {
                if (CharPosition(c) is { } tip)
                    spawnSparks(tip, c, t);
            }
            _revealed = after;

            foreach (LineVisual line in _lines)
            {
                double k = _revealed - line.StartIndex;
                double w = k <= 0
                    ? 0
                    : k >= line.Length
                        ? line.Width
                        : line.Width * (k / Math.Max(1, line.Length));
                line.Clip.Rect = new Rect(0, 0, w, line.Height);
            }
            return _revealed < _totalChars;
        }

        private Point? CharPosition(int index)
        {
            foreach (LineVisual line in _lines)
            {
                if (index >= line.StartIndex && index < line.StartIndex + line.Length)
                {
                    double frac = (index - line.StartIndex + 1.0) / Math.Max(1, line.Length);
                    return new Point(line.Left + line.Width * frac, line.Top + line.Height * 0.5);
                }
            }
            return null;
        }
    }

    private sealed class MarkVisual
    {
        private readonly BuiltInk _built;
        private readonly OverlayAnchor _anchor;
        private readonly int _maxLines;
        private readonly double _born;
        internal double Until { get; set; }
        internal double FadeStart => Math.Max(_born, Until - FadeSeconds);
        internal InkLabelVisual? Label { get; private set; }

        private readonly List<SpotlightVisual> _spotlights = [];
        private readonly List<StrokeVisual> _strokes = [];
        private readonly List<BadgeVisual> _badges = [];
        private readonly List<PointerVisual> _pointers = [];
        private string? _initialLabelText;
        private Color? _explicitColor;
        private int[]? _luma;

        internal MarkVisual(
            BuiltInk built, string? labelText, Color? explicitColor, OverlayAnchor anchor,
            int maxLines, int[]? luma, double born, double until)
        {
            _built = built;
            _initialLabelText = labelText;
            _explicitColor = explicitColor;
            _anchor = anchor;
            _maxLines = maxLines;
            _luma = luma;
            _born = born;
            Until = until;
        }

        internal void Attach(Canvas spotlightLayer, Canvas targetLayer, Size screen, Point? cursor, Point? avoid)
        {
            foreach (SpotlightSpec sp in _built.Spotlights)
            {
                var visual = new SpotlightVisual(sp, screen);
                _spotlights.Add(visual);
                spotlightLayer.Children.Add(visual.Element);
            }
            foreach (StrokeSpec st in _built.Strokes)
            {
                var visual = new StrokeVisual(st);
                _strokes.Add(visual);
                if (visual.HaloPath is not null) targetLayer.Children.Add(visual.HaloPath);
                targetLayer.Children.Add(visual.MainPath);
            }
            foreach (BadgeSpec b in _built.Badges)
            {
                var visual = new BadgeVisual(b);
                _badges.Add(visual);
                targetLayer.Children.Add(visual.Element);
            }
            foreach (PointerSpec p in _built.Pointers)
            {
                var visual = new PointerVisual(p);
                _pointers.Add(visual);
                targetLayer.Children.Add(visual.Element);
            }
            if (!string.IsNullOrWhiteSpace(_initialLabelText))
            {
                Label = new InkLabelVisual(_initialLabelText, _explicitColor, _maxLines, _luma, _built.LabelAt, _anchor, screen, cursor, avoid);
                targetLayer.Children.Add(Label.Container);
            }
        }

        internal void UpdateLabel(string text, Color? explicitColor, int[]? luma, Canvas targetLayer, Size screen, Point? cursor, Point? avoid)
        {
            _initialLabelText = text;
            _explicitColor = explicitColor;
            _luma = luma;
            if (Label is null)
            {
                Label = new InkLabelVisual(text, explicitColor, _maxLines, luma, _built.LabelAt, _anchor, screen, cursor, avoid);
                targetLayer.Children.Add(Label.Container);
            }
            else
            {
                Label.Extend(text, explicitColor, luma, _built.LabelAt, _anchor, screen, cursor, avoid);
            }
        }

        internal void Detach(Canvas spotlightLayer, Canvas targetLayer)
        {
            foreach (SpotlightVisual sp in _spotlights) spotlightLayer.Children.Remove(sp.Element);
            foreach (StrokeVisual st in _strokes)
            {
                if (st.HaloPath is not null) targetLayer.Children.Remove(st.HaloPath);
                targetLayer.Children.Remove(st.MainPath);
            }
            foreach (BadgeVisual b in _badges) targetLayer.Children.Remove(b.Element);
            foreach (PointerVisual p in _pointers) targetLayer.Children.Remove(p.Element);
            if (Label is not null) targetLayer.Children.Remove(Label.Container);
        }

        internal void FadeOut(double now)
        {
            double soon = now + FadeSeconds;
            if (Until > soon)
                Until = soon;
        }

        internal bool Step(double now, bool animations, Action<Point, int, double> spawnSparks)
        {
            double t = Math.Max(0, now - _born);
            double rem = Math.Max(0, Until - now);
            double alpha = animations ? OverlayGeometry.EaseOutCubic(rem / FadeSeconds) : 1.0;
            // Tick sets no timer once the fade has begun, so frames have to run until the mark is gone.
            bool busy = now >= FadeStart;

            foreach (SpotlightVisual sp in _spotlights)
                busy |= sp.Step(t, alpha, animations);
            foreach (StrokeVisual st in _strokes)
                busy |= st.Step(t, alpha, animations);
            foreach (BadgeVisual b in _badges)
                busy |= b.Step(t, alpha, animations);
            foreach (PointerVisual p in _pointers)
                busy |= p.Step(t, alpha, animations);

            if (Label is not null)
            {
                if (!animations || t >= _built.EndTime)
                {
                    Label.Container.Visibility = Visibility.Visible;
                    busy |= Label.Step(Math.Max(0, t - _built.EndTime), alpha, animations, (pt, idx, _) => spawnSparks(pt, idx, now));
                }
                else
                {
                    Label.Container.Visibility = Visibility.Collapsed;
                    busy = true;
                }
            }
            return busy;
        }
    }

    private sealed class CaptionVisual
    {
        internal OverlayCaptionKind Kind { get; }
        internal Grid Root { get; }
        internal double Until { get; private set; }
        internal double FadeStart => Math.Max(_born, Until - ExitSeconds);

        private readonly Border _pill;
        private readonly TextBlock _text;
        private readonly Ellipse? _dotHalo;
        private readonly Ellipse? _dotCore;
        private readonly ScaleTransform _scale = new() { ScaleX = 1, ScaleY = 1 };
        private readonly double _born;
        private OverlayAnchor _anchor;
        private double _lastFrame;
        private double? _curCx, _curCy;

        internal CaptionVisual(
            string text, OverlayCaptionKind kind, OverlayAnchor anchor,
            Color? explicitColor, double born, double until, Size screen)
        {
            Kind = kind;
            _anchor = anchor;
            _born = born;
            _lastFrame = born;
            Until = until;

            bool isConfirm = kind == OverlayCaptionKind.Confirm;
            (Color topBg, Color botBg, Color border, Color defaultText) = kind switch
            {
                OverlayCaptionKind.Confirm => (
                    Color.FromArgb(240, 34, 21, 15),
                    Color.FromArgb(240, 18, 13, 11),
                    Color.FromArgb(156, 251, 146, 60),
                    Color.FromArgb(255, 255, 247, 237)),
                OverlayCaptionKind.User => (
                    Color.FromArgb(224, 20, 23, 30),
                    Color.FromArgb(224, 12, 14, 19),
                    Color.FromArgb(44, 226, 232, 240),
                    Color.FromArgb(255, 226, 232, 240)),
                OverlayCaptionKind.Status => (
                    Color.FromArgb(214, 47, 49, 55),
                    Color.FromArgb(214, 29, 31, 36),
                    Color.FromArgb(38, 255, 255, 255),
                    Color.FromArgb(255, 248, 250, 252)),
                _ => (
                    Color.FromArgb(242, 17, 18, 22),
                    Color.FromArgb(242, 10, 11, 14),
                    Color.FromArgb(48, 255, 255, 255),
                    Color.FromArgb(255, 248, 250, 252)),
            };

            double maxTextW = Math.Max(240, screen.Width * 0.6 - (isConfirm ? 64 : 32));
            _text = new TextBlock
            {
                Text = text,
                FontFamily = new FontFamily("Segoe UI Variable"),
                FontWeight = FontWeights.SemiBold,
                FontSize = isConfirm ? ConfirmFontSize : CaptionFontSize,
                Foreground = new SolidColorBrush(explicitColor ?? defaultText),
                TextWrapping = TextWrapping.Wrap,
                MaxWidth = maxTextW,
                VerticalAlignment = VerticalAlignment.Center,
            };

            StackPanel row = new()
            {
                Orientation = Orientation.Horizontal,
                Spacing = isConfirm ? 12 : 0,
                VerticalAlignment = VerticalAlignment.Center,
            };

            if (isConfirm)
            {
                Color amber = Color.FromArgb(255, 251, 146, 60);
                _dotHalo = new Ellipse
                {
                    Width = 22, Height = 22,
                    Fill = new RadialGradientBrush
                    {
                        GradientStops =
                        {
                            new GradientStop { Color = Color.FromArgb(140, amber.R, amber.G, amber.B), Offset = 0 },
                            new GradientStop { Color = Color.FromArgb(0, amber.R, amber.G, amber.B), Offset = 1 },
                        },
                    },
                };
                _dotCore = new Ellipse
                {
                    Width = 10, Height = 10,
                    Fill = new SolidColorBrush(amber),
                    HorizontalAlignment = HorizontalAlignment.Center,
                    VerticalAlignment = VerticalAlignment.Center,
                };
                row.Children.Add(new Grid
                {
                    Width = 22, Height = 22,
                    VerticalAlignment = VerticalAlignment.Center,
                    Children = { _dotHalo, _dotCore },
                });
            }
            row.Children.Add(_text);

            _pill = new Border
            {
                Background = new LinearGradientBrush
                {
                    StartPoint = new Point(0.5, 0),
                    EndPoint = new Point(0.5, 1),
                    GradientStops =
                    {
                        new GradientStop { Color = topBg, Offset = 0 },
                        new GradientStop { Color = botBg, Offset = 1 },
                    },
                },
                BorderBrush = new SolidColorBrush(border),
                BorderThickness = new Thickness(isConfirm ? 1.5 : 1),
                CornerRadius = new CornerRadius(isConfirm ? 22 : 16),
                Padding = isConfirm ? new Thickness(18, 12, 22, 12) : new Thickness(14, 7, 14, 8),
                Child = row,
            };

            // Soft layered drop shadow behind the glass pill.
            var shadow = new Border
            {
                Background = new SolidColorBrush(Color.FromArgb(90, 0, 0, 0)),
                CornerRadius = _pill.CornerRadius,
                Margin = new Thickness(-3, 4, -3, -5),
            };

            Root = new Grid
            {
                IsHitTestVisible = false,
                RenderTransformOrigin = new Point(0.5, 0.5),
                RenderTransform = _scale,
                Children = { shadow, _pill },
            };
        }

        internal void UpdateText(string text, double until, OverlayAnchor anchor, Color? explicitColor, double now, Size screen)
        {
            _text.Text = text;
            _text.MaxWidth = Math.Max(240, screen.Width * 0.6 - (Kind == OverlayCaptionKind.Confirm ? 64 : 32));
            if (explicitColor is { } c)
                _text.Foreground = new SolidColorBrush(c);
            _anchor = anchor;
            Until = until;
            _lastFrame = now;
        }

        internal double? Step(double now, bool animations, Size screen, Point? cursor, Point? avoid)
        {
            Root.Measure(new Size(screen.Width - 2 * OverlayGeometry.EdgeMargin, screen.Height * 0.5));
            double w = Math.Max(1, Root.DesiredSize.Width);
            double h = Math.Max(1, Root.DesiredSize.Height);
            Rect target = OverlayGeometry.ComputeTargetRect(screen.Width, screen.Height, w, h, _anchor, Kind, cursor, avoid);
            double targetCx = target.X + w / 2;
            double targetCy = target.Y + h / 2;

            double dt = Math.Clamp(now - _lastFrame, 0, 0.1);
            _lastFrame = now;

            bool moving = false;
            if (_curCx.HasValue && _curCy.HasValue && animations)
            {
                double f = 1 - Math.Exp(-dt * PosSmoothRate);
                double ncx = _curCx.Value + (targetCx - _curCx.Value) * f;
                double ncy = _curCy.Value + (targetCy - _curCy.Value) * f;
                moving = Math.Abs(targetCx - ncx) > SettleEps || Math.Abs(targetCy - ncy) > SettleEps;
                _curCx = moving ? ncx : targetCx;
                _curCy = moving ? ncy : targetCy;
            }
            else
            {
                _curCx = targetCx;
                _curCy = targetCy;
            }

            double age = Math.Max(0, now - _born);
            double rem = Math.Max(0, Until - now);
            double enter = animations ? OverlayGeometry.EaseOutCubic(age / EnterSeconds) : 1.0;
            double exit = animations && rem < ExitSeconds ? 1.0 - OverlayGeometry.EaseInCubic((ExitSeconds - rem) / ExitSeconds) : 1.0;
            double alpha = Math.Clamp(enter * exit, 0, 1);

            double dir = _curCy.Value < screen.Height * 0.45 ? -1 : 1;
            double slideY = animations ? (1 - enter) * 10 * dir + (1 - exit) * -6 * dir : 0;

            Canvas.SetLeft(Root, _curCx.Value - w / 2);
            Canvas.SetTop(Root, _curCy.Value - h / 2 + slideY);
            Root.Opacity = alpha;
            double sc = animations ? 0.94 + 0.06 * alpha : 1.0;
            _scale.ScaleX = sc;
            _scale.ScaleY = sc;

            if (_dotHalo is not null && _dotCore is not null)
            {
                double pulse = animations ? 0.5 + 0.5 * Math.Sin(age * 4.5 + Math.PI * 0.5) : 1.0;
                _dotHalo.Opacity = 0.45 + 0.55 * pulse;
                _dotCore.Opacity = 0.75 + 0.25 * pulse;
            }

            if (now >= FadeStart || (animations && (age < EnterSeconds || moving)))
                return 0.016;
            if (animations && (Kind == OverlayCaptionKind.Confirm || _anchor.Kind is OverlayAnchorKind.Auto or OverlayAnchorKind.NearCursor))
                return Math.Min(0.1, Math.Max(0.016, rem - ExitSeconds));
            return null;
        }
    }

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

    [UnmanagedFunctionPointer(CallingConvention.Winapi)]
    private delegate nint SubclassProc(nint hwnd, uint msg, nuint wParam, nint lParam, nuint id, nuint data);

    [StructLayout(LayoutKind.Sequential)]
    private struct Margins { public int Left, Right, Top, Bottom; }

    [StructLayout(LayoutKind.Sequential)]
    private struct WinPoint { public int X, Y; }

    [StructLayout(LayoutKind.Sequential)]
    private struct WinRect { public int Left, Top, Right, Bottom; }

    [DllImport("dwmapi.dll")] private static extern int DwmSetWindowAttribute(nint window, int attribute, ref uint value, int size);
    [DllImport("dwmapi.dll")] private static extern int DwmExtendFrameIntoClientArea(nint window, ref Margins margins);
    [DllImport("comctl32.dll")] private static extern bool SetWindowSubclass(nint window, SubclassProc proc, nuint id, nuint data);
    [DllImport("comctl32.dll")] private static extern bool RemoveWindowSubclass(nint window, SubclassProc proc, nuint id);
    [DllImport("comctl32.dll")] private static extern nint DefSubclassProc(nint window, uint msg, nuint wParam, nint lParam);
    [DllImport("gdi32.dll")] private static extern nint GetStockObject(int index);
    [DllImport("user32.dll")] private static extern bool GetClientRect(nint window, out WinRect rect);
    [DllImport("user32.dll")] private static extern int FillRect(nint dc, ref WinRect rect, nint brush);
    [DllImport("user32.dll")] private static extern bool GetCursorPos(out WinPoint point);
    [DllImport("user32.dll")] private static extern uint GetDpiForWindow(nint window);
    [DllImport("user32.dll")] private static extern nint GetWindowLongPtrW(nint window, int index);
    [DllImport("user32.dll")] private static extern nint SetWindowLongPtrW(nint window, int index, nint value);
    [DllImport("user32.dll")] private static extern bool SetLayeredWindowAttributes(nint window, uint key, byte alpha, uint flags);
    [DllImport("user32.dll")] private static extern bool SetWindowPos(nint window, nint after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] private static extern bool SetWindowDisplayAffinity(nint window, uint affinity);
}
