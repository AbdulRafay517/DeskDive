using System.Diagnostics;
using System.Text;
using System.Text.Json;
using System.Collections.Concurrent;

namespace DeskSurf.Windows;

internal sealed record WorkerState(int Generation, string Mode, string Phase, string? Activity, string? Error, string? Detail = null)
{
    internal static readonly WorkerState Offline = new(0, "user", "error", null, "DeskSurf worker is unavailable.");
    internal bool HasUserControl => Mode == "user" && Phase is "stopped" or "error";
    internal string Label => Phase == "starting" ? "Starting" : Phase == "stopping" ? "Returning control…" : Phase == "error" ? (Generation > 0 ? "Agent error" : "Worker error") : Activity switch
    {
        "listening" => "Listening",
        "thinking" => "Thinking",
        "acting" => "Working",
        "confirmation" => "Waiting for confirmation",
        "reconnecting" => "Reconnecting",
        _ => Mode == "user" ? "User control" : "Agent control",
    };
}

internal sealed class WorkerClient : IAsyncDisposable
{
    private const int MaxMessage = 64 * 1024;
    private static readonly JsonSerializerOptions Json = new(JsonSerializerDefaults.Web)
    {
        DefaultIgnoreCondition = System.Text.Json.Serialization.JsonIgnoreCondition.WhenWritingNull,
    };
    private readonly ConcurrentDictionary<int, TaskCompletionSource<JsonElement>> _pending = new();
    private readonly SemaphoreSlim _writer = new(1);
    private readonly TaskCompletionSource _hello = new(TaskCreationOptions.RunContinuationsAsynchronously);
    private readonly Process _process;
    private readonly Action<WorkerState> _onState;
    private readonly Action<OverlayCommand>? _onOverlay;
    private readonly Task _reader;
    private readonly Task _diagnostics;
    private int _sequence;
    private int _closed;
    private int _failed;
    private readonly TaskCompletionSource _disposed = new(TaskCreationOptions.RunContinuationsAsynchronously);

    internal bool ExitConfirmed { get; private set; }

    internal WorkerClient(Action<WorkerState> onState, bool hostOverlay, Action<OverlayCommand>? onOverlay = null)
    {
        _onState = onState;
        _onOverlay = onOverlay;
        string root = AppContext.BaseDirectory;
        // The Rust worker is still being tried out; the Python worker stays the default.
        bool rust = Environment.GetEnvironmentVariable("DESKSURF_CORE") == "rust";
        ProcessStartInfo start = new(Path.Combine(root, "runtime", rust ? "desksurf-core.exe" : "python.exe"))
        {
            WorkingDirectory = root,
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardInput = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            StandardInputEncoding = new UTF8Encoding(false),
            StandardOutputEncoding = new UTF8Encoding(false, true),
        };
        start.Environment["DESKSURF_HOST_OVERLAY"] = hostOverlay ? "1" : "0";
        if (!rust)
        {
            start.ArgumentList.Add("-u");
            start.ArgumentList.Add("-m");
            start.ArgumentList.Add("desksurf");
        }
        start.ArgumentList.Add("--desktop-worker");
        _process = Process.Start(start) ?? throw new IOException("DeskSurf worker failed to start.");
        // Drain diagnostics without surfacing data from the worker or its providers.
        _diagnostics = DrainDiagnosticsAsync(_process.StandardError.BaseStream);
        _reader = ReadAsync();
    }

