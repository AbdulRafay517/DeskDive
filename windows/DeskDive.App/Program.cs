using System.Diagnostics;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.Windows.AppLifecycle;
using Velopack;

namespace DeskDive.Windows;

internal static class Program
{
    [STAThread]
    private static void Main()
    {
        // Velopack install/update/uninstall hooks run here and exit before any UI starts.
        VelopackApp.Build()
            .OnBeforeUninstallFastCallback(_ =>
            {
                if (TrayIcon.RunsAtSignIn())
                    TrayIcon.ToggleStartup();
            })
            .Run();

        // WinUI single-instance pattern: redirect before creating any XAML windows.
        WinRT.ComWrappersSupport.InitializeComWrappers();
        AppInstance current = AppInstance.GetCurrent();
        AppActivationArguments arguments = current.GetActivatedEventArgs();
        AppInstance instance = AppInstance.FindOrRegisterForKey($"DeskDive-{Process.GetCurrentProcess().SessionId}");
        if (!instance.IsCurrent)
        {
            Task.Run(async () => await instance.RedirectActivationToAsync(arguments)).GetAwaiter().GetResult();
            return;
        }

        Application.Start(initialization =>
        {
            DispatcherQueue dispatcher = DispatcherQueue.GetForCurrentThread();
            SynchronizationContext.SetSynchronizationContext(new DispatcherQueueSynchronizationContext(dispatcher));
            _ = new App(instance);
        });
    }
}
