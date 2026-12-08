using System.Text.Json.Nodes;
using Ouro.Actions;
using OuroCompanion.Core;

namespace OuroCompanion.WinUI;

internal static class CompanionComposedCatalog
{
    public const string Id = "ouroboros.companion/1";

    public static OuroComposedCatalog Create()
    {
        var actions = new JsonObject();
        foreach (var action in OuroCompanion.Core.OuroActions.All.Values)
        {
            var value = new JsonObject
            {
                ["consent"] = ConsentName(action.Consent),
                ["press"] = action.Consent switch
                {
                    OuroCompanion.Core.OuroConsent.Consequential => "confirm",
                    OuroCompanion.Core.OuroConsent.PersonOnly => "handoff",
                    _ => "run",
                },
                ["label"] = action.Label,
                ["description"] = action.Description,
                ["input"] = Inputs(action.Id),
            };
            if (action.Consent == OuroCompanion.Core.OuroConsent.PersonOnly)
            {
                value["personOnly"] = new JsonObject
                {
                    ["how"] = action.PersonOnlyHow,
                    ["refusal"] = new JsonObject
                    {
                        ["code"] = "person-only",
                        ["means"] = "Only the person can start this action.",
                        ["fix"] = action.PersonOnlyHow,
                    },
                };
            }
            actions[action.Id] = value;
        }

        var catalog = new JsonObject
        {
            ["catalogId"] = Id,
            ["components"] = new JsonObject
            {
                ["Card"] = new JsonObject(),
                ["Heading"] = new JsonObject(),
                ["Text"] = new JsonObject(),
                ["Badge"] = new JsonObject(),
                ["Stack"] = new JsonObject(),
                ["List"] = new JsonObject(),
                ["DescriptionList"] = new JsonObject(),
                ["Separator"] = new JsonObject(),
                ["Alert"] = new JsonObject(),
                ["ActionButton"] = new JsonObject(),
                ["TextField"] = new JsonObject(),
                ["Checkbox"] = new JsonObject(),
                ["Select"] = new JsonObject(),
            },
            ["metadata"] = new JsonObject
            {
                ["extensions"] = new JsonObject
                {
                    ["bot_ouroboros_hx"] = new JsonObject
                    {
                        ["set"] = "ouro",
                        ["actions"] = actions,
                    },
                },
            },
        };
        return OuroComposedCatalog.Load(catalog);
    }

    private static string ConsentName(OuroCompanion.Core.OuroConsent consent) => consent switch
    {
        OuroCompanion.Core.OuroConsent.Read => "read",
        OuroCompanion.Core.OuroConsent.Write => "write",
        OuroCompanion.Core.OuroConsent.Consequential => "consequential",
        OuroCompanion.Core.OuroConsent.PersonOnly => "person-only",
        _ => throw new ArgumentOutOfRangeException(nameof(consent)),
    };

    private static JsonObject Inputs(string action) => action switch
    {
        "send_message" => new JsonObject
        {
            ["conversationId"] = Field("Conversation", "string"),
            ["text"] = Field("Message", "string"),
        },
        "set_sense_paused" => new JsonObject
        {
            ["senseId"] = Field("Sense", "string"),
            ["paused"] = Field("Paused", "boolean"),
        },
        "decide_checkpoint" => new JsonObject
        {
            ["approvalId"] = Field("Checkpoint", "string"),
            ["decision"] = Field("Decision", "enum", "approve", "deny"),
            ["digest"] = Field("Reviewed digest", "string"),
        },
        _ => new JsonObject(),
    };

    private static JsonObject Field(string label, string kind, params string[] values)
    {
        var field = new JsonObject { ["label"] = label, ["kind"] = kind, ["optional"] = false };
        if (values.Length > 0)
            field["values"] = new JsonArray(values.Select(value => (JsonNode?)JsonValue.Create(value)).ToArray());
        return field;
    }
}
