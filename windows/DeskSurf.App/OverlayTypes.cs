using Microsoft.UI.Windowing;
using Windows.Foundation;
using Windows.UI;

namespace DeskSurf.Windows;

internal sealed record OverlayCommand(
    string Action,
    string? Text = null,
    int? Ms = null,
    int? X = null,
    int? Y = null,
    string? Anchor = null,
    string? Kind = null,
    string? Color = null,
    string? Shape = null,
    int[][]? Points = null,
    string? Label = null,
    int[]? Luma = null);

internal enum OverlayAnchorKind
{
    Auto,
    Point,
    Top,
    Bottom,
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    NearCursor,
}

internal readonly record struct OverlayAnchor(OverlayAnchorKind Kind, double X = 0, double Y = 0)
{
    internal static OverlayAnchor Parse(double? x, double? y, string? anchor)
    {
        if (x.HasValue && y.HasValue)
            return new(OverlayAnchorKind.Point, x.Value, y.Value);
        return (anchor ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "top" or "top-center" => new(OverlayAnchorKind.Top),
            "bottom" or "bottom-center" => new(OverlayAnchorKind.Bottom),
            "center" => new(OverlayAnchorKind.Center),
            "top-left" => new(OverlayAnchorKind.TopLeft),
            "top-right" => new(OverlayAnchorKind.TopRight),
            "bottom-left" => new(OverlayAnchorKind.BottomLeft),
            "bottom-right" => new(OverlayAnchorKind.BottomRight),
            "near-cursor" or "cursor" => new(OverlayAnchorKind.NearCursor),
            _ => new(OverlayAnchorKind.Auto),
        };
    }
}

internal static class OverlayWindow
{
    // Win+D minimizes overlays too, which shrinks the window until only a corner of its content shows.
    internal static void KeepRestored(AppWindow window, OverlappedPresenter presenter) =>
        window.Changed += (_, _) =>
        {
            if (window.IsVisible && presenter.State == OverlappedPresenterState.Minimized)
                presenter.Restore(false);
        };

    // A close request from outside ("close this window", taskkill) would destroy the overlay for good, and with it every
    // confirmation prompt, while the agent carries on. Quitting closes the window itself, which does not ask here.
    internal static void RefuseCloseRequests(AppWindow window) =>
        window.Closing += (_, args) => args.Cancel = true;
}

internal enum OverlayCaptionKind
{
    Reply,
    Status,
    User,
    Confirm,
    Notice,
}

internal enum InkShape
{
    Text,
    Circle,
    Arrow,
    Underline,
    Box,
    Highlight,
    Spotlight,
    Steps,
    Pointer,
    Tick,
    Cross,
    Bracket,
    Freehand,
}

internal enum LabelPlace
{
    Above,
    Below,
    Right,
}

internal sealed record StrokeSpec(
    Point[] Points,
    double Width,
    Color Color,
    double Opacity,
    bool Halo,
    double StartTime,
    double Duration,
    double TotalLength);

internal sealed record SpotlightSpec(Rect Cutout, double StartTime);

internal sealed record BadgeSpec(Point Center, double Radius, Color Color, int Number, double StartTime);

internal sealed record PointerSpec(Point Target, Color Color);

internal sealed record BuiltInk(
    IReadOnlyList<StrokeSpec> Strokes,
    IReadOnlyList<SpotlightSpec> Spotlights,
    IReadOnlyList<BadgeSpec> Badges,
    IReadOnlyList<PointerSpec> Pointers,
    (Point At, LabelPlace Place)? LabelAt,
    double EndTime);

internal static class OverlayGeometry
{
    internal const int LumaCols = 16;
    internal const int LumaRows = 9;
    internal const double EdgeMargin = 36;
    internal const double TopMargin = 52;
    internal const double BottomMargin = 80;
    internal const double PointGap = 36;
    internal const double AvoidPad = 44;
    internal const double PenSpeed = 1100;
    internal const double StepStagger = 0.25;
    internal const double LightBackdropThreshold = 0.55;

    internal static readonly Color DarkInk = Color.FromArgb(255, 28, 28, 34);
    internal static readonly Color LightInk = Color.FromArgb(255, 252, 250, 245);

