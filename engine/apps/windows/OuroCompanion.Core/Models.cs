using System.Globalization;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Text.RegularExpressions;

namespace OuroCompanion.Core;

/// <summary><c>GET /v1/health</c>.</summary>
public sealed record OuroHealth(
    string Status,
    string? Agent = null,
    OuroEngineInfo? Engine = null,
    int? Pid = null,
    [property: JsonPropertyName("uptime_ms")] long? UptimeMs = null,
    bool? Paused = null);

/// <summary>How many problems Ouro's checks found, by severity (<c>status.diagnostics</c>).</summary>
public sealed record OuroDiagnosticCounts(int Error = 0, int Warning = 0, int Info = 0);

public sealed record OuroEngineInfo(
    [property: JsonPropertyName("name")] string Name,
    [property: JsonPropertyName("version")] string Version);

public sealed record OuroLanesComplete(
    [property: JsonPropertyName("outward")] bool Outward,
    [property: JsonPropertyName("inner")] bool Inner);

public sealed record OuroLaneConfig(
    [property: JsonPropertyName("provider")] string? Provider = null,
    [property: JsonPropertyName("model")] string? Model = null,
    [property: JsonPropertyName("max_tokens")] int? MaxTokens = null,
    [property: JsonPropertyName("effort")] string? Effort = null,
    [property: JsonPropertyName("thinking")] bool? Thinking = null,
    [property: JsonPropertyName("complete")] bool? Complete = null)
{
    /// <summary>"claude-opus-4 · high effort", in the words a person uses for it; null without a model.</summary>
    public string? ModelAndEffort => Model is null ? null : $"{Model} · {EffortLabel}";

    public string EffortLabel => Effort switch
    {
        null => "default effort",
        "xhigh" => "extra-high effort",
        var value => $"{value} effort",
    };
}

public sealed record OuroLanes(
    [property: JsonPropertyName("outward")] OuroLaneConfig? Outward = null,
    [property: JsonPropertyName("inner")] OuroLaneConfig? Inner = null);

public sealed record OuroRuntimeState(
    [property: JsonPropertyName("db_present")] bool? DbPresent = null,
    [property: JsonPropertyName("records")] IReadOnlyDictionary<string, int?>? Records = null)
{
    /// <summary>Null when Ouro couldn't read its records.</summary>
    public int? RecordCount(string kind) =>
        Records is null ? null : Records.TryGetValue(kind, out var count) ? count : 0;
}

public sealed record OuroMcpServerStatus(
    [property: JsonPropertyName("name")] string Name,
    [property: JsonPropertyName("transport")] string Transport = "unknown",
    [property: JsonPropertyName("status")] string Status = "configured",
    [property: JsonPropertyName("connected")] bool Connected = false,
    [property: JsonPropertyName("tools_count")] int ToolsCount = 0,
    [property: JsonPropertyName("tools")] IReadOnlyList<string>? Tools = null,
    [property: JsonPropertyName("error")] string? Error = null);

public sealed record OuroMcpServersStatus(
    [property: JsonPropertyName("configured")] int Configured = 0,
    [property: JsonPropertyName("connected")] int Connected = 0,
    [property: JsonPropertyName("failed")] int Failed = 0,
    [property: JsonPropertyName("attempted")] bool Attempted = false,
    [property: JsonPropertyName("servers")] IReadOnlyList<OuroMcpServerStatus>? Servers = null,
    [property: JsonPropertyName("diagnostics")] IReadOnlyList<string>? Diagnostics = null);

public sealed record OuroStatus(
    string Status,
    string? Message = null,
    string? Agent = null,
    bool? Ready = null,
    bool? Paused = null,
    OuroEngineInfo? Engine = null,
    [property: JsonPropertyName("lanes_complete")] OuroLanesComplete? LanesComplete = null,
    OuroLanes? Lanes = null,
    [property: JsonPropertyName("skills_count")] int? SkillsCount = null,
    [property: JsonPropertyName("plugins_count")] int? PluginsCount = null,
    [property: JsonPropertyName("pending_approvals")] int? PendingApprovals = null,
    [property: JsonPropertyName("running_jobs")] int? RunningJobs = null,
    [property: JsonPropertyName("snapshot_dirty")] bool? SnapshotDirty = null,
    [property: JsonPropertyName("mcp_servers")] OuroMcpServersStatus? McpServers = null,
    OuroRuntimeState? State = null,
    OuroDiagnosticCounts? Diagnostics = null);

