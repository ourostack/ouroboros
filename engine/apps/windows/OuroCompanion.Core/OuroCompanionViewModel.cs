using System.ComponentModel;
using System.Runtime.CompilerServices;
using System.Runtime.ExceptionServices;
using System.Text.Json;

namespace OuroCompanion.Core;

public sealed record OuroEventEffect(
    bool RefreshApprovals = false,
    bool RefreshStatus = false,
    bool RefreshConversations = false);

/// <summary>Where the lanes' model and effort came from.</summary>
public enum OuroLaneSource
{
    /// <summary>Ouro reported them itself.</summary>
    Daemon,
    /// <summary>Read from the bundle's agent.json, which hasn't changed since Ouro started.</summary>
    AgentFile,
    /// <summary>Read from the bundle's agent.json, which changed after Ouro started: the running Ouro still uses earlier settings.</summary>
    AgentFileChangedSinceStart,
    /// <summary>Neither: the companion can't see the bundle of the Ouro it talks to.</summary>
    Unknown,
}

/// <summary>
/// The companion's view of one running Ouro. Refreshing never throws for Ouro's errors: they land in <see cref="Error"/>
/// or, when Ouro can't be reached, in <see cref="IsOffline"/>, and the companion looks for Ouro again in case it restarted.
/// </summary>
public sealed class OuroCompanionViewModel : INotifyPropertyChanged
{
    /// <summary>The actions Ouro runs that change nothing the companion shows; their <c>action_executed</c> events need no refresh.</summary>
    public static IReadOnlySet<string> ReadOnlyActions { get; } =
        new HashSet<string>(StringComparer.Ordinal) { "doctor", "search", "status", "get_status", "inspect_obligations" };

    /// <summary>The sense ids whose health <c>doctor</c> reports in <c>imessage_health</c>.</summary>
    public static IReadOnlySet<string> IMessageSenseIds { get; } =
        new HashSet<string>(StringComparer.Ordinal) { "imessage", "bluebubbles" };

    private const string StoppedWaitingNotice =
        "Stopped waiting for this reply. Ouro can't cancel a turn once it starts, so if it finishes, its reply appears here.";

    private readonly Func<Task<OuroDaemonClient?>>? rediscover;
    private readonly Func<OuroAgentSettings?>? agentSettingsLoader;
    private readonly object sync = new();
    private readonly Dictionary<string, OuroMessage> activeStreams = new(StringComparer.Ordinal);
    private readonly Dictionary<string, OuroMessage> outgoing = new(StringComparer.Ordinal);
    private readonly Dictionary<string, CancellationTokenSource> sendWaits = new(StringComparer.Ordinal);
    private readonly Dictionary<string, List<Notice>> notices = new(StringComparer.Ordinal);
    private readonly Dictionary<string, OuroConversation> localConversations = new(StringComparer.Ordinal);
    private readonly HashSet<string> localUnreadConversations = new(StringComparer.Ordinal);
    private readonly HashSet<string> decidingApprovals = new(StringComparer.Ordinal);
    private OuroDaemonClient client;
    private CancellationTokenSource? searchDebounceCts;
    private long searchSequence;

    private string? error;
    private bool isLoading;
    private bool isOffline;
    private OuroHealth? health;
    private OuroStatus? status;
    private OuroAgentSettings? agentSettings;
    private DateTimeOffset? lastRefreshedAt;
    private string eventStreamStatus = "disconnected";
    private IReadOnlyList<OuroConversation> conversations = [];
    private IReadOnlyList<OuroObligation> obligations = [];
    private IReadOnlyList<OuroContinuityItem> habits = [];
    private IReadOnlyList<OuroContinuityItem> scheduledTasks = [];
    private IReadOnlyList<OuroContinuityItem> episodes = [];
    private OuroCaresPage? caresPage;
    private IReadOnlyList<OuroSense> senses = [];
    private OuroIMessageHealth? imessageHealth;
    private IReadOnlyList<OuroDiagnostic> doctorFindings = [];
    private IReadOnlyList<OuroApproval> approvals = [];
    private string? migrationSummary;
    private string? selectedConversationId;
    private string? selectedApprovalId;
    private string searchQuery = "";
    private IReadOnlyList<OuroSearchMatch> searchMatches = [];
    private bool searchTruncated;
    private bool isSearching;
    private string? searchError;

    private sealed record Notice(OuroMessage Message, int Anchor);

    /// <param name="client">The running Ouro to talk to.</param>
    /// <param name="bundlePath">The agent bundle's folder, when the companion found Ouro through it.</param>
    /// <param name="rediscover">Looks for the running Ouro again after it stops answering, because each start gets a new address and token.</param>
    /// <param name="agentSettings">Reads the bundle's lane settings from its agent.json.</param>
    public OuroCompanionViewModel(
        OuroDaemonClient client,
        string? bundlePath = null,
        Func<Task<OuroDaemonClient?>>? rediscover = null,
        Func<OuroAgentSettings?>? agentSettings = null)
    {
        this.client = client;
        BundlePath = bundlePath;
        this.rediscover = rediscover;
        agentSettingsLoader = agentSettings;
    }

    public event PropertyChangedEventHandler? PropertyChanged;

    public string? BundlePath { get; }
    public OuroDaemonClient Client => client;

