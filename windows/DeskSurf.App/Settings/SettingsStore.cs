using System.Security.Cryptography;
using System.Text;
using System.Text.Json;

namespace DeskSurf.Windows;

internal sealed record SettingsIssue(string Field, string Message);

internal sealed class SettingsDraft
{
    internal static readonly string[] TextFields =
    [
        "DESKSURF_MODEL", "DESKSURF_BACKEND", "DESKSURF_REASONING", "DESKSURF_SPEED",
        "DESKSURF_TRANSCRIBE_MODEL", "DESKSURF_RAYCAST_HOTKEY", "DESKSURF_START_HOTKEY",
    ];

    internal static readonly string[] SecretFields =
        ["GEMINI_API_KEY", "OPENAI_API_KEY", "DESKSURF_BROWSER_MCP_URL"];

    internal Dictionary<string, string?> Text { get; }
    internal Dictionary<string, string?> Protected { get; }

    internal SettingsDraft(Dictionary<string, string?>? text = null, Dictionary<string, string?>? protectedValues = null)
    {
        Text = text ?? [];
        Protected = protectedValues ?? [];
    }

    internal SettingsDraft Copy() => new(new(Text), new(Protected));

    internal void SetSecret(string field, string value)
    {
        byte[] clear = Encoding.UTF8.GetBytes(value);
        try
        {
            // Microsoft ProtectedData API. Bind ciphertext to the signed-in Windows user.
            Protected[field] = Convert.ToBase64String(ProtectedData.Protect(clear, null, DataProtectionScope.CurrentUser));
        }
        finally
        {
            CryptographicOperations.ZeroMemory(clear);
        }
    }

    internal Dictionary<string, string?> Resolve()
    {
        Dictionary<string, string?> values = new(Text);
        foreach ((string field, string? protectedValue) in Protected)
        {
            if (protectedValue is null)
            {
                values[field] = null;
                continue;
            }

            byte[] clear = ProtectedData.Unprotect(Convert.FromBase64String(protectedValue), null, DataProtectionScope.CurrentUser);
            try
            {
                values[field] = Encoding.UTF8.GetString(clear);
            }
            finally
            {
                CryptographicOperations.ZeroMemory(clear);
            }
        }

        return values;
    }
}

internal sealed class SettingsStore
{
    private const int Version = 1;
    private readonly string _path;

    internal SettingsStore(string? directory = null)
    {
        directory ??= Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "DeskSurf");
        _path = Path.Combine(directory, "settings.json");
    }

    private sealed record Record(int Version, Dictionary<string, string?> Text, Dictionary<string, string?> Protected);

    internal SettingsDraft Load()
    {
        if (!File.Exists(_path))
            return new();

        Record? record = JsonSerializer.Deserialize<Record>(File.ReadAllBytes(_path));
        if (record is null || record.Version != Version || record.Text is null || record.Protected is null ||
            record.Text.Keys.Except(SettingsDraft.TextFields).Any() ||
            record.Protected.Keys.Except(SettingsDraft.SecretFields).Any())
        {
            throw new InvalidDataException("DeskSurf settings format is unsupported.");
        }

        return new(record.Text, record.Protected);
    }

    internal void Save(SettingsDraft draft)
    {
        string directory = Path.GetDirectoryName(_path)!;
        Directory.CreateDirectory(directory);
        string tempPath = Path.Combine(directory, $"settings-{Guid.NewGuid():N}.tmp");
        try
        {
            using (var stream = new FileStream(tempPath, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                JsonSerializer.Serialize(stream, new Record(Version, draft.Text, draft.Protected));
                stream.Flush(flushToDisk: true);
            }

            // File.Replace requires same-volume source and destination.
            if (File.Exists(_path))
                File.Replace(tempPath, _path, null);
            else
                File.Move(tempPath, _path);
        }
        finally
        {
            if (File.Exists(tempPath))
                File.Delete(tempPath);
        }
    }
}