    private async Task ReadAsync()
    {
        try
        {
            await foreach (string line in ReadLinesAsync(_process.StandardOutput).ConfigureAwait(false))
            {
                using JsonDocument message = JsonDocument.Parse(line);
                JsonElement body = message.RootElement;
                if (body.GetProperty("version").GetInt32() != 1)
                    throw new InvalidDataException();
                string? type = body.GetProperty("type").GetString();
                if (!_hello.Task.IsCompleted && type != "hello")
                    throw new InvalidDataException();
                switch (type)
                {
                    case "hello" when !_hello.Task.IsCompleted:
                    case "state":
                        WorkerState state = body.GetProperty("state").Deserialize<WorkerState>(Json)
                            ?? throw new InvalidDataException();
                        if (state.Mode is not ("user" or "agent") || state.Phase is not ("starting" or "active" or "stopping" or "stopped" or "error"))
                            throw new InvalidDataException();
                        _onState(state with { Error = state.Error is null ? null : "The agent session ended. Check your settings and try again." });
                        if (type == "hello")
                            _hello.SetResult();
                        break;
                    case "reply":
                        if (_pending.TryRemove(body.GetProperty("id").GetInt32(), out var request))
                            request.TrySetResult(body.Clone());
                        break;
                    case "overlay":
                        OverlayCommand command = body.GetProperty("overlay").Deserialize<OverlayCommand>(Json)
                            ?? throw new InvalidDataException();
                        if (command.Action is not ("text" or "mark" or "clear_marks" or "clear"))
                            throw new InvalidDataException();
                        _onOverlay?.Invoke(command);
                        break;
                    default:
                        throw new InvalidDataException();
                }
            }
        }
        catch (Exception exc) when (exc is IOException or InvalidDataException or JsonException or InvalidOperationException or KeyNotFoundException or DecoderFallbackException or FormatException)
        {
            // Fail closed on any broken protocol, even when the child is still alive.
        }
        finally
        {
            FailConnection();
        }
    }

    private static async Task DrainDiagnosticsAsync(Stream stream)
    {
        byte[] buffer = new byte[4096];
        try
        {
            while (await stream.ReadAsync(buffer).ConfigureAwait(false) > 0) { }
        }
        catch (Exception exc) when (exc is IOException or ObjectDisposedException) { }
    }

    private static async IAsyncEnumerable<string> ReadLinesAsync(StreamReader reader)
    {
        char[] buffer = new char[4096];
        StringBuilder line = new();
        int count;
        while ((count = await reader.ReadAsync(buffer.AsMemory()).ConfigureAwait(false)) > 0)
        {
            for (int index = 0; index < count; index++)
            {
                if (buffer[index] == '\n')
                {
                    yield return line.ToString();
                    line.Clear();
                }
                else
                {
                    line.Append(buffer[index]);
                    if (line.Length > MaxMessage)
                        throw new InvalidDataException();
                }
            }
        }
        if (line.Length != 0)
            throw new InvalidDataException();
    }