    /// <summary>Ouro's <c>host:port</c>.</summary>
    public string Address => client.Address;

    public string? Error { get => error; private set => Set(ref error, value); }
    public bool IsLoading { get => isLoading; private set => Set(ref isLoading, value); }

    /// <summary>True when the last refresh couldn't reach Ouro at all, or Ouro said it was shutting down.</summary>
    public bool IsOffline { get => isOffline; private set => Set(ref isOffline, value); }

    public OuroHealth? Health { get => health; private set => Set(ref health, value); }
    public OuroStatus? Status { get => status; private set => Set(ref status, value); }
    public OuroAgentSettings? AgentSettings { get => agentSettings; private set => Set(ref agentSettings, value); }
    public DateTimeOffset? LastRefreshedAt { get => lastRefreshedAt; private set => Set(ref lastRefreshedAt, value); }

    /// <summary><c>live</c> while Ouro's event stream is open, <c>reconnecting</c> after it drops, <c>disconnected</c> before it opens.</summary>
    public string EventStreamStatus { get => eventStreamStatus; private set => Set(ref eventStreamStatus, value); }

    public IReadOnlyList<OuroConversation> Conversations { get => conversations; private set => Set(ref conversations, value); }
    public IReadOnlyList<OuroObligation> Obligations { get => obligations; private set => Set(ref obligations, value); }
    public IReadOnlyList<OuroContinuityItem> Habits { get => habits; private set => Set(ref habits, value); }
    public IReadOnlyList<OuroContinuityItem> ScheduledTasks { get => scheduledTasks; private set => Set(ref scheduledTasks, value); }
    public IReadOnlyList<OuroContinuityItem> Episodes { get => episodes; private set => Set(ref episodes, value); }

    /// <summary>What Ouro cares about, as it wrote it; <c>null</c> until Ouro first answers.</summary>
    public OuroCaresPage? CaresPage { get => caresPage; private set => Set(ref caresPage, value); }

    public IReadOnlyList<OuroSense> Senses { get => senses; private set => Set(ref senses, value); }

    /// <summary>The iMessage sense's own health from Ouro's doctor check, when there's an iMessage sense and Ouro reached it.</summary>
    public OuroIMessageHealth? IMessageHealth { get => imessageHealth; private set => Set(ref imessageHealth, value); }

    /// <summary>The errors and warnings from Ouro's doctor check, most severe first; loaded when Ouro reports any.</summary>
    public IReadOnlyList<OuroDiagnostic> DoctorFindings { get => doctorFindings; private set => Set(ref doctorFindings, value); }

    public IReadOnlyList<OuroApproval> Approvals { get => approvals; private set => Set(ref approvals, value); }

    /// <summary>What Ouro said after the last import of v1 history.</summary>
    public string? MigrationSummary { get => migrationSummary; private set => Set(ref migrationSummary, value); }

    public string SearchQuery { get => searchQuery; private set => Set(ref searchQuery, value); }
    public IReadOnlyList<OuroSearchMatch> SearchMatches { get => searchMatches; private set => Set(ref searchMatches, value); }
    public bool SearchTruncated { get => searchTruncated; private set => Set(ref searchTruncated, value); }
    public bool IsSearching { get => isSearching; private set => Set(ref isSearching, value); }
    public string? SearchError { get => searchError; private set => Set(ref searchError, value); }

    public string? AgentName => Status?.Agent ?? Health?.Agent;
    public string? EngineVersion => Status?.Engine?.Version ?? Health?.Engine?.Version;
    public OuroLanes? EffectiveLanes => Status?.Lanes ?? AgentSettings?.Lanes;

    public OuroLaneSource LaneSource =>
        Status?.Lanes is not null ? OuroLaneSource.Daemon :
        AgentSettings is { } settings ? (settings.ChangedSinceStart ? OuroLaneSource.AgentFileChangedSinceStart : OuroLaneSource.AgentFile) :
        OuroLaneSource.Unknown;

    public int SkillsCount => Status?.SkillsCount ?? 0;
    public int PluginsCount => Status?.PluginsCount ?? 0;
    public OuroMcpServersStatus? McpServers => Status?.McpServers;
    public bool IsPaused => Status?.Paused ?? Health?.Paused ?? false;

    // Each count is null when Ouro couldn't read its records and nothing is listed: unknown, never zero.
    public int? ObligationsCount => Count(Obligations.Count, "obligations", "obligations/inner");
    public int? HabitsCount => Count(Habits.Count, "habits");
    public int? ScheduledTasksCount => Count(ScheduledTasks.Count, "scheduled_tasks");
    public int? EpisodesCount => Count(Episodes.Count, "episodes");
    public int? ContinuityTotalCount => ObligationsCount + HabitsCount + ScheduledTasksCount + EpisodesCount;

    private int? Count(int listed, params string[] kinds)
    {
        if (Status?.State is not { } state) return listed > 0 ? listed : null;
        if (state.Records is null) return listed > 0 ? listed : null;
        var measured = 0;
        foreach (var kind in kinds)
        {
            var count = state.RecordCount(kind);
            if (count is null) return listed > 0 ? listed : null;
            measured += count.Value;
        }
        return Math.Max(listed, measured);
    }

    /// <summary>Senses that need the person: an error or missing setup, or a sense that's on but not connected.</summary>
    public int SensesNeedingAttention => Senses.Count(sense => sense.Condition.NeedsAttention);

