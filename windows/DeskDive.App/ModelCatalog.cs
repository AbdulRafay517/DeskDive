using System.Net;
using System.Net.Http.Headers;
using System.Text.Json;

namespace DeskDive.Windows;

internal sealed record ModelOption(string Id, bool Live);

internal static class ModelCatalog
{
    private static readonly HttpClient Http = new() { Timeout = TimeSpan.FromSeconds(15) };
    // Not chat-capable desktop agents; DeskDive's OpenAI path needs a gpt- chat model.
    private static readonly string[] OpenAiExcluded = ["transcribe", "tts", "audio", "realtime", "image", "search"];

    internal static async Task<IReadOnlyList<ModelOption>> LoadAsync(string provider, string apiKey, CancellationToken cancel)
    {
        List<ModelOption> models = provider == "openai"
            ? await LoadOpenAiAsync(apiKey, cancel)
            : await LoadGeminiAsync(apiKey, cancel);
        return models.OrderBy(model => model.Id, StringComparer.OrdinalIgnoreCase).ToList();
    }

    internal static async Task<IReadOnlyList<string>> LoadOpenAiTranscribeAsync(string apiKey, CancellationToken cancel) =>
        (await OpenAiIdsAsync(apiKey, cancel)).Where(id => id.Contains("transcribe", StringComparison.OrdinalIgnoreCase))
            .Order(StringComparer.OrdinalIgnoreCase).ToList();

    private static async Task<List<ModelOption>> LoadOpenAiAsync(string apiKey, CancellationToken cancel) =>
        (await OpenAiIdsAsync(apiKey, cancel))
            .Where(id => id.StartsWith("gpt-", StringComparison.Ordinal) &&
                         !OpenAiExcluded.Any(word => id.Contains(word, StringComparison.OrdinalIgnoreCase)))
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
                if (name is not null)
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