    internal static OverlayCaptionKind ParseCaptionKind(string? kind) =>
        (kind ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "status" or "thinking" or "working" => OverlayCaptionKind.Status,
            "user" or "heard" or "speech" => OverlayCaptionKind.User,
            "confirm" or "confirmation" => OverlayCaptionKind.Confirm,
            "notice" or "system" => OverlayCaptionKind.Notice,
            _ => OverlayCaptionKind.Reply,
        };

    internal static bool TryParseShape(string? raw, out InkShape shape)
    {
        switch ((raw ?? string.Empty).Trim().ToLowerInvariant())
        {
            case "text": shape = InkShape.Text; return true;
            case "circle": shape = InkShape.Circle; return true;
            case "arrow": shape = InkShape.Arrow; return true;
            case "underline": shape = InkShape.Underline; return true;
            case "box": shape = InkShape.Box; return true;
            case "highlight": shape = InkShape.Highlight; return true;
            case "spotlight": shape = InkShape.Spotlight; return true;
            case "steps": shape = InkShape.Steps; return true;
            case "pointer": shape = InkShape.Pointer; return true;
            case "tick": shape = InkShape.Tick; return true;
            case "cross": shape = InkShape.Cross; return true;
            case "bracket": shape = InkShape.Bracket; return true;
            case "freehand": shape = InkShape.Freehand; return true;
            default: shape = default; return false;
        }
    }

    internal static Color DefaultShapeColor(InkShape shape) => shape switch
    {
        InkShape.Underline => Color.FromArgb(255, 255, 183, 3),
        InkShape.Highlight => Color.FromArgb(255, 255, 224, 102),
        InkShape.Box => Color.FromArgb(255, 42, 157, 143),
        InkShape.Tick => Color.FromArgb(255, 46, 160, 67),
        InkShape.Bracket => Color.FromArgb(255, 124, 92, 196),
        _ => Color.FromArgb(255, 230, 57, 70),
    };

    internal static Color? ParseColor(string? raw)
    {
        if (string.IsNullOrWhiteSpace(raw))
            return null;
        string s = raw.Trim();
        if (s.Length == 7 && s[0] == '#' &&
            byte.TryParse(s.AsSpan(1, 2), System.Globalization.NumberStyles.HexNumber, null, out byte r) &&
            byte.TryParse(s.AsSpan(3, 2), System.Globalization.NumberStyles.HexNumber, null, out byte g) &&
            byte.TryParse(s.AsSpan(5, 2), System.Globalization.NumberStyles.HexNumber, null, out byte b))
        {
            return Color.FromArgb(255, r, g, b);
        }
        return s.ToLowerInvariant() switch
        {
            "red" => Color.FromArgb(255, 248, 81, 73),
            "orange" or "amber" => Color.FromArgb(255, 251, 146, 60),
            "yellow" => Color.FromArgb(255, 250, 204, 21),
            "green" => Color.FromArgb(255, 74, 222, 128),
            "blue" or "cyan" or "sky" => Color.FromArgb(255, 56, 189, 248),
            "purple" or "violet" => Color.FromArgb(255, 192, 132, 252),
            "pink" => Color.FromArgb(255, 244, 114, 182),
            "white" => Color.FromArgb(255, 255, 255, 255),
            "black" => Color.FromArgb(255, 28, 28, 34),
            _ => null,
        };
    }

    internal static double Luma(Color c) => (0.2126 * c.R + 0.7152 * c.G + 0.0722 * c.B) / 255.0;

    internal static Color HaloFor(Color c) => Luma(c) > 0.6
        ? Color.FromArgb(255, 18, 18, 22)
        : Color.FromArgb(255, 255, 255, 255);

    internal static Color InkForBackdrop(double? backdropLuma) =>
        backdropLuma is > LightBackdropThreshold ? DarkInk : LightInk;