    public string? SelectedConversationId
    {
        get => selectedConversationId;
        set
        {
            if (string.IsNullOrWhiteSpace(value))
            {
                Set(ref selectedConversationId, null);
                return;
            }
            if (!Conversations.Any(item => item.Id == value)) return;
            bool removedUnread;
            lock (sync) removedUnread = localUnreadConversations.Remove(value);
            if (removedUnread)
                Conversations = Conversations.Select(item => item.Id == value ? item with { Unread = false } : item).ToArray();
            Set(ref selectedConversationId, value);
        }
    }

    public string? SelectedApprovalId
    {
        get => selectedApprovalId;
        set
        {
            if (string.IsNullOrWhiteSpace(value)) Set(ref selectedApprovalId, null);
            else if (Approvals.Any(item => item.Id == value)) Set(ref selectedApprovalId, value);
        }
    }

    public OuroApproval? SelectedApproval =>
        Approvals.FirstOrDefault(item => item.Id == SelectedApprovalId) ?? Approvals.FirstOrDefault();

    public void ReportError(Exception exception) => Error = exception.Message;

    public void DismissError() => Error = null;

    public bool IsConversationStreaming(string? conversationId)
    {
        if (string.IsNullOrWhiteSpace(conversationId)) return false;
        lock (sync) return activeStreams.ContainsKey(conversationId) || sendWaits.ContainsKey(conversationId);
    }

    /// <summary>Whether the companion itself is waiting on a reply in this conversation, so it can stop waiting.</summary>
    public bool CanStopWaiting(string? conversationId)
    {
        if (string.IsNullOrWhiteSpace(conversationId)) return false;
        lock (sync) return sendWaits.ContainsKey(conversationId);
    }

    /// <summary>Whether a decision on this approval is on its way to Ouro.</summary>
    public bool IsDeciding(string approvalId)
    {
        lock (sync) return decidingApprovals.Contains(approvalId);
    }

    /// <summary>Approvals Ouro is waiting on in this conversation.</summary>
    public IReadOnlyList<OuroApproval> ApprovalsForConversation(string? conversationId) =>
        string.IsNullOrWhiteSpace(conversationId) ? [] : Approvals.Where(item => item.SessionId == conversationId).ToArray();

    /// <summary>The conversation's messages with the companion's notices where they happened, then the person's message and Ouro's reply in progress.</summary>
    public IReadOnlyList<OuroMessage> MessagesForConversation(string? conversationId)
    {
        if (string.IsNullOrWhiteSpace(conversationId)) return [];
        var baseMessages = Conversations.FirstOrDefault(item => item.Id == conversationId)?.Messages ?? [];
        Notice[] anchored;
        OuroMessage? pending;
        OuroMessage? streaming;
        lock (sync)
        {
            anchored = notices.TryGetValue(conversationId, out var list) ? [.. list] : [];
            outgoing.TryGetValue(conversationId, out pending);
            activeStreams.TryGetValue(conversationId, out streaming);
        }
        var result = new List<OuroMessage>(baseMessages.Count + anchored.Length + 2);
        for (var index = 0; index < baseMessages.Count; index++)
        {
            result.AddRange(anchored.Where(notice => notice.Anchor == index).Select(notice => notice.Message));
            result.Add(baseMessages[index]);
        }
        result.AddRange(anchored.Where(notice => notice.Anchor >= baseMessages.Count).Select(notice => notice.Message));
        if (pending is not null) result.Add(pending);
        if (streaming is not null) result.Add(streaming);
        return result;
    }

    // Refresh

    public async Task RefreshAsync(CancellationToken cancellationToken = default)
    {
        IsLoading = true;
        try
        {
            await LoadAsync(cancellationToken);
        }
        catch (OuroDaemonException exception) when (exception.SuggestsRediscovery)
        {
            if (await TryRediscoverAsync())
            {
                try
                {
                    await LoadAsync(cancellationToken);
                    return;
                }
                catch (Exception retry) when (!IsCallerCancellation(retry, cancellationToken))
                {
                    MarkOffline(retry);
                    return;
                }
            }
            MarkOffline(exception);
        }
        catch (Exception exception) when (!IsCallerCancellation(exception, cancellationToken))
        {
            Error = exception.Message;
        }
        finally
        {
            IsLoading = false;
        }
    }

    private void MarkOffline(Exception exception)
    {
        IsOffline = true;
        if (EventStreamStatus == "live") EventStreamStatus = "reconnecting";
        ClearActiveStreams();
        Error = exception.Message;
    }

