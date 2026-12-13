using System.ComponentModel;
using System.Diagnostics;
using System.Text.Json;

namespace OuroCompanion.Core;

/// <summary>
/// What a running Ouro daemon writes to <c>&lt;bundle&gt;\state\daemon.json</c> when it starts: the loopback address it
/// bound and the access token it made for this run. Both change on every start.
/// </summary>
public sealed record OuroDaemonDescriptor(int Pid, string Addr, string Token, string Agent, long StartedAtMs, string? SenseSocket = null)
{
    /// <summary>
    /// <c>http://&lt;addr&gt;</c> when the address is on this PC's loopback; null otherwise, so an edited descriptor can
    /// never point the companion at another host.
    /// </summary>
    public Uri? BaseUri =>
        Uri.TryCreate($"http://{Addr}", UriKind.Absolute, out var uri) && OuroDaemonClient.IsLoopback(uri) ? uri : null;

    public static OuroDaemonDescriptor? Parse(string json)
    {
        try
        {
            using var document = JsonDocument.Parse(json);
            var root = document.RootElement;
            if (OuroJson.Int(root, "pid") is not { } pid ||
                OuroJson.Str(root, "addr") is not { } addr ||
                OuroJson.Str(root, "token") is not { } token)
                return null;
            return new OuroDaemonDescriptor(
                pid,
                addr,
                token,
                OuroJson.Str(root, "agent") ?? "",
                OuroJson.Long(root, "started_at_ms") ?? 0,
                OuroJson.Str(root, "sense_socket"));
        }
        catch (JsonException)
        {
            return null;
        }
    }
}

/// <summary>One running Ouro found on this PC.</summary>
public sealed record OuroDiscoveredDaemon(string BundlePath, OuroDaemonDescriptor Descriptor)
{
    public string Agent => Descriptor.Agent.Length > 0 ? Descriptor.Agent : Path.GetFileNameWithoutExtension(BundlePath);

    /// <summary>One run of one bundle: a restart is a different run, with a new address and token.</summary>
    public string RunKey => $"{BundlePath}|{Descriptor.StartedAtMs}";

    public OuroDaemonClient MakeClient(HttpClient http)
    {
        var baseUri = Descriptor.BaseUri
            ?? throw OuroDaemonException.InvalidConfiguration($"{Agent}'s Ouro listed an address that isn't on this PC, so the companion won't use it.");
        return new OuroDaemonClient(http, baseUri, Descriptor.Token);
    }

    /// <summary>The bundle's lane settings, read from its agent.json.</summary>
    public OuroAgentSettings? AgentSettings() => OuroAgentSettings.Load(BundlePath, Descriptor.StartedAtMs);
}

/// <summary>What one look for Ouro found: bundles whose Ouro is running, most recently started first, and the rest.</summary>
public sealed record OuroDiscoveryScan(IReadOnlyList<OuroDiscoveredDaemon> Running, IReadOnlyList<string> Idle);

/// <summary>
/// What the companion remembers between launches: the bundle it connected to last, so it can reconnect to it, and nothing
/// else. It never keeps a token: each Ouro run writes a fresh one to its bundle.
/// </summary>
public sealed record OuroCompanionPreferences(string? LastBundlePath = null)
{
    public static string DefaultPath => Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "OuroCompanion",
        "preferences.json");

    /// <summary>The saved preferences, or none when there's no readable file yet.</summary>
    public static OuroCompanionPreferences Load(string? path = null)
    {
        try
        {
            using var document = JsonDocument.Parse(File.ReadAllText(path ?? DefaultPath));
            return new OuroCompanionPreferences(OuroJson.Str(document.RootElement, "lastBundlePath"));
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or JsonException)
        {
            return new OuroCompanionPreferences();
        }
    }

    /// <summary>Saves the preferences. Returns false when the file can't be written: forgetting the last bundle isn't worth an error.</summary>
    public bool Save(string? path = null)
    {
        var file = path ?? DefaultPath;
        try
        {
            if (Path.GetDirectoryName(file) is { Length: > 0 } directory)
                Directory.CreateDirectory(directory);
            File.WriteAllText(file, JsonSerializer.Serialize(new Dictionary<string, string?> { ["lastBundlePath"] = LastBundlePath }));
            return true;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return false;
        }
    }
}

