using System.ComponentModel;
using System.Runtime.CompilerServices;

namespace OuroCompanion.Core;

public sealed class OuroCompanionViewModel(OuroDaemonClient client) : INotifyPropertyChanged
{
    private string? error;
    private bool isLoading;
    private OuroHealth? health;
    private OuroStatus? status;
    private IReadOnlyList<OuroConversation> conversations = [];
    private IReadOnlyList<OuroObligation> obligations = [];
    private IReadOnlyList<OuroSense> senses = [];
    private IReadOnlyList<OuroApproval> approvals = [];
    private string? selectedConversationId;

    public event PropertyChangedEventHandler? PropertyChanged;
    public string? Error { get => error; private set => Set(ref error, value); }
    public bool IsLoading { get => isLoading; private set => Set(ref isLoading, value); }
    public OuroHealth? Health { get => health; private set => Set(ref health, value); }
    public OuroStatus? Status { get => status; private set => Set(ref status, value); }
    public IReadOnlyList<OuroConversation> Conversations { get => conversations; private set => Set(ref conversations, value); }
    public IReadOnlyList<OuroObligation> Obligations { get => obligations; private set => Set(ref obligations, value); }
    public IReadOnlyList<OuroSense> Senses { get => senses; private set => Set(ref senses, value); }
    public IReadOnlyList<OuroApproval> Approvals { get => approvals; private set => Set(ref approvals, value); }
    public string? SelectedConversationId
    {
        get => selectedConversationId;
        set
        {
            if (string.IsNullOrWhiteSpace(value) || Conversations.Any(item => item.Id == value))
                Set(ref selectedConversationId, value);
        }
    }

    public async Task RefreshAsync(CancellationToken cancellationToken = default)
    {
        IsLoading = true;
        Error = null;
        try
        {
            var healthTask = client.GetHealthAsync(cancellationToken);
            var statusTask = client.GetStatusAsync(cancellationToken);
            var conversationsTask = client.GetConversationsAsync(cancellationToken);
            var obligationsTask = client.GetObligationsAsync(cancellationToken);
            var sensesTask = client.GetSensesAsync(cancellationToken);
            var approvalsTask = client.GetApprovalsAsync(cancellationToken);
            await Task.WhenAll(healthTask, statusTask, conversationsTask, obligationsTask, sensesTask, approvalsTask).ConfigureAwait(false);
            Health = await healthTask.ConfigureAwait(false);
            Status = await statusTask.ConfigureAwait(false);
            Conversations = await conversationsTask.ConfigureAwait(false);
            Obligations = await obligationsTask.ConfigureAwait(false);
            Senses = await sensesTask.ConfigureAwait(false);
            Approvals = await approvalsTask.ConfigureAwait(false);
            if (SelectedConversationId is null || !Conversations.Any(item => item.Id == SelectedConversationId))
                SelectedConversationId = Conversations.FirstOrDefault()?.Id;
        }
        catch (Exception exception) when (exception is HttpRequestException or InvalidDataException or OperationCanceledException)
        {
            Error = $"Could not refresh Ouro. {exception.Message}";
            throw;
        }
        finally
        {
            IsLoading = false;
        }
    }

    public async Task<OuroMessage> SendMessageAsync(string conversationId, string text, bool confirmed, CancellationToken cancellationToken = default)
    {
        OuroActionGuard.EnsureAllowed(OuroActions.All["send_message"], OuroActor.Person, confirmed);
        var message = await client.SendMessageAsync(conversationId, text, cancellationToken).ConfigureAwait(false);
        var conversation = Conversations.FirstOrDefault(item => item.Id == conversationId);
        if (conversation is not null)
            Conversations = Conversations.Select(item => item.Id == conversationId
                ? item with { Messages = [.. item.Messages ?? [], message], Preview = message.Text }
                : item).ToArray();
        Error = null;
        return message;
    }

    public async Task DecideApprovalAsync(OuroApproval approval, string reviewedDigest, string decision, bool confirmed, CancellationToken cancellationToken = default)
    {
        var current = Approvals.FirstOrDefault(item => item.Id == approval.Id);
        if (current is null || current.Digest != reviewedDigest)
            throw new InvalidOperationException("The checkpoint changed after review. Refresh approvals and review the new digest before deciding.");
        OuroActionGuard.EnsureDigest(current, reviewedDigest);
        OuroActionGuard.EnsureAllowed(OuroActions.All["decide_checkpoint"], OuroActor.Person, confirmed);
        if (decision is not ("approve" or "deny")) throw new ArgumentOutOfRangeException(nameof(decision));
        await client.DecideApprovalAsync(current.Id, new OuroApprovalDecision(decision, reviewedDigest), cancellationToken).ConfigureAwait(false);
        Approvals = Approvals.Where(item => item.Id != approval.Id).ToArray();
        Error = null;
    }

    public async Task SetSensePausedAsync(OuroSense sense, bool paused, CancellationToken cancellationToken = default)
    {
        await client.InvokeActionAsync("set_sense_paused", new { senseId = sense.Id, paused }, cancellationToken).ConfigureAwait(false);
        Senses = Senses.Select(item => item.Id == sense.Id ? item with { Paused = paused } : item).ToArray();
        Error = null;
    }

    public async Task MigrateBundleAsync(string destination, OuroActor actor, CancellationToken cancellationToken = default)
    {
        OuroActionGuard.EnsureAllowed(OuroActions.All["migrate_bundle"], actor);
        if (string.IsNullOrWhiteSpace(destination))
            throw new ArgumentException("Choose a destination before migrating the bundle.", nameof(destination));
        await client.InvokeActionAsync("migrate_bundle", new { destination }, cancellationToken).ConfigureAwait(false);
        Error = null;
    }

    private void Set<T>(ref T field, T value, [CallerMemberName] string? propertyName = null)
    {
        if (EqualityComparer<T>.Default.Equals(field, value)) return;
        field = value;
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(propertyName));
    }
}