    private async Task LoadAsync(CancellationToken cancellationToken)
    {
        var current = client;
        var statusTask = Capture(() => current.GetStatusAsync(cancellationToken), cancellationToken);
        var healthTask = Capture(() => current.GetHealthAsync(cancellationToken), cancellationToken);
        var conversationsTask = Capture(() => current.GetConversationsAsync(cancellationToken), cancellationToken);
        var continuityTask = Capture(() => current.GetContinuityAsync(cancellationToken), cancellationToken);
        var sensesTask = Capture(() => current.GetSensesAsync(cancellationToken), cancellationToken);
        var approvalsTask = Capture(() => current.GetApprovalsAsync(cancellationToken), cancellationToken);
        await Task.WhenAll(statusTask, healthTask, conversationsTask, continuityTask, sensesTask, approvalsTask);

        // Status is the one Ouro always answers; without it nothing else can be trusted.
        var (loadedStatus, statusError) = await statusTask;
        if (statusError is not null) ExceptionDispatchInfo.Capture(statusError).Throw();
        Status = loadedStatus;
        IsOffline = false;
        var failures = new List<string>();

        if ((await healthTask).Value is { } loadedHealth) Health = loadedHealth;

        var (loadedConversations, conversationsError) = await conversationsTask;
        if (loadedConversations is not null) ApplyConversations(loadedConversations);
        else failures.Add($"conversations ({conversationsError?.Message})");

        var (continuity, continuityError) = await continuityTask;
        if (continuity is not null)
        {
            Obligations = continuity.Obligations;
            Habits = continuity.Habits;
            ScheduledTasks = continuity.ScheduledTasks;
            Episodes = continuity.Episodes;
            CaresPage = continuity.CaresPage;
        }
        else
        {
            failures.Add($"obligations ({continuityError?.Message})");
        }

        var (loadedSenses, sensesError) = await sensesTask;
        if (loadedSenses is not null) Senses = loadedSenses;
        else failures.Add($"senses ({sensesError?.Message})");

        var (loadedApprovals, approvalsError) = await approvalsTask;
        if (loadedApprovals is not null) ApplyApprovals(loadedApprovals);
        else failures.Add($"approvals ({approvalsError?.Message})");

        // doctor lists each problem status only counts, and reaches the iMessage sense's own health (absent when the
        // sense doesn't answer), so run it only when one of those is there to show.
        var hasIMessage = Senses.Any(sense => IMessageSenseIds.Contains(sense.Id.ToLowerInvariant()));
        var counts = Status?.Diagnostics;
        if (hasIMessage || (counts?.Error ?? 0) + (counts?.Warning ?? 0) > 0)
        {
            var (report, _) = await Capture(() => current.DoctorAsync(cancellationToken), cancellationToken);
            IMessageHealth = hasIMessage ? report?.IMessage : null;
            DoctorFindings = report?.Diagnostics.Where(item => item.Severity is "error" or "warning").ToArray() ?? [];
        }
        else
        {
            IMessageHealth = null;
            DoctorFindings = [];
        }
        AgentSettings = agentSettingsLoader?.Invoke();
        LastRefreshedAt = DateTimeOffset.Now;
        Error = failures.Count == 0 ? null : $"Ouro is running, but the companion couldn't load {string.Join("; ", failures)}.";
        NotifyComputedChanged();
    }

    private static async Task<(T? Value, Exception? Error)> Capture<T>(Func<Task<T>> operation, CancellationToken cancellationToken) where T : class
    {
        try
        {
            return (await operation(), null);
        }
        catch (Exception exception) when (!IsCallerCancellation(exception, cancellationToken))
        {
            return (null, exception);
        }
    }

    private static bool IsCallerCancellation(Exception exception, CancellationToken cancellationToken) =>
        exception is OperationCanceledException && cancellationToken.IsCancellationRequested;

    /// <summary>Looks for Ouro again; true when it found Ouro on a new address or token and switched to it.</summary>
    private async Task<bool> TryRediscoverAsync()
    {
        if (rediscover is null) return false;
        OuroDaemonClient? fresh;
        try
        {
            fresh = await rediscover();
        }
        catch (Exception exception) when (exception is OuroDaemonException or IOException or UnauthorizedAccessException or ArgumentException)
        {
            return false;
        }
        if (fresh is null || fresh.IsSameDaemon(client)) return false;
        client = fresh;
        Notify(nameof(Client));
        Notify(nameof(Address));
        return true;
    }

    private void ApplyConversations(IReadOnlyList<OuroConversation> loaded)
    {
        HashSet<string> unread;
        lock (sync) unread = [.. localUnreadConversations];
        var merged = loaded
            .Select(item => unread.Contains(item.Id) && item.Id != SelectedConversationId ? item with { Unread = true } : item)
            .ToList();
        // A conversation the person started here exists only on this PC until its first message lands.
        foreach (var (id, local) in localConversations)
        {
            if (!merged.Any(item => item.Id == id)) merged.Insert(0, local);
        }
        foreach (var item in loaded) localConversations.Remove(item.Id);
        Conversations = merged;
        if (SelectedConversationId is null || !Conversations.Any(item => item.Id == SelectedConversationId))
            SelectedConversationId = Conversations.FirstOrDefault()?.Id;
    }

    private void ApplyApprovals(IReadOnlyList<OuroApproval> loaded)
    {
        var now = DateTimeOffset.UtcNow;
        Approvals = loaded.Where(item => !item.IsExpired(now)).ToArray();
        if (SelectedApprovalId is null || !Approvals.Any(item => item.Id == SelectedApprovalId))
            SelectedApprovalId = Approvals.FirstOrDefault()?.Id;
        Notify(nameof(SelectedApproval));
    }

    public async Task RefreshApprovalsAsync(CancellationToken cancellationToken = default)
    {
        try
        {
            ApplyApprovals(await client.GetApprovalsAsync(cancellationToken));
        }
        catch (Exception exception) when (!IsCallerCancellation(exception, cancellationToken))
        {
            ReportError(exception);
        }
    }

