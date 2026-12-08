using Microsoft.UI.Xaml;

namespace OuroCompanion.WinUI;

public partial class App : Application
{
    private Window? window;

    public static string CrashLog { get; } = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "OuroCompanion",
        "crash.txt");

    private static void Crashed(object? error)
    {
        try
        {
            var directory = Path.GetDirectoryName(CrashLog);
            if (!string.IsNullOrEmpty(directory))
                Directory.CreateDirectory(directory);
            File.AppendAllText(CrashLog, $"[{DateTimeOffset.Now:O}] {error}\n\n");
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
        }
    }

    public App()
    {
        AppDomain.CurrentDomain.UnhandledException += (_, e) => Crashed(e.ExceptionObject);
        UnhandledException += (_, e) => Crashed((object?)e.Exception ?? e.Message);
        InitializeComponent();
    }

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        try
        {
            window = new MainWindow();
            window.Activate();
        }
        catch (Exception error)
        {
            Crashed(error);
            throw;
        }
    }
}