/// <summary>
/// Finds running Ouro daemons the way Ouro's own CLI does: each agent bundle in <c>%USERPROFILE%\AgentBundles\&lt;agent&gt;.ouro</c>
/// names its running daemon in <c>state\daemon.json</c>.
/// </summary>
public static class OuroDaemonDiscovery
{
    public static string DefaultBundlesDirectory =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "AgentBundles");

    /// <summary>
    /// Every bundle under <paramref name="bundlesDirectory"/> whose daemon is still running, most recently started first.
    /// <paramref name="isRunning"/> checks the descriptor's process id, so a daemon that crashed without cleaning up is skipped.
    /// </summary>
    public static IReadOnlyList<OuroDiscoveredDaemon> Discover(string? bundlesDirectory = null, Func<int, bool>? isRunning = null) =>
        Bundles(bundlesDirectory)
            .Select(bundle => Running(bundle, isRunning))
            .OfType<OuroDiscoveredDaemon>()
            .OrderByDescending(daemon => daemon.Descriptor.StartedAtMs)
            .ToArray();

    /// <summary>Every agent bundle (<c>*.ouro</c> folder) under <paramref name="bundlesDirectory"/>, running or not, by name.</summary>
    public static IReadOnlyList<string> Bundles(string? bundlesDirectory = null)
    {
        var directory = bundlesDirectory ?? DefaultBundlesDirectory;
        try
        {
            return Directory.EnumerateDirectories(directory)
                .Where(path => Path.GetFileName(path) is { } name &&
                    !name.StartsWith('.') &&
                    name.EndsWith(".ouro", StringComparison.OrdinalIgnoreCase))
                .OrderBy(path => Path.GetFileName(path), StringComparer.CurrentCultureIgnoreCase)
                .ToArray();
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return [];
        }
    }

    /// <summary>
    /// The daemon running for one bundle, read from its <c>state\daemon.json</c>; null when it isn't running. After a restart
    /// this is how the companion finds the new address and token.
    /// </summary>
    public static OuroDiscoveredDaemon? Running(string bundlePath, Func<int, bool>? isRunning = null)
    {
        var descriptorPath = Path.Combine(bundlePath, "state", "daemon.json");
        string json;
        try
        {
            json = File.ReadAllText(descriptorPath);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return null;
        }
        var descriptor = OuroDaemonDescriptor.Parse(json);
        if (descriptor is null ||
            descriptor.BaseUri is null ||
            string.IsNullOrWhiteSpace(descriptor.Token) ||
            !(isRunning ?? ProcessIsRunning)(descriptor.Pid))
            return null;
        return new OuroDiscoveredDaemon(bundlePath, descriptor);
    }

    /// <summary>
    /// One look for Ouro: every bundle under <paramref name="bundlesDirectory"/>, plus <paramref name="remembered"/>, a bundle
    /// kept somewhere else that the person opened before, while it still exists. Running daemons come most recently started
    /// first; the other bundles are idle.
    /// </summary>
    public static OuroDiscoveryScan Scan(string? remembered = null, string? bundlesDirectory = null, Func<int, bool>? isRunning = null)
    {
        var bundles = Bundles(bundlesDirectory).ToList();
        if (!string.IsNullOrWhiteSpace(remembered) && Directory.Exists(remembered) && !bundles.Any(bundle => SamePath(bundle, remembered)))
            bundles.Add(remembered);
        var running = new List<OuroDiscoveredDaemon>();
        var idle = new List<string>();
        foreach (var bundle in bundles)
        {
            if (Running(bundle, isRunning) is { } daemon)
                running.Add(daemon);
            else
                idle.Add(bundle);
        }
        return new OuroDiscoveryScan(running.OrderByDescending(daemon => daemon.Descriptor.StartedAtMs).ToArray(), idle);
    }

    /// <summary>
    /// The running Ouro to connect to without asking: the one used last time, or else the only one running. A run that
    /// already failed to connect (its <see cref="OuroDiscoveredDaemon.RunKey"/> is in <paramref name="failedRuns"/>) is
    /// skipped until it restarts.
    /// </summary>
    public static OuroDiscoveredDaemon? AutoConnectChoice(IReadOnlyList<OuroDiscoveredDaemon> running, string? lastBundlePath, IReadOnlySet<string> failedRuns)
    {
        var candidates = running.Where(daemon => !failedRuns.Contains(daemon.RunKey)).ToArray();
        if (!string.IsNullOrWhiteSpace(lastBundlePath) &&
            candidates.FirstOrDefault(daemon => SamePath(daemon.BundlePath, lastBundlePath)) is { } last)
            return last;
        return running.Count == 1 ? candidates.FirstOrDefault() : null;
    }

    /// <summary>Whether two paths name the same folder, ignoring a trailing separator, and case on Windows.</summary>
    public static bool SamePath(string first, string second) =>
        string.Equals(
            Normalized(first),
            Normalized(second),
            OperatingSystem.IsWindows() ? StringComparison.OrdinalIgnoreCase : StringComparison.Ordinal);

    /// <summary>The command that starts Ouro for a bundle, quoted when its path has spaces.</summary>
    public static string StartCommand(string bundlePath)
    {
        var path = Normalized(bundlePath);
        return $"ouro-v2 up --bundle {(path.Contains(' ') ? $"\"{path}\"" : path)}";
    }

    private static string Normalized(string path) =>
        Path.GetFullPath(path).TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);

    public static bool ProcessIsRunning(int pid)
    {
        if (pid <= 0) return false;
        try
        {
            using var process = Process.GetProcessById(pid);
            try
            {
                return !process.HasExited;
            }
            catch (Win32Exception)
            {
                // It exists but belongs to someone the companion can't inspect.
                return true;
            }
        }
        catch (Exception error) when (error is ArgumentException or InvalidOperationException)
        {
            return false;
        }
    }
}