public sealed record OuroContinuityItem(
    string Id,
    string Title,
    string Kind,
    string? Status = null,
    string? Schedule = null,
    string? LastRun = null,
    string? Summary = null,
    DateTimeOffset? DueAt = null);

public sealed record OuroMediaAttachment(
    string Id,
    string Handle,
    string MimeType,
    string? AltText = null,
    string? DataUrl = null,
    string? Filename = null)
{
    public bool IsImage => MimeType.StartsWith("image/", StringComparison.OrdinalIgnoreCase);

    public string DisplayLabel =>
        !string.IsNullOrWhiteSpace(AltText) ? AltText :
        !string.IsNullOrWhiteSpace(Filename) ? Filename :
        !string.IsNullOrWhiteSpace(Handle) ? Handle :
        MimeType;

    public bool TryDecodeImageBytes(out byte[] bytes)
    {
        bytes = [];
        if (string.IsNullOrWhiteSpace(DataUrl) || !DataUrl.StartsWith("data:", StringComparison.OrdinalIgnoreCase))
            return false;
        var comma = DataUrl.IndexOf(',');
        if (comma < 0 || !DataUrl[..comma].Contains(";base64", StringComparison.OrdinalIgnoreCase))
            return false;
        try
        {
            bytes = Convert.FromBase64String(DataUrl[(comma + 1)..].Trim());
            return bytes.Length > 0;
        }
        catch (FormatException)
        {
            return false;
        }
    }
}

public sealed record OuroMessage(
    string Id,
    string Role,
    string Text,
    DateTimeOffset? CreatedAt = null,
    IReadOnlyList<OuroMediaAttachment>? Attachments = null,
    bool IsStreaming = false)
{
    /// <summary>Whether there is anything for a person to read or see. Tool calls and tool results carry neither.</summary>
    public bool HasContent => !string.IsNullOrWhiteSpace(Text) || Attachments is { Count: > 0 };
}

public sealed record OuroConversation(
    string Id,
    string Title,
    string? Preview = null,
    bool Unread = false,
    IReadOnlyList<OuroMessage>? Messages = null,
    DateTimeOffset? UpdatedAt = null);

public sealed record OuroObligation(
    string Id,
    string Title,
    string? Status = null,
    DateTimeOffset? DueAt = null,
    string? Lane = null);

/// <summary>The page Ouro keeps of what it cares about, its <c>cares.md</c> (<c>cares_page</c> in <c>GET /v1/obligations</c>).</summary>
/// <param name="Text">What Ouro wrote, in Markdown; <c>null</c> when Ouro didn't send it.</param>
/// <param name="Error">Why Ouro couldn't read its own page.</param>
public sealed record OuroCaresPage(string? Text = null, string? Error = null)
{
    /// <summary>What to say instead of the page when there's nothing to read.</summary>
    public string? Note =>
        Error is not null ? $"Ouro couldn't read this page: {Error}" :
        Text is null ? "This version of Ouro doesn't share this page. Update Ouro to read it here." :
        Text.Length == 0 ? "Ouro hasn't written anything here yet." :
        null;
}

public sealed record OuroContinuitySnapshot(
    IReadOnlyList<OuroObligation> Obligations,
    IReadOnlyList<OuroContinuityItem> Habits,
    IReadOnlyList<OuroContinuityItem> ScheduledTasks,
    IReadOnlyList<OuroContinuityItem> Episodes,
    OuroCaresPage CaresPage);

public sealed record OuroSearchMatch(
    string Id,
    string Source,
    string Category,
    string Snippet,
    int? Line = null,
    string? Kind = null);

public sealed record OuroSearchResponse(
    string Query,
    IReadOnlyList<OuroSearchMatch> Matches,
    bool Truncated = false);