    /// <summary>Drops approvals whose time ran out while the person was looking; Ouro no longer accepts a decision on them.</summary>
    public void PruneExpiredApprovals(DateTimeOffset? now = null)
    {
        var at = now ?? DateTimeOffset.UtcNow;
        var live = Approvals.Where(item => !item.IsExpired(at)).ToArray();
        if (live.Length == Approvals.Count) return;
        Approvals = live;
        if (SelectedApprovalId is not null && !Approvals.Any(item => item.Id == SelectedApprovalId))
            SelectedApprovalId = Approvals.FirstOrDefault()?.Id;
        Notify(nameof(SelectedApproval));
    }

    // Conversations

    /// <summary>Opens a conversation with Ouro when there's none yet. Ouro's own <c>send_message</c> uses <c>companion</c> too.</summary>
    public void StartConversation()
    {
        const string id = "companion";
        if (!Conversations.Any(item => item.Id == id))
        {
            var local = new OuroConversation(id, "Companion", Messages: []);
            localConversations[id] = local;
            Conversations = [local, .. Conversations];
        }
        SelectedConversationId = id;
    }

    /// <summary>
    /// The person pressed Send on their own words in the composer. That press is their confirmation, so it goes straight
    /// to Ouro; the reply appears in the thread, and <see cref="StopWaiting"/> lets them stop waiting for it. The outcome
    /// always lands in the thread, so this never throws.
    /// </summary>
    public async Task SendAsync(string text)
    {
        if (SelectedConversationId is not { } conversationId) return;
        var trimmed = (text ?? "").Trim();
        if (trimmed.Length == 0) return;
        var wait = new CancellationTokenSource();
        lock (sync)
        {
            if (!sendWaits.TryAdd(conversationId, wait))
            {
                wait.Dispose();
                return;
            }
        }
        Notify(nameof(Conversations));
        try
        {
            await SendMessageAsync(conversationId, trimmed, confirmed: true, wait.Token);
        }
        catch (Exception)
        {
            // SendMessageAsync already put the outcome in the thread.
        }
        finally
        {
            lock (sync) sendWaits.Remove(conversationId);
            wait.Dispose();
            Notify(nameof(Conversations));
        }
    }

    /// <summary>
    /// Stops the companion waiting for a reply. Ouro can't cancel a turn once it starts, so the person is told that its reply
    /// still appears here if it finishes.
    /// </summary>
    public void StopWaiting(string conversationId)
    {
        lock (sync)
        {
            if (sendWaits.TryGetValue(conversationId, out var wait)) wait.Cancel();
        }
    }

    public async Task<OuroTurnResult> SendMessageAsync(string conversationId, string text, bool confirmed, CancellationToken cancellationToken = default)
    {
        OuroActionGuard.EnsureAllowed(OuroActions.All["send_message"], OuroActor.Person, confirmed);
        var inboundKey = $"companion:{Guid.NewGuid():D}";
        lock (sync)
        {
            outgoing[conversationId] = new OuroMessage($"{inboundKey}:person", "user", text, DateTimeOffset.Now);
            activeStreams.TryAdd(conversationId, StreamingPlaceholder(conversationId));
        }
        Notify(nameof(Conversations));
        try
        {
            var result = await client.SendMessageAsync(conversationId, text, inboundKey, cancellationToken);
            FinishTurn(conversationId, result, result.Id ?? inboundKey);
            if (result.Checkpoint is not null) await RefreshApprovalsAsync(CancellationToken.None);
            return result;
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            SettleOutgoing(conversationId);
            AddNotice(StoppedWaitingNotice, conversationId);
            throw;
        }
        catch (OuroDaemonException exception) when (exception.Kind == OuroDaemonErrorKind.TimedOut)
        {
            SettleOutgoing(conversationId);
            AddNotice($"Ouro at {exception.Address} didn't answer within 5 minutes. If it finishes, its reply appears here.", conversationId);
            throw;
        }
        catch (Exception exception)
        {
            SettleOutgoing(conversationId);
            AddNotice($"Ouro didn't take this message: {exception.Message}", conversationId);
            throw;
        }
    }

    private static OuroMessage StreamingPlaceholder(string conversationId) =>
        new($"stream-{conversationId}", "assistant", "", DateTimeOffset.Now, IsStreaming: true);

    /// <summary>Moves the person's message into the thread and ends the "replying" state.</summary>
    private void SettleOutgoing(string conversationId)
    {
        OuroMessage? pending;
        lock (sync)
        {
            activeStreams.Remove(conversationId);
            outgoing.Remove(conversationId, out pending);
        }
        if (pending is not null) UpsertConversationMessage(conversationId, pending);
        else Notify(nameof(Conversations));
    }

    /// <summary>
    /// One turn finished, from the HTTP reply or its event, whichever comes first: both carry the same id, so the reply
    /// lands once.
    /// </summary>
    private void FinishTurn(string conversationId, OuroTurnResult result, string replyId)
    {
        SettleOutgoing(conversationId);
        var alreadyShown = Conversations.FirstOrDefault(item => item.Id == conversationId)?.Messages?.Any(message => message.Id == replyId) ?? false;
        var reply = new OuroMessage(replyId, "assistant", result.ReplyText, DateTimeOffset.Now, result.Attachments);
        if (reply.HasContent) UpsertConversationMessage(conversationId, reply);
        if (!alreadyShown && result.Notice is { } notice) AddNotice(notice, conversationId, $"{replyId}:notice");
    }