    internal static double? SampleBackdropLuma(int[]? grid, Rect rect, Size screen)
    {
        if (grid is null || grid.Length < LumaCols * LumaRows || screen.Width <= 0 || screen.Height <= 0)
            return null;
        int c0 = Math.Clamp((int)(rect.X / screen.Width * LumaCols), 0, LumaCols - 1);
        int c1 = Math.Clamp((int)((rect.X + rect.Width) / screen.Width * LumaCols), c0, LumaCols - 1);
        int r0 = Math.Clamp((int)(rect.Y / screen.Height * LumaRows), 0, LumaRows - 1);
        int r1 = Math.Clamp((int)((rect.Y + rect.Height) / screen.Height * LumaRows), r0, LumaRows - 1);
        double sum = 0;
        int count = 0;
        for (int r = r0; r <= r1; r++)
        {
            for (int c = c0; c <= c1; c++)
            {
                sum += grid[r * LumaCols + c];
                count++;
            }
        }
        return count > 0 ? sum / count / 255.0 : null;
    }

    internal static double EaseOutCubic(double t)
    {
        double c = Math.Clamp(t, 0, 1);
        double inv = 1 - c;
        return 1 - inv * inv * inv;
    }

    internal static double EaseInCubic(double t)
    {
        double c = Math.Clamp(t, 0, 1);
        return c * c * c;
    }

    internal static double EaseInOut(double t)
    {
        double c = Math.Clamp(t, 0, 1);
        return c * c * (3 - 2 * c);
    }

    internal static double EaseOutBack(double t)
    {
        double c = Math.Clamp(t, 0, 1) - 1;
        return 1 + 2.2 * c * c * c + 1.2 * c * c;
    }

    internal static bool IsStreamingContinuation(string prev, string next)
    {
        if (string.IsNullOrEmpty(prev) || string.IsNullOrEmpty(next))
            return false;
        return next.StartsWith(prev, StringComparison.Ordinal) || prev.StartsWith(next, StringComparison.Ordinal);
    }

    private enum Zone { Top, UpperCenter, Bottom, Center, TopLeft, TopRight, BottomLeft, BottomRight }

    private static Rect FromCenter(double cx, double cy, double w, double h, double sw, double sh)
    {
        double maxL = Math.Max(EdgeMargin, sw - EdgeMargin - w);
        double maxT = Math.Max(EdgeMargin, sh - EdgeMargin - h);
        double left = Math.Clamp(cx - w / 2, Math.Min(EdgeMargin, maxL), maxL);
        double top = Math.Clamp(cy - h / 2, Math.Min(EdgeMargin, maxT), maxT);
        return new Rect(left, top, Math.Min(w, sw - left), Math.Min(h, sh - top));
    }

    private static bool ContainsPadded(Rect r, Point pt, double pad) =>
        pt.X >= r.X - pad && pt.X <= r.X + r.Width + pad &&
        pt.Y >= r.Y - pad && pt.Y <= r.Y + r.Height + pad;

    private static Rect ZoneRect(Zone zone, double w, double h, double sw, double sh)
    {
        double cx = zone switch
        {
            Zone.TopLeft or Zone.BottomLeft => EdgeMargin + w / 2,
            Zone.TopRight or Zone.BottomRight => sw - EdgeMargin - w / 2,
            _ => sw / 2,
        };
        double cy = zone switch
        {
            Zone.Top or Zone.TopLeft or Zone.TopRight => TopMargin + h / 2,
            Zone.UpperCenter => Math.Max(sh * 0.22, TopMargin + h / 2),
            Zone.Center => sh / 2,
            Zone.Bottom or Zone.BottomLeft or Zone.BottomRight => sh - BottomMargin - h / 2,
            _ => sh / 2,
        };
        return FromCenter(cx, cy, w, h, sw, sh);
    }

    private static Rect PointRect(double px, double py, double w, double h, double sw, double sh, Point? cursor)
    {
        double aboveCy = py - PointGap - h / 2;
        double belowCy = py + PointGap + h / 2;
        bool fitsAbove = py - PointGap - h >= TopMargin;
        bool fitsBelow = py + PointGap + h <= sh - EdgeMargin;
        Rect primary = fitsAbove
            ? FromCenter(px, aboveCy, w, h, sw, sh)
            : fitsBelow
                ? FromCenter(px, belowCy, w, h, sw, sh)
                : FromCenter(px, aboveCy, w, h, sw, sh);
        if (cursor is { } c && ContainsPadded(primary, c, 16))
        {
            Rect alt = fitsAbove && fitsBelow
                ? FromCenter(px, belowCy, w, h, sw, sh)
                : FromCenter(px, aboveCy, w, h, sw, sh);
            if (!ContainsPadded(alt, c, 16))
                return alt;
        }
        return primary;
    }

