namespace OuroCompanion.Core;

public static class OuroActionGuard
{
    public static void EnsureAllowed(OuroActionDefinition action, OuroActor actor, bool confirmed = false)
    {
        if (action.Consent == OuroConsent.PersonOnly && actor != OuroActor.Person)
            throw new InvalidOperationException($"'{action.Id}' can only be started by the person. {action.PersonOnlyHow}");
        if (action.Consent == OuroConsent.Consequential && (actor != OuroActor.Person || !confirmed))
            throw new InvalidOperationException($"'{action.Id}' needs the person's confirmation: {action.Confirm}");
    }

    public static void EnsureComposedActionAllowed(OuroActionDefinition action, bool confirmed)
    {
        if (action.Consent == OuroConsent.PersonOnly)
            throw new InvalidOperationException($"'{action.Id}' must be completed from its dedicated person-started companion flow.");
        if (action.Consent == OuroConsent.Consequential && !confirmed)
            throw new InvalidOperationException($"'{action.Id}' must be completed only after the person confirms it.");
    }

    public static void EnsureDigest(OuroApproval approval, string reviewedDigest)
    {
        if (!StringComparer.Ordinal.Equals(approval.Digest, reviewedDigest))
            throw new InvalidOperationException("The checkpoint changed after review. Refresh approvals and review the new digest before deciding.");
    }
}