/// <summary>
/// Each lane's provider, model and reasoning effort, as the bundle's agent.json sets them. Ouro reads agent.json once when it
/// starts, so these are the settings it runs with unless the file changed after that.
/// </summary>
/// <param name="ChangedSinceStart">True when agent.json changed after this Ouro started; the running Ouro still uses the earlier settings.</param>
public sealed record OuroAgentSettings(OuroLanes Lanes, bool ChangedSinceStart = false)
{
    private static readonly string[] EffortKeys = ["effort", "reasoningEffort", "reasoning_effort"];

    public static OuroAgentSettings? Load(string bundlePath, long? daemonStartedAtMs)
    {
        var file = Path.Combine(bundlePath, "agent.json");
        try
        {
            using var document = JsonDocument.Parse(File.ReadAllText(file));
            var root = document.RootElement;
            if (root.ValueKind != JsonValueKind.Object) return null;
            var lanes = new OuroLanes(Lane(root, "outward", "humanFacing"), Lane(root, "inner", "agentFacing"));
            var changed = false;
            if (daemonStartedAtMs is { } startedAtMs)
            {
                var modifiedMs = new DateTimeOffset(File.GetLastWriteTimeUtc(file), TimeSpan.Zero).ToUnixTimeMilliseconds();
                // A second of slack: the file system and the daemon's clock round differently.
                changed = modifiedMs > startedAtMs + 1000;
            }
            return new OuroAgentSettings(lanes, changed);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or JsonException)
        {
            return null;
        }
    }

    /// <summary>
    /// Reads one lane the way Ouro does (<c>ouro-mind</c> bundle.rs): the canonical key first, then its legacy alias; a
    /// blank provider or model counts as missing; effort is the first of <c>effort</c>, <c>reasoningEffort</c>,
    /// <c>reasoning_effort</c>, and an unrecognised effort is ignored, so the provider's default applies.
    /// </summary>
    internal static OuroLaneConfig? Lane(JsonElement root, string key, string legacyKey)
    {
        if ((OuroJson.Obj(root, key) ?? OuroJson.Obj(root, legacyKey)) is not { } lane) return null;
        var provider = NonBlank(OuroJson.Str(lane, "provider"));
        var model = NonBlank(OuroJson.Str(lane, "model"));
        string? effort = null;
        foreach (var effortKey in EffortKeys)
        {
            if (!lane.TryGetProperty(effortKey, out _)) continue;
            effort = NonBlank(OuroJson.Str(lane, effortKey)) is { } raw ? NormalizedEffort(raw) : null;
            break;
        }
        return new OuroLaneConfig(
            Provider: provider,
            Model: model,
            MaxTokens: OuroJson.Int(lane, "maxTokens") ?? OuroJson.Int(lane, "max_tokens"),
            Effort: effort,
            Complete: provider is not null && model is not null);
    }

    /// <summary>Ouro's effort names (<c>ouro-core</c> <c>Effort::parse</c>).</summary>
    public static string? NormalizedEffort(string raw) => raw.Trim().ToLowerInvariant() switch
    {
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" or "x-high" or "extra_high" => "xhigh",
        "max" => "max",
        _ => null,
    };

    private static string? NonBlank(string? value) => value?.Trim() is { Length: > 0 } trimmed ? trimmed : null;
}