    private void AddNotice(string text, string conversationId, string? id = null)
    {
        var noticeId = id ?? $"notice-{Guid.NewGuid():D}";
        var anchor = Conversations.FirstOrDefault(item => item.Id == conversationId)?.Messages?.Count ?? 0;
        lock (sync)
        {
            if (!notices.TryGetValue(conversationId, out var list)) notices[conversationId] = list = [];
            if (list.Any(notice => notice.Message.Id == noticeId)) return;
            list.Add(new Notice(new OuroMessage(noticeId, "system", text, DateTimeOffset.Now), anchor));
        }
        Notify(nameof(Conversations));
    }

    // Search

    public Task SearchAsync(string query, CancellationToken cancellationToken = default)
    {
        CancelPendingDebounce();
        var trimmed = (query ?? "").Trim();
        var sequence = Interlocked.Increment(ref searchSequence);
        return ExecuteSearchAsync(trimmed, sequence, cancellationToken);
    }

    public async Task<bool> SearchDebouncedAsync(string query, int delayMilliseconds = 250, CancellationToken cancellationToken = default)
    {
        var debounce = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        var token = debounce.Token;
        var previous = Interlocked.Exchange(ref searchDebounceCts, debounce);
        try { previous?.Cancel(); } catch (ObjectDisposedException) { }

        var trimmed = (query ?? "").Trim();
        var sequence = Interlocked.Increment(ref searchSequence);
        SearchQuery = trimmed;
        SearchError = null;
        try
        {
            if (trimmed.Length == 0)
            {
                SearchMatches = [];
                SearchTruncated = false;
                IsSearching = false;
                return true;
            }

            IsSearching = true;
            if (delayMilliseconds > 0) await Task.Delay(delayMilliseconds, token);
            if (token.IsCancellationRequested || sequence != Volatile.Read(ref searchSequence)) return false;
            await ExecuteSearchAsync(trimmed, sequence, token);
            return sequence == Volatile.Read(ref searchSequence);
        }
        catch (OperationCanceledException)
        {
            return false;
        }
        finally
        {
            Interlocked.CompareExchange(ref searchDebounceCts, null, debounce);
            debounce.Dispose();
        }
    }

    private void CancelPendingDebounce()
    {
        var pending = Interlocked.Exchange(ref searchDebounceCts, null);
        if (pending is null) return;
        try { pending.Cancel(); } catch (ObjectDisposedException) { }
    }

    private async Task ExecuteSearchAsync(string trimmed, long sequence, CancellationToken cancellationToken)
    {
        SearchQuery = trimmed;
        SearchError = null;
        if (trimmed.Length == 0)
        {
            SearchMatches = [];
            SearchTruncated = false;
            IsSearching = false;
            return;
        }

        IsSearching = true;
        try
        {
            var response = await client.SearchAsync(trimmed, cancellationToken);
            if (sequence != Volatile.Read(ref searchSequence)) return;
            SearchMatches = response.Matches;
            SearchTruncated = response.Truncated;
            SearchError = null;
        }
        catch (OperationCanceledException)
        {
            // Superseded by a newer query.
        }
        catch (OuroDaemonException exception)
        {
            if (sequence != Volatile.Read(ref searchSequence)) return;
            SearchMatches = [];
            SearchTruncated = false;
            SearchError = exception.Message;
        }
        finally
        {
            if (sequence == Volatile.Read(ref searchSequence)) IsSearching = false;
        }
    }

    // Events

