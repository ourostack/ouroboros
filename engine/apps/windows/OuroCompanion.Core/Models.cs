using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Text.RegularExpressions;

namespace OuroCompanion.Core;

public sealed record OuroHealth(string Status);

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
    [property: JsonPropertyName("complete")] bool? Complete = null);

public sealed record OuroLanes(
    [property: JsonPropertyName("outward")] OuroLaneConfig? Outward = null,
    [property: JsonPropertyName("inner")] OuroLaneConfig? Inner = null);

public sealed record OuroRuntimeState(
    [property: JsonPropertyName("db_present")] bool DbPresent = false,
    [property: JsonPropertyName("records")] IReadOnlyDictionary<string, int>? Records = null)
{
    public int RecordCount(string kind) =>
        Records is not null && Records.TryGetValue(kind, out var count) ? count : 0;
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
    OuroRuntimeState? State = null);

public sealed record OuroSkillInfo(string Name, string? Description = null);

public sealed record OuroPluginInfo(
    string Name,
    string? Version = null,
    IReadOnlyList<string>? Skills = null,
    IReadOnlyList<string>? McpServers = null);

public sealed record OuroContinuityItem(
    string Id,
    string Title,
    string Kind,
    string? Status = null,
    string? Schedule = null,
    string? LastRun = null,
    string? Summary = null,
    DateTimeOffset? DueAt = null);

public sealed record OuroBundleInfo(
    string? Agent = null,
    string? EngineMarker = null,
    OuroLanes? Lanes = null,
    IReadOnlyList<OuroSkillInfo>? Skills = null,
    IReadOnlyList<OuroPluginInfo>? Plugins = null,
    IReadOnlyList<OuroContinuityItem>? Habits = null,
    IReadOnlyList<OuroContinuityItem>? ScheduledTasks = null);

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
    bool IsStreaming = false);

public sealed record OuroConversation(
    string Id,
    string Title,
    string? Preview = null,
    bool Unread = false,
    IReadOnlyList<OuroMessage>? Messages = null);

public sealed record OuroObligation(
    string Id,
    string Title,
    string? Status = null,
    DateTimeOffset? DueAt = null,
    string? Lane = null);

public sealed record OuroContinuitySnapshot(
    IReadOnlyList<OuroObligation> Obligations,
    IReadOnlyList<OuroContinuityItem> Habits,
    IReadOnlyList<OuroContinuityItem> ScheduledTasks,
    IReadOnlyList<OuroContinuityItem> Episodes,
    IReadOnlyList<OuroContinuityItem> Cares);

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

public sealed record OuroSense(string Id, string Name, string Status, bool Paused);

public sealed record OuroApproval(
    string Id,
    string Title,
    string Digest,
    string? Summary = null,
    string? Tool = null,
    [property: JsonPropertyName("session_id")] string? SessionId = null,
    [property: JsonPropertyName("expires_at_ms")] long? ExpiresAtMs = null);

public sealed record OuroApprovalDecision(string Decision, string Digest);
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
            ["inspect_obligations"] = new("inspect_obligations", OuroConsent.Read, "View obligations", "See the obligations Ouro is tracking.", "Read tracked obligations."),
            ["migrate_bundle"] = new("migrate_bundle", OuroConsent.PersonOnly, "Migrate bundle", "Move this agent bundle to the selected destination.", "The person must start bundle migration.", PersonOnlyHow: "Open the Ouro companion and choose Migrate bundle."),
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
