using Microsoft.UI.Xaml;

namespace DeskDive.Windows;

public partial class App : Application
{
    private MainWindow? _window;

    public App() => InitializeComponent();

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        _window = new MainWindow(new SettingsStore());
        _window.Activate();
    }
}