    internal static Rect ComputeTargetRect(
        double sw, double sh, double w, double h,
        OverlayAnchor anchor, OverlayCaptionKind kind,
        Point? cursor, Point? avoidPoint)
    {
        switch (anchor.Kind)
        {
            case OverlayAnchorKind.Point: return PointRect(anchor.X, anchor.Y, w, h, sw, sh, cursor);
            case OverlayAnchorKind.NearCursor:
                return cursor is { } c ? PointRect(c.X, c.Y, w, h, sw, sh, null) : ZoneRect(Zone.Top, w, h, sw, sh);
            case OverlayAnchorKind.Top: return ZoneRect(Zone.Top, w, h, sw, sh);
            case OverlayAnchorKind.Bottom: return ZoneRect(Zone.Bottom, w, h, sw, sh);
            case OverlayAnchorKind.Center: return ZoneRect(Zone.Center, w, h, sw, sh);
            case OverlayAnchorKind.TopLeft: return ZoneRect(Zone.TopLeft, w, h, sw, sh);
            case OverlayAnchorKind.TopRight: return ZoneRect(Zone.TopRight, w, h, sw, sh);
            case OverlayAnchorKind.BottomLeft: return ZoneRect(Zone.BottomLeft, w, h, sw, sh);
            case OverlayAnchorKind.BottomRight: return ZoneRect(Zone.BottomRight, w, h, sw, sh);
            default:
                Zone[] candidates = kind switch
                {
                    OverlayCaptionKind.Status => [Zone.Top, Zone.TopRight, Zone.TopLeft, Zone.Bottom],
                    OverlayCaptionKind.Confirm => [Zone.UpperCenter, Zone.Bottom, Zone.Top],
                    OverlayCaptionKind.User => [Zone.Bottom, Zone.Top, Zone.BottomLeft, Zone.BottomRight],
                    _ => [Zone.Bottom, Zone.Top, Zone.TopRight, Zone.BottomRight, Zone.TopLeft, Zone.BottomLeft],
                };
                foreach (Zone z in candidates)
                {
                    Rect r = ZoneRect(z, w, h, sw, sh);
                    bool hitsCursor = cursor is { } curPt && ContainsPadded(r, curPt, AvoidPad);
                    bool hitsFocus = avoidPoint is { } f && ContainsPadded(r, f, AvoidPad);
                    if (!hitsCursor && !hitsFocus)
                        return r;
                }
                if (cursor is { } cur)
                {
                    foreach (Zone z in candidates)
                    {
                        Rect r = ZoneRect(z, w, h, sw, sh);
                        if (!ContainsPadded(r, cur, AvoidPad / 2))
                            return r;
                    }
                }
                return ZoneRect(candidates[0], w, h, sw, sh);
        }
    }

    internal static Point PlaceLabel(Point at, LabelPlace place, double w, double h, double sw, double sh)
    {
        const double gap = 10;
        double left, top;
        if (place == LabelPlace.Above && at.Y - gap - h >= EdgeMargin)
        {
            left = at.X - w / 2;
            top = at.Y - gap - h;
        }
        else if (place is LabelPlace.Above or LabelPlace.Below)
        {
            left = at.X - w / 2;
            top = at.Y + gap + h <= sh - EdgeMargin ? at.Y + gap : at.Y - gap - h;
        }
        else
        {
            top = at.Y - h / 2;
            left = at.X + gap + w <= sw - EdgeMargin ? at.X + gap : at.X - gap - w;
        }
        double Clamp(double value, double size, double total)
        {
            double lo = Math.Max(0, Math.Min(EdgeMargin, total - size));
            double hi = Math.Max(lo, total - EdgeMargin - size);
            return Math.Clamp(value, lo, hi);
        }
        return new Point(Clamp(left, w, sw), Clamp(top, h, sh));
    }