public static class OuroSearchCategory
{
    public static string From(string? source, string? kind)
    {
        var normalizedKind = (kind ?? "").Trim().ToLowerInvariant();
        if (normalizedKind.Length > 0)
        {
            if (normalizedKind.StartsWith("obligations", StringComparison.Ordinal)) return "obligations";
            if (normalizedKind == "scheduled_tasks") return "scheduled";
            return normalizedKind;
        }

        var normalizedSource = (source ?? "").Trim().ToLowerInvariant();
        if (normalizedSource.StartsWith("desk/diary/", StringComparison.Ordinal) || normalizedSource == "diary") return "diary";
        if (normalizedSource.StartsWith("desk/notes/", StringComparison.Ordinal) || normalizedSource == "notes") return "notes";
        if (normalizedSource.StartsWith("arc/obligations", StringComparison.Ordinal)) return "obligations";
        if (normalizedSource.StartsWith("arc/episodes", StringComparison.Ordinal)) return "episodes";
        if (normalizedSource.StartsWith("arc/cares", StringComparison.Ordinal)) return "cares";
        if (normalizedSource.StartsWith("arc/habits", StringComparison.Ordinal)) return "habits";
        if (normalizedSource.StartsWith("arc/scheduled_tasks", StringComparison.Ordinal)) return "scheduled";
        if (normalizedSource.StartsWith("arc/intentions", StringComparison.Ordinal)) return "intentions";
        if (normalizedSource.StartsWith("arc/commitments", StringComparison.Ordinal)) return "commitments";
        return "memory";
    }
}

public static partial class OuroMarkdownFormatter
{
    public static string ToReadableText(string? markdown)
    {
        if (string.IsNullOrEmpty(markdown)) return "";
        var lines = markdown.Replace("\r\n", "\n").Replace('\r', '\n').Split('\n');
        var sb = new StringBuilder(markdown.Length);
        var inCodeBlock = false;
        for (var i = 0; i < lines.Length; i++)
        {
            var line = lines[i];
            var trimmed = line.TrimStart();
            if (trimmed.StartsWith("```", StringComparison.Ordinal))
            {
                inCodeBlock = !inCodeBlock;
                continue;
            }

            if (sb.Length > 0) sb.Append('\n');
            if (inCodeBlock)
            {
                sb.Append("    ").Append(line);
                continue;
            }

            var formatted = FormatLine(line);
            sb.Append(formatted);
        }
        return sb.ToString().TrimEnd();
    }

    private static string FormatLine(string line)
    {
        var headingMatch = HeadingRegex().Match(line);
        if (headingMatch.Success)
            line = headingMatch.Groups[1].Value.Trim().ToUpperInvariant();
        else if (BulletRegex().IsMatch(line))
            line = BulletRegex().Replace(line, "$1• ");
        else if (BlockquoteRegex().IsMatch(line))
            line = BlockquoteRegex().Replace(line, "│ ");

        line = LinkRegex().Replace(line, "$1 ($2)");
        line = BoldRegex().Replace(line, "$1");
        line = BoldUnderscoreRegex().Replace(line, "$1");
        line = InlineCodeRegex().Replace(line, "$1");
        line = ItalicRegex().Replace(line, "$1");
        return line;
    }

    [GeneratedRegex(@"^\s{0,3}#{1,6}\s+(.+?)\s*#*$")]
    private static partial Regex HeadingRegex();

    [GeneratedRegex(@"^(\s*)[-*+]\s+")]
    private static partial Regex BulletRegex();

    [GeneratedRegex(@"^\s*>\s?")]
    private static partial Regex BlockquoteRegex();

    [GeneratedRegex(@"\[([^\]]+)\]\(([^)]+)\)")]
    private static partial Regex LinkRegex();

    [GeneratedRegex(@"\*\*([^*]+)\*\*")]
    private static partial Regex BoldRegex();

    [GeneratedRegex(@"__([^_]+)__")]
    private static partial Regex BoldUnderscoreRegex();

    [GeneratedRegex(@"`([^`]+)`")]
    private static partial Regex InlineCodeRegex();

    [GeneratedRegex(@"(?<!\*)\*([^*]+)\*(?!\*)")]
    private static partial Regex ItalicRegex();
}

/// <summary>A sense's own report on its health (<c>health</c> in <c>GET /v1/senses</c>).</summary>
public sealed record OuroSenseHealth(string Status, string? Detail = null);