    public OuroEventEffect ApplyEvent(OuroEvent ev)
    {
        var data = ev.Data;
        var session = OuroJson.Str(data, "session") ?? OuroJson.Str(data, "conversationId") ?? OuroJson.Str(data, "conversation_id");
        var hasSession = !string.IsNullOrWhiteSpace(session);

        switch (ev.Type)
        {
            case "hello":
                EventStreamStatus = "live";
                IsOffline = false;
                return new OuroEventEffect();

            case "turn_started":
                if (hasSession)
                {
                    lock (sync) activeStreams.TryAdd(session!, StreamingPlaceholder(session!));
                    Notify(nameof(Conversations));
                }
                return new OuroEventEffect();

            case "turn_delta":
            case "message_delta":
            case "text_delta":
            case "stream_delta":
                // Ouro's Control API doesn't stream text yet; when it does, the reply fills in here as it's written.
                if (hasSession)
                {
                    var delta = OuroJson.Str(data, "delta") ?? OuroJson.Str(data, "text") ?? "";
                    var replace = OuroJson.Bool(data, "replace") ?? false;
                    var attachments = OuroDaemonClient.ParseAttachments(data, $"stream-{session}");
                    lock (sync)
                    {
                        activeStreams.TryGetValue(session!, out var current);
                        activeStreams[session!] = new OuroMessage(
                            $"stream-{session}",
                            OuroJson.Str(data, "role") ?? "assistant",
                            replace ? delta : (current?.Text ?? "") + delta,
                            current?.CreatedAt ?? DateTimeOffset.Now,
                            attachments.Count > 0 ? attachments : current?.Attachments,
                            IsStreaming: true);
                    }
                    Notify(nameof(Conversations));
                }
                return new OuroEventEffect();

            case "turn_completed":
            {
                if (!hasSession) return new OuroEventEffect(RefreshStatus: true);
                var result = OuroTurnResult.Parse(data);
                FinishTurn(session!, result, result.Id ?? $"{session}-done-{DateTimeOffset.UtcNow.ToUnixTimeMilliseconds()}");
                if (!string.Equals(session, SelectedConversationId, StringComparison.Ordinal))
                {
                    lock (sync) localUnreadConversations.Add(session!);
                    Conversations = Conversations.Select(item => item.Id == session ? item with { Unread = true } : item).ToArray();
                }
                return new OuroEventEffect(RefreshStatus: true);
            }

            case "approval_required":
                if (hasSession)
                {
                    var result = OuroTurnResult.Parse(data);
                    FinishTurn(session!, result, result.Id ?? $"{session}-approval");
                }
                return new OuroEventEffect(RefreshApprovals: true, RefreshStatus: true);

            case "approval_decided":
                if (OuroJson.Str(data, "checkpoint_id") is { } checkpointId)
                {
                    var decided = Approvals.FirstOrDefault(item => (item.CheckpointId ?? item.Id) == checkpointId);
                    Approvals = Approvals.Where(item => (item.CheckpointId ?? item.Id) != checkpointId).ToArray();
                    if (SelectedApprovalId is not null && !Approvals.Any(item => item.Id == SelectedApprovalId))
                        SelectedApprovalId = Approvals.FirstOrDefault()?.Id;
                    if (decided?.SessionId is { } decidedSession)
                    {
                        var tool = decided.Tool is { } name ? $"`{name}`" : "a checkpoint";
                        var approved = OuroJson.Bool(data, "approved") ?? false;
                        AddNotice(approved ? $"Approved {tool}." : $"Denied {tool}.", decidedSession, $"decision-{decided.Id}");
                        if (data.ValueKind == JsonValueKind.Object && data.TryGetProperty("result", out var raw))
                            FinishTurn(decidedSession, OuroTurnResult.Parse(raw), $"decided-{checkpointId}");
                    }
                }
                return new OuroEventEffect(RefreshApprovals: true, RefreshStatus: true);

            case "pause_changed":
                if (OuroJson.Str(data, "senseId") is { } senseId && OuroJson.Bool(data, "paused") is { } paused)
                    Senses = Senses.Select(item => item.Id == senseId ? item with { Paused = paused } : item).ToArray();
                return new OuroEventEffect(RefreshStatus: true);

            case "action_executed":
                return new OuroEventEffect(RefreshStatus: !ReadOnlyActions.Contains(OuroJson.Str(data, "action") ?? ""));

            case "shutdown":
                EventStreamStatus = "reconnecting";
                IsOffline = true;
                ClearActiveStreams();
                return new OuroEventEffect();

            default:
                return new OuroEventEffect();
        }
    }

    public void ClearActiveStreams()
    {
        bool hadAny;
        lock (sync)
        {
            hadAny = activeStreams.Count > 0;
            activeStreams.Clear();
        }
        if (hadAny) Notify(nameof(Conversations));
    }

    /// <summary>
    /// Follows Ouro's live events until <paramref name="cancellationToken"/> is cancelled. When the stream drops it looks
    /// for Ouro again, since a restart means a new address and token, then reconnects with a growing pause.
    /// </summary>
    public async Task RunEventLoopAsync(CancellationToken cancellationToken)
    {
        var backoffSeconds = 1;
        var reconnected = false;
        while (!cancellationToken.IsCancellationRequested)
        {
            try
            {
                await foreach (var ev in client.ReadEventsAsync(cancellationToken))
                {
                    backoffSeconds = 1;
                    var effect = ApplyEvent(ev);
                    if (reconnected || effect.RefreshStatus)
                    {
                        reconnected = false;
                        await RefreshAsync(cancellationToken);
                    }
                    else if (effect.RefreshApprovals)
                    {
                        await RefreshApprovalsAsync(cancellationToken);
                    }
                }
            }
            catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
            {
                return;
            }
            catch (Exception)
            {
                // Handled below: the stream ended either way, and the companion reconnects.
            }
            if (cancellationToken.IsCancellationRequested) return;
            reconnected = true;
            EventStreamStatus = "reconnecting";
            ClearActiveStreams();
            // Ouro may have restarted on a new address and token; look before waiting.
            if (await TryRediscoverAsync())
            {
                backoffSeconds = 1;
                await RefreshAsync(cancellationToken);
                continue;
            }
            try
            {
                await Task.Delay(TimeSpan.FromSeconds(backoffSeconds), cancellationToken);
            }
            catch (OperationCanceledException)
            {
                return;
            }
            backoffSeconds = Math.Min(backoffSeconds * 2, 10);
        }
    }

    // Actions

    public async Task SetSensePausedAsync(OuroSense sense, bool paused, CancellationToken cancellationToken = default)
    {
        await client.InvokeActionAsync("set_sense_paused", new { senseId = sense.Id, paused }, cancellationToken);
        Senses = Senses.Select(item => item.Id == sense.Id ? item with { Paused = paused } : item).ToArray();
        Error = null;
    }

