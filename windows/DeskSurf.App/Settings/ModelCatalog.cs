using System.Net;
using System.Net.Http.Headers;
using System.Text.Json;

namespace DeskSurf.Windows;

internal sealed record ModelOption(string Id, bool Live);

internal sealed record ModelList(IReadOnlyList<ModelOption> Models, bool Checked);

internal static class ModelCatalog
{
    private static readonly HttpClient Http = new() { Timeout = TimeSpan.FromSeconds(15) };
    // What each model can do. The providers' own lists hold little more than names, so this comes from the catalog the
    // LiteLLM project keeps up to date. It is public: no key and nothing about the user is sent.
    private const string AbilitiesUrl =
        "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

    /// <summary>The models of this key that DeskSurf can use. All of them, unchecked, if the catalog cannot be read.</summary>
    internal static async Task<ModelList> LoadAsync(string provider, string apiKey, CancellationToken cancel)
    {
        bool openai = provider == "openai";
        Task<JsonDocument?> loading = LoadAbilitiesAsync(cancel);
        List<ModelOption> models = openai ? await LoadOpenAiAsync(apiKey, cancel) : await LoadGeminiAsync(apiKey, cancel);
        using JsonDocument? abilities = await loading;
        if (abilities is not null)
            models.RemoveAll(model => !CanUse(abilities.RootElement, openai, model));
        return new(models.OrderBy(model => model.Id, StringComparer.OrdinalIgnoreCase).ToList(), Checked: abilities is not null);
    }

    private static async Task<JsonDocument?> LoadAbilitiesAsync(CancellationToken cancel)
    {
        try
        {
            return await GetAsync(AbilitiesUrl, _ => { }, cancel);
        }
        catch (Exception exc) when (exc is HttpRequestException or OperationCanceledException or JsonException or UnauthorizedAccessException)
        {
            return null;
        }
    }

    /// <summary>Whether a model takes everything a DeskSurf session sends it, going by its entry in the catalog.</summary>
    internal static bool CanUse(JsonElement abilities, bool openai, ModelOption model)
    {
        if (!abilities.TryGetProperty(openai ? model.Id : $"gemini/{model.Id}", out JsonElement entry))
            return false;
        // null where the catalog does not say
        bool? Flag(string name) => entry.TryGetProperty(name, out JsonElement value) &&
            value.ValueKind is JsonValueKind.True or JsonValueKind.False ? value.GetBoolean() : null;
        string? Text(string name) => entry.TryGetProperty(name, out JsonElement value) && value.ValueKind == JsonValueKind.String
            ? value.GetString() : null;
        bool Lists(string name, string item) => entry.TryGetProperty(name, out JsonElement value) &&
            value.ValueKind == JsonValueKind.Array && value.EnumerateArray().Any(x => x.ValueKind == JsonValueKind.String && x.GetString() == item);

        bool gone = DateOnly.TryParseExact(Text("deprecation_date"), "yyyy-MM-dd", out DateOnly end) &&
            end <= DateOnly.FromDateTime(DateTime.UtcNow);
        if (gone || Flag("supports_function_calling") != true)
            return false;
        if (openai && Lists("supported_endpoints", "/v1/live/sessions"))
            return true; // GPT-Live, which leaves the screen to another model
        if (Flag("supports_vision") != true)
            return false;
        if (openai)
        {
            // The worker asks for no reasoning, and for low reasoning when the model refuses that.
            bool reasoning = Flag("supports_none_reasoning_effort") is bool none && (none || Flag("supports_low_reasoning_effort") != false);
            return reasoning && Lists("supported_endpoints", "/v1/responses");
        }
        if (!model.Live)
            // Thinking levels came with Gemini 3, and so did pictures in tool results, which the catalog does not list for all.
            return Text("mode") == "chat" && Flag("gemini_uses_thinking_level") != false;
        // Models that always think take only tools that run in the background. Replaced ones lack background tools or
        // pictures in tool results, which the catalog does not tell.
        bool alwaysThinks = entry.TryGetProperty("reasoning_effort_levels", out _) && !Lists("reasoning_effort_levels", "minimal");
        return Text("mode") == "realtime" && !alwaysThinks && Text("successor_model") is null;
    }

    internal static async Task<IReadOnlyList<string>> LoadOpenAiTranscribeAsync(string apiKey, CancellationToken cancel) =>
        (await OpenAiIdsAsync(apiKey, cancel)).Where(id => id.Contains("transcribe", StringComparison.OrdinalIgnoreCase))
            .Order(StringComparer.OrdinalIgnoreCase).ToList();

    private static async Task<List<ModelOption>> LoadOpenAiAsync(string apiKey, CancellationToken cancel) =>
        (await OpenAiIdsAsync(apiKey, cancel))
            .Where(id => id.StartsWith("gpt-", StringComparison.Ordinal)) // how the worker tells the providers apart
            .Select(id => new ModelOption(id, Live: false))
            .ToList();

    private static async Task<List<string>> OpenAiIdsAsync(string apiKey, CancellationToken cancel)
    {
        using JsonDocument doc = await GetAsync("https://api.openai.com/v1/models", request =>
            request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", apiKey), cancel);
        return doc.RootElement.GetProperty("data").EnumerateArray()
            .Select(model => model.GetProperty("id").GetString())
            .OfType<string>()
            .ToList();
    }

    private static async Task<List<ModelOption>> LoadGeminiAsync(string apiKey, CancellationToken cancel)
    {
        List<ModelOption> models = [];
        string? pageToken = null;
        do
        {
            string url = "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000" +
                (pageToken is null ? "" : $"&pageToken={Uri.EscapeDataString(pageToken)}");
            using JsonDocument doc = await GetAsync(url, request => request.Headers.Add("x-goog-api-key", apiKey), cancel);
            if (!doc.RootElement.TryGetProperty("models", out JsonElement list))
                break;
            foreach (JsonElement model in list.EnumerateArray())
            {
                string[] methods = model.TryGetProperty("supportedGenerationMethods", out JsonElement m)
                    ? m.EnumerateArray().Select(x => x.GetString() ?? "").ToArray() : [];
                bool live = methods.Contains("bidiGenerateContent");
                if (!live && !methods.Contains("generateContent"))
                    continue;
                string? name = model.GetProperty("name").GetString();
                if (name is not null && name.StartsWith("models/gemini-", StringComparison.Ordinal))
                    models.Add(new(name.Replace("models/", "", StringComparison.Ordinal), live));
            }
            pageToken = doc.RootElement.TryGetProperty("nextPageToken", out JsonElement next) ? next.GetString() : null;
        } while (!string.IsNullOrEmpty(pageToken));
        return models;
    }

    private static async Task<JsonDocument> GetAsync(string url, Action<HttpRequestMessage> authorize, CancellationToken cancel)
    {
        using HttpRequestMessage request = new(HttpMethod.Get, url);
        authorize(request);
        using HttpResponseMessage response = await Http.SendAsync(request, cancel);
        if (response.StatusCode is HttpStatusCode.Unauthorized or HttpStatusCode.Forbidden ||
            (response.StatusCode == HttpStatusCode.BadRequest && url.Contains("googleapis", StringComparison.Ordinal)))
            throw new UnauthorizedAccessException("The API key was rejected.");
        response.EnsureSuccessStatusCode();
        await using Stream body = await response.Content.ReadAsStreamAsync(cancel);
        return await JsonDocument.ParseAsync(body, cancellationToken: cancel);
    }
}