/// <summary>One sense from <c>GET /v1/senses</c>.</summary>
/// <param name="Status">
/// The sense's health status (<c>needs_config</c>, <c>ready</c>, <c>running</c>, <c>error</c>) when it reports one;
/// otherwise <c>connected</c>, <c>configured</c> (on, not connected) or <c>disabled</c>.
/// </param>
public sealed record OuroSense(
    string Id,
    string Name,
    string Status,
    bool Paused,
    bool Enabled = true,
    bool Connected = false,
    OuroSenseHealth? Health = null)
{
    /// <summary>What the person needs to know about this sense, from the most pressing down.</summary>
    public OuroSenseCondition Condition
    {
        get
        {
            if (Paused) return new(OuroSenseConditionKind.Paused, "Paused");
            return Status.ToLowerInvariant() switch
            {
                "error" => new(OuroSenseConditionKind.Error, "Error"),
                "needs_config" => new(OuroSenseConditionKind.NeedsSetup, "Needs setup"),
                "running" => new(OuroSenseConditionKind.Healthy, "Running"),
                "ready" => new(OuroSenseConditionKind.Healthy, "Ready"),
                "connected" => new(OuroSenseConditionKind.Healthy, "Connected"),
                "configured" => new(OuroSenseConditionKind.NotConnected, "Not connected"),
                "disabled" => new(OuroSenseConditionKind.Off, "Off"),
                _ => new(OuroSenseConditionKind.Unknown, CultureInfo.InvariantCulture.TextInfo.ToTitleCase(Status.Replace('_', ' '))),
            };
        }
    }

    /// <summary>The sense's own words about its health, or a plain explanation of a state that needs one.</summary>
    public string? ConditionDetail
    {
        get
        {
            if (Health?.Detail?.Trim() is { Length: > 0 } detail) return detail;
            return Condition.Kind switch
            {
                OuroSenseConditionKind.NotConnected => "Turned on in agent.json, but its sense isn't connected to Ouro.",
                OuroSenseConditionKind.NeedsSetup => "This sense needs setup before Ouro can use it. `ouro-v2 doctor` says what's missing.",
                OuroSenseConditionKind.Error => "This sense reported an error. Check `ouro-v2 doctor` for details.",
                _ => null,
            };
        }
    }
}

public enum OuroSenseConditionKind { Paused, Error, NeedsSetup, Healthy, NotConnected, Off, Unknown }

public sealed record OuroSenseCondition(OuroSenseConditionKind Kind, string Label)
{
    /// <summary>An error, missing setup, or a sense that's on but not connected: the person has something to do.</summary>
    public bool NeedsAttention => Kind is OuroSenseConditionKind.Error or OuroSenseConditionKind.NeedsSetup or OuroSenseConditionKind.NotConnected;
}

/// <summary>A checkpoint waiting for the person, from <c>GET /v1/approvals</c>.</summary>
/// <param name="Summary">Ouro's redacted description of the request; the raw arguments are never shown.</param>
public sealed record OuroApproval(
    string Id,
    string Title,
    string Digest,
    string? Summary = null,
    string? Tool = null,
    string? SessionId = null,
    long? ExpiresAtMs = null,
    string? CheckpointId = null,
    string? MinApproverTrust = null)
{
    public DateTimeOffset? ExpiresAt => OuroJson.FromUnixMs(ExpiresAtMs);

    public bool IsExpired(DateTimeOffset now) => ExpiresAt is { } at && at <= now;
}

public sealed record OuroApprovalDecision(string Decision, string Digest);

/// <summary>The checkpoint a turn stopped at, waiting for the person (<c>TurnReport.approval</c>).</summary>
public sealed record OuroCheckpointRequest(string CheckpointId, string Digest, string? Tool = null, long? ExpiresAtMs = null);