    /// <summary>
    /// The person pressed Approve or Deny on a checkpoint card. The card shows what Ouro asked for and the digest they
    /// reviewed, so that press is their confirmation. Errors land in <see cref="Error"/>.
    /// </summary>
    public async Task DecideAsync(OuroApproval approval, string decision)
    {
        try
        {
            await DecideApprovalAsync(approval, approval.Digest, decision, confirmed: true);
        }
        catch (Exception exception) when (exception is OuroDaemonException or InvalidOperationException or OperationCanceledException)
        {
            ReportError(exception);
        }
    }

    /// <param name="decision"><c>approve</c> or <c>deny</c>.</param>
    public async Task DecideApprovalAsync(OuroApproval approval, string reviewedDigest, string decision, bool confirmed, CancellationToken cancellationToken = default)
    {
        if (decision is not ("approve" or "deny"))
            throw new ArgumentOutOfRangeException(nameof(decision), decision, "Decide with approve or deny.");
        var current = Approvals.FirstOrDefault(item => item.Id == approval.Id) ?? throw OuroActionGuard.StaleDigest();
        OuroActionGuard.EnsureDigest(current, reviewedDigest);
        OuroActionGuard.EnsureAllowed(OuroActions.All["decide_checkpoint"], OuroActor.Person, confirmed);
        if (current.IsExpired(DateTimeOffset.UtcNow))
        {
            PruneExpiredApprovals();
            throw OuroDaemonException.InvalidConfiguration("This checkpoint expired before it was decided, so Ouro won't act on it. Ask Ouro again if it's still needed.");
        }
        lock (sync)
        {
            if (!decidingApprovals.Add(current.Id)) return;
        }
        Notify(nameof(Approvals));
        try
        {
            var result = await client.DecideApprovalAsync(current.Id, new OuroApprovalDecision(decision, reviewedDigest), cancellationToken);
            Approvals = Approvals.Where(item => item.Id != current.Id).ToArray();
            if (SelectedApprovalId == current.Id) SelectedApprovalId = Approvals.FirstOrDefault()?.Id;
            Notify(nameof(SelectedApproval));
            if (current.SessionId is { } session)
            {
                var tool = current.Tool is { } name ? $"`{name}`" : "this step";
                AddNotice(decision == "approve" ? $"You approved {tool}." : $"You denied {tool}.", session, $"decision-{current.Id}");
                FinishTurn(session, result, $"decided-{current.CheckpointId ?? current.Id}");
            }
            Error = null;
        }
        finally
        {
            lock (sync) decidingApprovals.Remove(current.Id);
            Notify(nameof(Approvals));
        }
    }

    /// <summary>Imports this bundle's Ouro v1 history into its v2 store, in place (Ouro's <c>migrate_bundle</c>).</summary>
    public async Task MigrateBundleAsync(string destination, OuroActor actor, CancellationToken cancellationToken = default)
    {
        if (string.IsNullOrWhiteSpace(destination))
            throw OuroDaemonException.InvalidConfiguration("Choose a destination before migrating the bundle.");
        OuroActionGuard.EnsureAllowed(OuroActions.All["migrate_bundle"], actor);
        var result = await client.InvokeActionAsync("migrate_bundle", new Dictionary<string, string> { ["destination"] = destination }, cancellationToken);
        MigrationSummary = OuroJson.Str(result, "result") ?? (OuroJson.Obj(result, "outcome") is { } outcome ? OuroJson.Str(outcome, "summary") : null);
        Error = null;
    }

    private void UpsertConversationMessage(string conversationId, OuroMessage message)
    {
        var now = DateTimeOffset.Now;
        var existing = Conversations.FirstOrDefault(item => item.Id == conversationId);
        if (existing is null)
        {
            Conversations = [new OuroConversation(conversationId, conversationId, message.Text, Messages: [message], UpdatedAt: now), .. Conversations];
            return;
        }
        var current = existing.Messages ?? [];
        var index = -1;
        for (var i = 0; i < current.Count; i++)
        {
            if (string.Equals(current[i].Id, message.Id, StringComparison.Ordinal))
            {
                index = i;
                break;
            }
        }
        IReadOnlyList<OuroMessage> next = index >= 0
            ? current.Select((item, i) => i == index ? message : item).ToArray()
            : [.. current, message];
        Conversations = Conversations.Select(item => item.Id == conversationId
            ? item with { Messages = next, UpdatedAt = now, Preview = string.IsNullOrWhiteSpace(message.Text) ? item.Preview : message.Text }
            : item).ToArray();
    }

    private void NotifyComputedChanged()
    {
        foreach (var name in new[]
        {
            nameof(AgentName), nameof(EngineVersion), nameof(EffectiveLanes), nameof(LaneSource), nameof(SkillsCount),
            nameof(PluginsCount), nameof(McpServers), nameof(IsPaused), nameof(ObligationsCount), nameof(HabitsCount),
            nameof(ScheduledTasksCount), nameof(EpisodesCount), nameof(ContinuityTotalCount),
            nameof(SensesNeedingAttention), nameof(SelectedApproval),
        })
        {
            Notify(name);
        }
    }

    private void Notify(string propertyName) => PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(propertyName));

    private void Set<T>(ref T field, T value, [CallerMemberName] string? propertyName = null)
    {
        if (EqualityComparer<T>.Default.Equals(field, value)) return;
        field = value;
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(propertyName));
    }
}
