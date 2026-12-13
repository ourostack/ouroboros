using System.Text.Json;
using System.Text.Json.Nodes;
using Ouro.Actions;
using OuroCompanion.Core;
using RuntimeAction = Ouro.Actions.OuroActionInfo;
using RuntimeConsent = Ouro.Actions.OuroConsent;

namespace OuroCompanion.WinUI;

internal static class CompanionActions
{
    private static readonly IReadOnlyList<RuntimeAction> Actions = OuroCompanion.Core.OuroActions.All.Values
        .Select(action => new RuntimeAction(
            Id: action.Id,
            Consent: ToRuntimeConsent(action.Consent),
            Label: action.Label,
            Description: action.Description,
            Agent: action.AgentDescription,
            InputSchemaJson: InputSchema(action.Id),
            RefusalJson: action.Consent == OuroCompanion.Core.OuroConsent.PersonOnly
                ? JsonSerializer.Serialize(new { code = "person-only", means = "Only the person can start this action.", fix = action.PersonOnlyHow })
                : null,
            AppAction: false,
            Idempotent: false))
        .ToArray();

    private static readonly OuroActionCatalog Catalog = new(
        Set: "ouro",
        Scheme: "ouro",
        Server: "ouro-companion",
        Version: "0.1.0",
        McpToolsJson: "[]",
        Actions: Actions);

    /// <param name="client">The Ouro to call, asked each time: after Ouro restarts, the companion talks to it on a new address.</param>
    public static OuroActionRuntime CreateRuntime(Func<OuroDaemonClient> client) =>
        new(Catalog, async (action, input, cancellationToken) =>
        {
            var result = await client().InvokeActionAsync(action.Id, input, cancellationToken).ConfigureAwait(false);
            var output = JsonNode.Parse(result.GetRawText());
            return output as JsonObject ?? new JsonObject { ["result"] = output };
        });

    private static RuntimeConsent ToRuntimeConsent(OuroCompanion.Core.OuroConsent consent) => consent switch
    {
        OuroCompanion.Core.OuroConsent.Read => RuntimeConsent.Read,
        OuroCompanion.Core.OuroConsent.Write => RuntimeConsent.Write,
        OuroCompanion.Core.OuroConsent.Consequential => RuntimeConsent.Consequential,
        OuroCompanion.Core.OuroConsent.PersonOnly => RuntimeConsent.PersonOnly,
        _ => throw new ArgumentOutOfRangeException(nameof(consent)),
    };

    private static string InputSchema(string action) => action switch
    {
        "send_message" => """{"type":"object","properties":{"conversationId":{"type":"string"},"text":{"type":"string"}},"required":["conversationId","text"],"additionalProperties":false}""",
        "set_sense_paused" => """{"type":"object","properties":{"senseId":{"type":"string"},"paused":{"type":"boolean"}},"required":["senseId","paused"],"additionalProperties":false}""",
        "decide_checkpoint" => """{"type":"object","properties":{"approvalId":{"type":"string"},"decision":{"type":"string","enum":["approve","deny"]},"digest":{"type":"string"}},"required":["approvalId","decision","digest"],"additionalProperties":false}""",
        "migrate_bundle" => """{"type":"object","properties":{"destination":{"type":"string"}},"required":["destination"],"additionalProperties":false}""",
        _ => """{"type":"object","properties":{},"additionalProperties":false}""",
    };
}