/// <summary>What came back from one turn: a message, or a decision that resumed a turn (<c>TurnReport</c>).</summary>
public sealed record OuroTurnResult(
    string Status,
    string Text,
    string? Id = null,
    string? Session = null,
    OuroCheckpointRequest? Checkpoint = null,
    IReadOnlyList<OuroMediaAttachment>? Attachments = null)
{
    public static OuroTurnResult Parse(JsonElement raw)
    {
        if (raw.ValueKind != JsonValueKind.Object) return new OuroTurnResult("", "");
        OuroCheckpointRequest? checkpoint = null;
        if (OuroJson.Obj(raw, "approval") is { } approval &&
            OuroJson.Str(approval, "checkpoint_id") is { } checkpointId &&
            OuroJson.Str(approval, "digest") is { } digest)
        {
            checkpoint = new OuroCheckpointRequest(checkpointId, digest, OuroJson.Str(approval, "tool"), OuroJson.Long(approval, "expires_at_ms"));
        }
        var id = OuroJson.Str(raw, "id") ?? OuroJson.Str(raw, "inbound_key");
        var attachments = OuroDaemonClient.ParseAttachments(raw, id ?? "turn");
        return new OuroTurnResult(
            OuroJson.Str(raw, "status") ?? "",
            OuroJson.Str(raw, "text") ?? "",
            id,
            OuroJson.Str(raw, "session"),
            checkpoint,
            attachments.Count > 0 ? attachments : null);
    }

    /// <summary>The reply to show in the conversation. A broken loop carries a reason, not a reply.</summary>
    public string ReplyText => Status == "loop_broken" ? "" : Text;

    /// <summary>What the person should know when the turn didn't simply finish; null when it did.</summary>
    public string? Notice => Status switch
    {
        "completed" or "" => null,
        "awaiting_approval" => "Ouro is waiting for your approval before it continues.",
        "loop_broken" => string.IsNullOrWhiteSpace(Text)
            ? "Ouro stopped this turn because it was repeating itself."
            : $"Ouro stopped this turn: {Text.Trim()}",
        "cancelled" => "This turn was cancelled before Ouro finished.",
        "budget_exceeded" => "Ouro stopped this turn because it reached its budget.",
        "timed_out" => "Ouro stopped this turn because it ran out of time.",
        "duplicate" => "Ouro already handled this message.",
        "in_progress" => "Ouro is still working on this message. Its reply will appear here.",
        "abandoned" => "Ouro gave up on this turn after repeated failures. Try sending it again.",
        _ => $"Ouro finished this turn with status \u201C{Status}\u201D.",
    };
}

/// <summary>The last webhook the iMessage sense turned away, as <c>doctor</c> reports it.</summary>
public sealed record OuroWebhookRejection(int Status, string Path, string Reason, long? AtMs = null)
{
    public DateTimeOffset? At => OuroJson.FromUnixMs(AtMs);
}

/// <summary>The iMessage sense's own health, from <c>doctor</c>'s <c>imessage_health</c> (present only when Ouro could reach it).</summary>
public sealed record OuroIMessageHealth(
    bool Ok,
    int ConsecutiveSendFailures = 0,
    string? LastError = null,
    int RejectedWebhooks = 0,
    OuroWebhookRejection? LastWebhookRejection = null,
    long? LastInboundMs = null)
{
    internal static OuroIMessageHealth Parse(JsonElement obj)
    {
        OuroWebhookRejection? rejection = null;
        if (OuroJson.Obj(obj, "last_webhook_rejection") is { } last)
        {
            rejection = new OuroWebhookRejection(
                OuroJson.Int(last, "status") ?? 0,
                OuroJson.Str(last, "path") ?? "",
                OuroJson.Str(last, "reason") ?? "",
                OuroJson.Long(last, "at_ms"));
        }
        return new OuroIMessageHealth(
            OuroJson.Bool(obj, "ok") ?? false,
            OuroJson.Int(obj, "consecutive_send_failures") ?? 0,
            OuroJson.Str(obj, "last_error"),
            OuroJson.Int(obj, "rejected_webhooks") ?? 0,
            rejection,
            OuroJson.Long(obj, "last_inbound_ms"));
    }
}

/// <summary>One finding from Ouro's doctor check: what's wrong, how to repair it, and who does the repair.</summary>
/// <param name="Severity"><c>error</c>, <c>warning</c> or <c>info</c>.</param>
/// <param name="Actor"><c>agent-runnable</c>, <c>human-required</c> or <c>human-choice</c>.</param>
public sealed record OuroDiagnostic(string Severity, string Code, string Message, string? Actor = null, string? Repair = null)
{
    public string Id => $"{Code}|{Message}";

    /// <summary>Who does the repair, in the words a person uses for it.</summary>
    public string? ActorLabel => Actor switch
    {
        "agent-runnable" => "Ouro can fix this",
        "human-required" => "Needs you",
        "human-choice" => "Your call",
        _ => null,
    };

    internal static OuroDiagnostic? Parse(JsonElement obj)
    {
        if (OuroJson.Str(obj, "message") is not { Length: > 0 } message) return null;
        return new OuroDiagnostic(
            OuroJson.Str(obj, "severity") ?? "info",
            OuroJson.Str(obj, "code") ?? "",
            message,
            OuroJson.Str(obj, "actor"),
            OuroJson.Str(obj, "repair") is { Length: > 0 } repair ? repair : null);
    }
}