    internal static double Distance(Point a, Point b) => Math.Sqrt((b.X - a.X) * (b.X - a.X) + (b.Y - a.Y) * (b.Y - a.Y));

    internal static Point Lerp(Point a, Point b, double t) => new(a.X + (b.X - a.X) * t, a.Y + (b.Y - a.Y) * t);

    internal static double PolylineLength(Point[] pts)
    {
        double len = 0;
        for (int i = 1; i < pts.Length; i++)
            len += Distance(pts[i - 1], pts[i]);
        return len;
    }

    internal static List<Point> TruncatePolyline(Point[] pts, double targetLen)
    {
        List<Point> result = new(pts.Length);
        if (pts.Length == 0)
            return result;
        result.Add(pts[0]);
        double remaining = targetLen;
        for (int i = 1; i < pts.Length; i++)
        {
            double d = Distance(pts[i - 1], pts[i]);
            if (d >= remaining)
            {
                if (d > 0)
                    result.Add(Lerp(pts[i - 1], pts[i], remaining / d));
                return result;
            }
            remaining -= d;
            result.Add(pts[i]);
        }
        return result;
    }

    private static Point[] Quad(Point p0, Point p1, Point p2, int steps)
    {
        Point[] pts = new Point[steps + 1];
        for (int i = 0; i <= steps; i++)
        {
            double t = (double)i / steps;
            pts[i] = Lerp(Lerp(p0, p1, t), Lerp(p1, p2, t), t);
        }
        return pts;
    }

    private static Point[] Cubic(Point p0, Point p1, Point p2, Point p3, int steps)
    {
        Point[] pts = new Point[steps + 1];
        for (int i = 0; i <= steps; i++)
        {
            double t = (double)i / steps;
            Point a = Lerp(Lerp(p0, p1, t), Lerp(p1, p2, t), t);
            Point b = Lerp(Lerp(p1, p2, t), Lerp(p2, p3, t), t);
            pts[i] = Lerp(a, b, t);
        }
        return pts;
    }

    private static Point[] EllipseLoop(Point c, double rx, double ry)
    {
        const int n = 72;
        double start = -0.6 * Math.PI;
        double sweep = 2.0 * Math.PI * 1.08;
        Point[] pts = new Point[n + 1];
        for (int i = 0; i <= n; i++)
        {
            double u = (double)i / n;
            double th = start + sweep * u;
            double k = 1.0 + 0.035 * Math.Sin(3.0 * th + 0.7) + 0.06 * u;
            pts[i] = new Point(c.X + rx * k * Math.Cos(th), c.Y + ry * k * Math.Sin(th));
        }
        return pts;
    }

    private static Point[] CatmullRom(IReadOnlyList<Point> pts, int perSeg)
    {
        if (pts.Count < 3)
            return [.. pts];
        Point At(int i) => pts[Math.Clamp(i, 0, pts.Count - 1)];
        List<Point> outPts = new(pts.Count * perSeg + 1);
        for (int i = 0; i < pts.Count - 1; i++)
        {
            Point p0 = At(i - 1), p1 = At(i), p2 = At(i + 1), p3 = At(i + 2);
            for (int k = 0; k < perSeg; k++)
            {
                double t = (double)k / perSeg;
                double t2 = t * t, t3 = t2 * t;
                double F(double a, double b, double c, double d) =>
                    0.5 * (2 * b + (c - a) * t + (2 * a - 5 * b + 4 * c - d) * t2 + (3 * b - a - 3 * c + d) * t3);
                outPts.Add(new Point(F(p0.X, p1.X, p2.X, p3.X), F(p0.Y, p1.Y, p2.Y, p3.Y)));
            }
        }
        outPts.Add(pts[^1]);
        return [.. outPts];
    }

    private static Rect RectOf(Point p0, Point? p1, double halfW, double halfH)
    {
        if (p1 is { } q)
        {
            double l = Math.Min(p0.X, q.X), t = Math.Min(p0.Y, q.Y);
            return new Rect(l, t, Math.Abs(q.X - p0.X), Math.Abs(q.Y - p0.Y));
        }
        return new Rect(p0.X - halfW, p0.Y - halfH, halfW * 2, halfH * 2);
    }