    private async Task<JsonElement> RequestAsync(string command, string? mode = null, IReadOnlyDictionary<string, string?>? settings = null)
    {
        if (Volatile.Read(ref _closed) != 0 || Volatile.Read(ref _failed) != 0)
            throw new IOException("DeskSurf worker connection closed.");
        using CancellationTokenSource timeout = new(TimeSpan.FromSeconds(5));
        int id = Interlocked.Increment(ref _sequence);
        TaskCompletionSource<JsonElement> reply = new(TaskCreationOptions.RunContinuationsAsynchronously);
        _pending[id] = reply;
        try
        {
            await _hello.Task.WaitAsync(timeout.Token).ConfigureAwait(false);
            string message = JsonSerializer.Serialize(new { version = 1, id, command, mode, settings }, Json);
            if (Encoding.UTF8.GetByteCount(message) + 2 > MaxMessage)
                throw new InvalidDataException("DeskSurf settings exceed the request size limit.");
            await _writer.WaitAsync(timeout.Token).ConfigureAwait(false);
            Task write = Task.Run(() => WriteAsync(message, timeout.Token));
            _ = write.ContinueWith(static failed => _ = failed.Exception, TaskContinuationOptions.OnlyOnFaulted);
            await write.WaitAsync(timeout.Token).ConfigureAwait(false);
            return await reply.Task.WaitAsync(timeout.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException)
        {
            FailConnection();
            throw new TimeoutException("DeskSurf worker did not respond.");
        }
        catch (IOException)
        {
            FailConnection();
            throw;
        }
        finally
        {
            _pending.TryRemove(id, out _);
        }
    }

    private async Task WriteAsync(string message, CancellationToken cancellation)
    {
        try
        {
            await _process.StandardInput.WriteLineAsync(message.AsMemory(), cancellation).ConfigureAwait(false);
            await _process.StandardInput.FlushAsync(cancellation).ConfigureAwait(false);
        }
        finally
        {
            _writer.Release();
        }
    }

    private SettingsIssue? Issue(JsonElement reply)
    {
        if (reply.TryGetProperty("issue", out JsonElement issue))
        {
            if (issue.ValueKind != JsonValueKind.Object ||
                !issue.TryGetProperty("field", out JsonElement name) || name.ValueKind != JsonValueKind.String)
            {
                FailConnection();
                throw new InvalidDataException("DeskSurf worker returned an invalid reply.");
            }
            string field = name.GetString() ?? "";
            if (SettingsDraft.TextFields.Contains(field) || SettingsDraft.SecretFields.Contains(field))
            {
                // The worker validates values, but UI text never repeats a value read from the channel.
                string message = field switch
                {
                    "DESKSURF_BACKEND" => "Select a backend compatible with the model.",
                    "DESKSURF_REASONING" => "Enter a valid reasoning level.",
                    "DESKSURF_SPEED" => "Select standard or fast.",
                    "OPENAI_API_KEY" => "Set an OpenAI API key to use this model.",
                    "GEMINI_API_KEY" => "Set a Gemini API key to use this model.",
                    _ => "Check this setting and try again.",
                };
                return new(field, message);
            }
            return new("", "The worker could not apply this request.");
        }
        return null;
    }

    internal async Task<SettingsIssue?> ValidateAsync(IReadOnlyDictionary<string, string?> settings) =>
        Issue(await RequestAsync("validate_settings", settings: settings).ConfigureAwait(false));

    internal async Task<SettingsIssue?> SetModeAsync(string mode, IReadOnlyDictionary<string, string?>? settings = null) =>
        Issue(await RequestAsync("set_mode", mode, settings).ConfigureAwait(false));

    private void FailConnection()
    {
        if (Interlocked.Exchange(ref _failed, 1) != 0)
            return;
        _ = Task.Run(TryCloseInput);
        _hello.TrySetException(new IOException("DeskSurf worker connection closed."));
        foreach (var request in _pending.Values)
            request.TrySetException(new IOException("DeskSurf worker connection closed."));
        _onState(WorkerState.Offline);
    }

    private void TryCloseInput()
    {
        // Close the pipe without asking StreamWriter to flush any buffered request.
        try { _process.StandardInput.BaseStream.Close(); }
        catch (Exception exc) when (exc is IOException or InvalidOperationException) { }
    }

    public async ValueTask DisposeAsync()
    {
        if (Interlocked.CompareExchange(ref _closed, 1, 0) != 0)
        {
            await _disposed.Task.ConfigureAwait(false);
            return;
        }
        try
        {
            // EOF invokes the same disarm path as shutdown and can be sent even if the worker never reached hello.
            _ = Task.Run(TryCloseInput);
            try { await _process.WaitForExitAsync().WaitAsync(TimeSpan.FromSeconds(4)).ConfigureAwait(false); }
            catch (TimeoutException)
            {
                // Allow the worker to close its own shell first. Do not kill unrelated user applications.
                _process.Kill();
                await _process.WaitForExitAsync().ConfigureAwait(false);
            }
            ExitConfirmed = true;
            try { await _reader.WaitAsync(TimeSpan.FromSeconds(1)).ConfigureAwait(false); }
            catch (TimeoutException)
            {
                _process.StandardOutput.BaseStream.Close();
            }
            try { await _diagnostics.WaitAsync(TimeSpan.FromSeconds(1)).ConfigureAwait(false); }
            catch (TimeoutException) { _process.StandardError.BaseStream.Close(); }
        }
        finally
        {
            _process.Dispose();
            _disposed.TrySetResult();
        }
    }
}