/// <summary>What <c>doctor</c> found that the companion shows (<c>POST /v1/actions/doctor</c>).</summary>
/// <param name="Diagnostics">Every finding, most severe first.</param>
public sealed record OuroDoctorReport(bool Ok, OuroIMessageHealth? IMessage, IReadOnlyList<OuroDiagnostic> Diagnostics);
public sealed record OuroEvent(string Type, JsonElement Data);

public enum OuroConsent { Read, Write, Consequential, PersonOnly }
public enum OuroActor { Person, Agent }

public sealed record OuroActionDefinition(
    string Id,
    OuroConsent Consent,
    string Label,
    string Description,
    string AgentDescription,
    string? Confirm = null,
    string? PersonOnlyHow = null);

public static class OuroActions
{
    public static IReadOnlyDictionary<string, OuroActionDefinition> All { get; } =
        new Dictionary<string, OuroActionDefinition>(StringComparer.Ordinal)
        {
            ["get_status"] = new("get_status", OuroConsent.Read, "Check Ouro status", "See whether Ouro is running and what needs attention.", "Read Ouro's current status."),
            ["send_message"] = new("send_message", OuroConsent.Consequential, "Send message", "Send this message to the selected conversation.", "Send after the person confirms.", "Send this message to the conversation?"),
            ["set_sense_paused"] = new("set_sense_paused", OuroConsent.Write, "Change sense activity", "Pause or resume the selected sense.", "Pause or resume one sense."),
            ["decide_checkpoint"] = new("decide_checkpoint", OuroConsent.Consequential, "Decide checkpoint", "Approve or deny a checkpoint after checking its digest.", "Record a confirmed decision for the reviewed digest.", "Apply this decision to the checkpoint with the reviewed digest?"),
            ["inspect_obligations"] = new("inspect_obligations", OuroConsent.Read, "View obligations", "See promises kept by older versions of Ouro.", "Read promises kept by older versions of Ouro."),
            ["migrate_bundle"] = new("migrate_bundle", OuroConsent.PersonOnly, "Import v1 history", "Import this agent's Ouro v1 records into its v2 store, in place.", "The person must start the import of v1 history.", PersonOnlyHow: "Open the Ouro companion and choose Import v1 history."),
        };
}

public sealed record OuroComposedSurface(string Version, string CatalogId, JsonElement Tree, JsonElement? Data = null);

public sealed record OuroComposedNode(string Id, string Component, JsonElement Props, IReadOnlyList<OuroComposedNode> Children);

public sealed record OuroComposedResult(JsonElement ToolResult)
{
    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web);

    public OuroComposedSurface? ReadOuroSurface()
    {
        if (!ToolResult.TryGetProperty("structuredContent", out var structured) ||
            !structured.TryGetProperty("ouro", out var ouro)) return null;
        var surface = ouro.Deserialize<OuroComposedSurface>(JsonOptions)
            ?? throw new InvalidDataException("structuredContent.ouro was empty. Ask Ouro to return a composed view.");
        if (surface.Tree.ValueKind != JsonValueKind.Object)
            throw new InvalidDataException("structuredContent.ouro.tree must be a composed UI node. Ask Ouro to return a corrected view.");
        Validate(surface.Tree);
        return surface;
    }

    private static void Validate(JsonElement node)
    {
        if (!node.TryGetProperty("id", out var id) || string.IsNullOrWhiteSpace(id.GetString()) ||
            !node.TryGetProperty("component", out var component) || string.IsNullOrWhiteSpace(component.GetString()) ||
            !node.TryGetProperty("props", out var props) || props.ValueKind != JsonValueKind.Object ||
            !node.TryGetProperty("children", out var children) || children.ValueKind != JsonValueKind.Array)
            throw new InvalidDataException("A composed UI node needs id, component, props, and children. Ask Ouro to return a corrected view.");
        if (props.TryGetProperty("action", out var actionNode) &&
            actionNode.ValueKind == JsonValueKind.String &&
            !OuroActions.All.ContainsKey(actionNode.GetString()!))
        {
            var action = actionNode.GetString()!;
            throw new InvalidDataException($"The composed view uses undeclared action '{action}'. Ask Ouro for a corrected view.");
        }
        foreach (var child in children.EnumerateArray()) Validate(child);
    }
}