    internal static BuiltInk BuildShape(InkShape shape, IReadOnlyList<Point> pts, Color? explicitColor, Size screen)
    {
        Color color = explicitColor ?? DefaultShapeColor(shape);
        List<StrokeSpec> strokes = [];
        List<SpotlightSpec> spotlights = [];
        List<BadgeSpec> badges = [];
        List<PointerSpec> pointers = [];
        double t = 0;

        void AddStroke(Point[] linePts, double width, double opacity, bool halo)
        {
            if (linePts.Length == 0)
                return;
            double total = PolylineLength(linePts);
            double dur = Math.Clamp(total / PenSpeed, 0.12, 0.7);
            strokes.Add(new StrokeSpec(linePts, width, color, opacity, halo, t, dur, total));
            t += dur + 0.04;
        }

        void AddLine(Point[] linePts) => AddStroke(linePts, 3.5, 1.0, true);

        if (pts.Count == 0)
            return new BuiltInk(strokes, spotlights, badges, pointers, null, 0);

        Point p0 = pts[0];
        Point? p1 = pts.Count > 1 ? pts[1] : null;
        (Point At, LabelPlace Place)? labelAt = null;

        switch (shape)
        {
            case InkShape.Text:
                labelAt = (p0, LabelPlace.Above);
                break;

            case InkShape.Circle:
            {
                Rect r = RectOf(p0, p1, 0, 0);
                Point c = new(r.X + r.Width / 2, r.Y + r.Height / 2);
                double pad = p1.HasValue ? 12 : 34;
                double rx = Math.Max(r.Width / 2 + pad, 16);
                double ry = Math.Max(r.Height / 2 + pad, 16);
                AddLine(EllipseLoop(c, rx, ry));
                labelAt = (new Point(c.X, c.Y - ry * 1.06), LabelPlace.Above);
                break;
            }

            case InkShape.Arrow:
            {
                Point tip = p0;
                Point tail;
                if (p1 is { } q)
                {
                    tail = q;
                }
                else
                {
                    double vx = screen.Width / 2 - tip.X;
                    double vy = screen.Height / 2 - tip.Y;
                    double vlen = Math.Sqrt(vx * vx + vy * vy);
                    (double ux, double uy) = vlen < 1 ? (-0.82, -0.57) : (vx / vlen, vy / vlen);
                    tail = new Point(tip.X + ux * 150, tip.Y + uy * 150);
                }
                double len = Math.Max(Distance(tail, tip), 1);
                Point perp = new(-(tip.Y - tail.Y) / len, (tip.X - tail.X) / len);
                Point mid = Lerp(tail, tip, 0.5);
                Point ctrl = new(mid.X + perp.X * 0.18 * len, mid.Y + perp.Y * 0.18 * len);
                Point[] shaft = Quad(tail, ctrl, tip, 24);
                Point prev = shaft[^2];
                double d = Math.Max(Distance(prev, tip), 0.001);
                Point back = new((prev.X - tip.X) / d, (prev.Y - tip.Y) / d);
                Point Rot(double a) => new(back.X * Math.Cos(a) - back.Y * Math.Sin(a), back.X * Math.Sin(a) + back.Y * Math.Cos(a));
                Point h1 = Rot(0.5), h2 = Rot(-0.5);
                const double head = 16;
                AddLine(shaft);
                AddLine([
                    new Point(tip.X + h1.X * head, tip.Y + h1.Y * head),
                    tip,
                    new Point(tip.X + h2.X * head, tip.Y + h2.Y * head),
                ]);
                labelAt = (tail, tail.Y <= tip.Y ? LabelPlace.Above : LabelPlace.Below);
                break;
            }

            case InkShape.Underline:
            {
                Point b = p1 ?? new Point(p0.X + 160, p0.Y);
                Point mid = Lerp(p0, b, 0.5);
                AddLine(Quad(p0, new Point(mid.X, mid.Y + 4), b, 16));
                labelAt = (new Point(mid.X, Math.Max(p0.Y, b.Y) + 4), LabelPlace.Below);
                break;
            }

            case InkShape.Box:
            {
                Rect r = RectOf(p0, p1, 60, 32);
                double l = r.X - 6, top = r.Y - 6, right = r.X + r.Width + 6, bot = r.Y + r.Height + 6;
                AddLine([
                    new Point(l + 2, top),
                    new Point(right, top + 1),
                    new Point(right - 1, bot),
                    new Point(l, bot - 1),
                    new Point(l + 1, top - 1),
                    new Point(l + 18, top - 1),
                ]);
                labelAt = (new Point((l + right) / 2, top), LabelPlace.Above);
                break;
            }

            case InkShape.Highlight:
            {
                Rect r = RectOf(p0, p1, 70, 10);
                double h = Math.Max(r.Height, 14);
                double y = r.Y + r.Height / 2;
                AddStroke([new Point(r.X, y), new Point(r.X + r.Width, y)], h, 0.4, false);
                labelAt = (new Point(r.X + r.Width / 2, y + h / 2), LabelPlace.Below);
                break;
            }

            case InkShape.Spotlight:
            {
                Rect r = RectOf(p0, p1, 70, 70);
                const double pad = 10;
                Rect cut = new(r.X - pad, r.Y - pad, r.Width + pad * 2, r.Height + pad * 2);
                spotlights.Add(new SpotlightSpec(cut, 0));
                t = 0.4;
                labelAt = (new Point(cut.X + cut.Width / 2, cut.Y), LabelPlace.Above);
                break;
            }

            case InkShape.Steps:
            {
                for (int i = 0; i < pts.Count; i++)
                    badges.Add(new BadgeSpec(pts[i], 13, color, i + 1, i * StepStagger));
                t = pts.Count * StepStagger + 0.2;
                labelAt = (new Point(p0.X, p0.Y - 15), LabelPlace.Above);
                break;
            }

            case InkShape.Pointer:
                pointers.Add(new PointerSpec(p0, color));
                t = 0.9;
                labelAt = (new Point(p0.X, p0.Y - 10), LabelPlace.Above);
                break;

            case InkShape.Tick:
            {
                const double k = 1.2;
                AddLine([
                    new Point(p0.X - 10 * k, p0.Y),
                    new Point(p0.X - 3 * k, p0.Y + 8 * k),
                    new Point(p0.X + 13 * k, p0.Y - 12 * k),
                ]);
                labelAt = (new Point(p0.X, p0.Y - 14 * k), LabelPlace.Above);
                break;
            }

            case InkShape.Cross:
            {
                const double k = 10;
                AddLine([new Point(p0.X - k, p0.Y - k), new Point(p0.X + k, p0.Y + k)]);
                AddLine([new Point(p0.X + k, p0.Y - k), new Point(p0.X - k, p0.Y + k)]);
                labelAt = (new Point(p0.X, p0.Y - k * 1.4), LabelPlace.Above);
                break;
            }

            case InkShape.Bracket:
            {
                Point q = p1 ?? new Point(p0.X, p0.Y + 120);
                double x = Math.Max(p0.X, q.X) + 8;
                double y0 = Math.Min(p0.Y, q.Y), y1 = Math.Max(p0.Y, q.Y);
                double ym = (y0 + y1) / 2;
                Point[] topHalf = Cubic(new Point(x, y0), new Point(x + 12, y0), new Point(x + 8, ym), new Point(x + 18, ym), 16);
                Point[] botHalf = Cubic(new Point(x + 18, ym), new Point(x + 8, ym), new Point(x + 12, y1), new Point(x, y1), 16);
                Point[] all = new Point[topHalf.Length + botHalf.Length - 1];
                Array.Copy(topHalf, all, topHalf.Length);
                Array.Copy(botHalf, 1, all, topHalf.Length, botHalf.Length - 1);
                AddLine(all);
                labelAt = (new Point(x + 24, ym), LabelPlace.Right);
                break;
            }

            case InkShape.Freehand:
                if (pts.Count >= 2)
                    AddLine(CatmullRom(pts, 8));
                labelAt = (p0, LabelPlace.Above);
                break;
        }

        return new BuiltInk(strokes, spotlights, badges, pointers, labelAt, t);
    }
}
