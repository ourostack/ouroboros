using System.Text.Json;

namespace OuroCompanion.Core;

public sealed record OuroHealth(string Status);
public sealed record OuroStatus(string Status, string? Message = null);
public sealed record OuroMessage(string Id, string Role, string Text, DateTimeOffset? CreatedAt = null);
public sealed record OuroConversation(string Id, string Title, string? Preview = null, bool Unread = false, IReadOnlyList<OuroMessage>? Messages = null);
public sealed record OuroObligation(string Id, string Title, string? Status = null, DateTimeOffset? DueAt = null);
public sealed record OuroSense(string Id, string Name, string Status, bool Paused);
public sealed record OuroApproval(string Id, string Title, string Digest, string? Summary = null);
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
