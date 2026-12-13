using System.Globalization;

namespace OuroCompanion.Core;

/// <summary>
/// The companion's words for what it shows, kept here so they're tested on every platform and match the Mac companion.
/// </summary>
public static class OuroCompanionText
{
    /// <summary>"1 approval", "3 approvals".</summary>
    public static string Count(int count, string singular, string? plural = null) =>
        $"{count} {(count == 1 ? singular : plural ?? singular + "s")}";

    /// <summary>How the window's connection badge reads.</summary>
    public static string ConnectionLabel(bool isOffline, string eventStreamStatus, bool hasRefreshed)
    {
        if (isOffline) return "Offline";
        return eventStreamStatus switch
        {
            "live" => "Live",
            "reconnecting" => "Reconnecting",
            _ => hasRefreshed ? "Not live" : "Connecting",
        };
    }

    /// <summary>Ouro's overall state, in a person's words.</summary>
    public static string RuntimeStateLabel(bool isPaused, string? status)
    {
        if (isPaused) return "Paused";
        return status switch
        {
            "ready" => "Running",
            "needs_attention" => "Needs attention",
            null or "" => "Unknown",
            _ => CultureInfo.InvariantCulture.TextInfo.ToTitleCase(status.Replace('_', ' ')),
        };
    }

    /// <summary>One lane's model and effort, or whether it's set up when the companion can't see which model it uses.</summary>
    public static string LaneSummary(OuroLaneConfig? lane, bool? complete)
    {
        if (lane?.ModelAndEffort is { } summary)
            return lane.Provider is { } provider ? $"{summary} ({provider})" : summary;
        return complete switch
        {
            true => "Set up",
            false => "Not set up: choose a provider and model with `ouro use`",
            null => "Unknown",
        };
    }

    /// <summary>
    /// The doctor card's title, such as "Ouro found 1 problem and 2 warnings"; null when there's nothing to show. The doctor's
    /// own list is the fuller one, since it also covers the senses it probes, so it wins over the status counts.
    /// </summary>
    public static string? FindingsTitle(OuroDiagnosticCounts? counts, IReadOnlyList<OuroDiagnostic> findings)
    {
        var errors = findings.Count == 0 ? counts?.Error ?? 0 : findings.Count(finding => finding.Severity == "error");
        var warnings = findings.Count == 0 ? counts?.Warning ?? 0 : findings.Count(finding => finding.Severity == "warning");
        var parts = new List<string>();
        if (errors > 0) parts.Add(Count(errors, "problem"));
        if (warnings > 0) parts.Add(Count(warnings, "warning"));
        return parts.Count == 0 ? null : "Ouro found " + string.Join(" and ", parts);
    }

    /// <summary>The command that lists the doctor's findings for this agent.</summary>
    public static string DoctorCommand(string? bundlePath) =>
        bundlePath is { Length: > 0 } path
            ? $"`ouro-v2 doctor --bundle {(path.Contains(' ') ? $"\"{path}\"" : path)}`"
            : "`ouro-v2 doctor` in this agent's bundle";

    /// <summary>How long Ouro has been running: "3 hours, 12 minutes".</summary>
    public static string Duration(long milliseconds)
    {
        var span = TimeSpan.FromMilliseconds(Math.Max(0, milliseconds));
        var parts = new List<string>();
        if (span.Days > 0) parts.Add(Count(span.Days, "day"));
        if (span.Hours > 0) parts.Add(Count(span.Hours, "hour"));
        if (span.Minutes > 0) parts.Add(Count(span.Minutes, "minute"));
        return parts.Count == 0 ? "less than a minute" : string.Join(", ", parts.Take(2));
    }

    /// <summary>"in 4 minutes", "2 hours ago", "just now".</summary>
    public static string Relative(DateTimeOffset when, DateTimeOffset now)
    {
        var delta = when - now;
        var future = delta > TimeSpan.Zero;
        var span = delta.Duration();
        if (span < TimeSpan.FromSeconds(45)) return future ? "in a few seconds" : "just now";
        var amount = span < TimeSpan.FromMinutes(59.5) ? Count((int)Math.Round(span.TotalMinutes), "minute")
            : span < TimeSpan.FromHours(23.5) ? Count((int)Math.Round(span.TotalHours), "hour")
            : Count((int)Math.Round(span.TotalDays), "day");
        return future ? $"in {amount}" : $"{amount} ago";
    }

    /// <summary>What the iMessage sense's own health says, a line each: failed sends, then webhooks it turned away.</summary>
    public static IReadOnlyList<string> IMessageLines(OuroIMessageHealth health, DateTimeOffset now)
    {
        var lines = new List<string>();
        if (health.ConsecutiveSendFailures > 0)
        {
            var sends = health.ConsecutiveSendFailures == 1 ? "The last send" : $"The last {health.ConsecutiveSendFailures} sends";
            lines.Add(health.LastError is { Length: > 0 } error ? $"{sends} failed: {error}" : $"{sends} failed.");
        }
        if (health.RejectedWebhooks > 0)
        {
            var webhooks = Count(health.RejectedWebhooks, "incoming webhook");
            lines.Add(health.LastWebhookRejection is { } last
                ? $"Turned away {webhooks}. Last: HTTP {last.Status} on {last.Path}, {last.Reason}{(last.At is { } at ? $" ({Relative(at, now)})" : "")}."
                : $"Turned away {webhooks}.");
            lines.Add("Messages from those webhooks didn't reach Ouro. Check the BlueBubbles webhook URL and password.");
        }
        return lines;
    }

    /// <summary>What an approval card says Ouro wants, in Ouro's redacted words when it gave them.</summary>
    public static string ApprovalSummary(OuroApproval approval) =>
        approval.Summary is { Length: > 0 } summary
            ? summary
            : $"Ouro wants to run {approval.Tool ?? "a step"} and is waiting for you.";

    public static string ReviewApprovals(int count) => $"Review {Count(count, "approval")}";

    public static string SensesNeedingAttention(int count) =>
        $"{Count(count, "sense")} need{(count == 1 ? "s" : "")} attention";

    /// <summary>How the chooser describes one running agent: "Started 5 minutes ago · 127.0.0.1:52011".</summary>
    public static string Started(OuroDiscoveredDaemon daemon, DateTimeOffset now) =>
        $"Started {Relative(DateTimeOffset.FromUnixTimeMilliseconds(daemon.Descriptor.StartedAtMs), now)} · {daemon.Descriptor.Addr}";

    public static string RunningAgents(int count) =>
        count == 1 ? "One agent is running on this PC." : $"{count} agents are running on this PC.";

    /// <summary>The conversations page's description: which model Ouro replies with, when the companion can see it.</summary>
    public static string ConversationsDescription(OuroLanes? lanes) =>
        lanes?.Outward?.ModelAndEffort is { } summary ? $"Ouro replies with {summary}." : "Read Ouro's conversations and reply.";

    /// <summary>The search page's line above its results.</summary>
    public static string SearchSummary(int count, bool truncated) =>
        truncated ? $"Showing the first {count} matches; there are more." : $"{Count(count, "match", "matches")}.";
}
