using System.Reflection;
using Velopack;
using Velopack.Sources;

namespace DeskSurf.Windows;

internal static class Updates
{
    private const string Repository = "https://github.com/AbdulRafay517/DeskSurf";

    internal static string Version { get; } =
        typeof(Updates).Assembly.GetCustomAttribute<AssemblyInformationalVersionAttribute>()?.InformationalVersion ?? "dev";

    // Test builds (1.2.3-rc.1) also follow pre-releases; stable builds see stable releases only.
    private static UpdateManager Manager() =>
        new(new GithubSource(Repository, null, prerelease: Version.Contains('-')));

    // Returns a downloaded update, or null when up to date or not installed by Setup.exe (a dev build).
    internal static async Task<UpdateInfo?> DownloadAsync()
    {
        UpdateManager manager = Manager();
        if (!manager.IsInstalled)
            return null;
        UpdateInfo? update = await manager.CheckForUpdatesAsync();
        if (update is null)
            return null;
        await manager.DownloadUpdatesAsync(update);
        return update;
    }

    // Velopack applies the update once this process exits, then starts the new version.
    internal static void ApplyAfterExit(UpdateInfo update) =>
        Manager().WaitExitThenApplyUpdates(update.TargetFullRelease, silent: true, restart: true);
}
