using System.ComponentModel;
using System.Runtime.CompilerServices;
using System.Text.Json;

namespace OuroCompanion.Core;

public sealed record OuroEventEffect(
    bool RefreshApprovals = false,
    bool RefreshStatus = false,
    bool RefreshConversations = false);

public sealed class OuroCompanionViewModel(OuroDaemonClient client) : INotifyPropertyChanged
{
    private string? error;
    private bool isLoading;
    private OuroHealth? health;
    private OuroStatus? status;
    private OuroBundleInfo? bundle;
    private bool bundleUnavailable;
    private DateTimeOffset? lastRefreshedAt;
    private string eventStreamStatus = "disconnected";
    private IReadOnlyList<OuroConversation> conversations = [];
    private IReadOnlyList<OuroObligation> obligations = [];
    private IReadOnlyList<OuroContinuityItem> habits = [];
    private IReadOnlyList<OuroContinuityItem> scheduledTasks = [];
    private IReadOnlyList<OuroContinuityItem> episodes = [];
    private IReadOnlyList<OuroContinuityItem> cares = [];
    private IReadOnlyList<OuroSense> senses = [];
    private IReadOnlyList<OuroApproval> approvals = [];
    private string? selectedConversationId;
    private string? selectedApprovalId;
    private string searchQuery = "";
    private IReadOnlyList<OuroSearchMatch> searchMatches = [];
    private bool searchTruncated;
    private bool isSearching;
    private string? searchError;
    private readonly object sync = new();
    private readonly Dictionary<string, OuroMessage> activeStreams = new(StringComparer.Ordinal);
    private readonly HashSet<string> localUnreadConversations = new(StringComparer.Ordinal);
    private CancellationTokenSource? searchDebounceCts;
    private long searchSequence;

    public event PropertyChangedEventHandler? PropertyChanged;

    public string? Error { get => error; private set => Set(ref error, value); }
    public bool IsLoading { get => isLoading; private set => Set(ref isLoading, value); }
    public OuroHealth? Health { get => health; private set => Set(ref health, value); }
    public OuroStatus? Status { get => status; private set => Set(ref status, value); }
    public OuroBundleInfo? Bundle { get => bundle; private set => Set(ref bundle, value); }
    public bool BundleUnavailable { get => bundleUnavailable; private set => Set(ref bundleUnavailable, value); }
    public DateTimeOffset? LastRefreshedAt { get => lastRefreshedAt; private set => Set(ref lastRefreshedAt, value); }
    public string EventStreamStatus
    {
        get => eventStreamStatus;
        set => Set(ref eventStreamStatus, value);
    }

    public IReadOnlyList<OuroConversation> Conversations { get => conversations; private set => Set(ref conversations, value); }
    public IReadOnlyList<OuroObligation> Obligations { get => obligations; private set => Set(ref obligations, value); }
    public IReadOnlyList<OuroContinuityItem> Habits { get => habits; private set => Set(ref habits, value); }
    public IReadOnlyList<OuroContinuityItem> ScheduledTasks { get => scheduledTasks; private set => Set(ref scheduledTasks, value); }
    public IReadOnlyList<OuroContinuityItem> Episodes { get => episodes; private set => Set(ref episodes, value); }
    public IReadOnlyList<OuroContinuityItem> Cares { get => cares; private set => Set(ref cares, value); }
    public IReadOnlyList<OuroSense> Senses { get => senses; private set => Set(ref senses, value); }
    public IReadOnlyList<OuroApproval> Approvals { get => approvals; private set => Set(ref approvals, value); }

    public string SearchQuery { get => searchQuery; private set => Set(ref searchQuery, value); }
    public IReadOnlyList<OuroSearchMatch> SearchMatches { get => searchMatches; private set => Set(ref searchMatches, value); }
    public bool SearchTruncated { get => searchTruncated; private set => Set(ref searchTruncated, value); }
    public bool IsSearching { get => isSearching; private set => Set(ref isSearching, value); }
    public string? SearchError { get => searchError; private set => Set(ref searchError, value); }

    public string? EngineVersion => Status?.Engine?.Version;
    public OuroLanes? EffectiveLanes => Status?.Lanes ?? Bundle?.Lanes;
    public IReadOnlyList<OuroSkillInfo> Skills => Bundle?.Skills ?? [];
    public IReadOnlyList<OuroPluginInfo> Plugins => Bundle?.Plugins ?? [];
    public int SkillsCount => Status?.SkillsCount ?? Skills.Count;
    public OuroMcpServersStatus? McpServers => Status?.McpServers;

    public int ObligationsCount => Math.Max(
        Obligations.Count,
        (Status?.State?.RecordCount("obligations") ?? 0) + (Status?.State?.RecordCount("obligations/inner") ?? 0));
    public int HabitsCount => Math.Max(Habits.Count, Status?.State?.RecordCount("habits") ?? 0);
    public int ScheduledTasksCount => Math.Max(ScheduledTasks.Count, Status?.State?.RecordCount("scheduled_tasks") ?? 0);
    public int EpisodesCount => Math.Max(Episodes.Count, Status?.State?.RecordCount("episodes") ?? 0);
    public int CaresCount => Math.Max(Cares.Count, Status?.State?.RecordCount("cares") ?? 0);
    public int ContinuityTotalCount => ObligationsCount + HabitsCount + ScheduledTasksCount + EpisodesCount + CaresCount;

    public string? SelectedConversationId
    {
        get => selectedConversationId;
        set
        {
            if (string.IsNullOrWhiteSpace(value))
            {
                Set(ref selectedConversationId, value);
                return;
            }
            if (Conversations.Any(item => item.Id == value))
            {
                bool removedUnread;
                lock (sync) removedUnread = localUnreadConversations.Remove(value);
                if (removedUnread)
                {
                    Conversations = Conversations.Select(item => item.Id == value ? item with { Unread = false } : item).ToArray();
                }
                Set(ref selectedConversationId, value);
            }
        }
    }

    public string? SelectedApprovalId
    {
        get => selectedApprovalId;
        set
        {
            if (string.IsNullOrWhiteSpace(value) || Approvals.Any(item => item.Id == value))
                Set(ref selectedApprovalId, value);
        }
    }

    public OuroApproval? SelectedApproval =>
        Approvals.FirstOrDefault(item => item.Id == SelectedApprovalId) ?? Approvals.FirstOrDefault();

    public bool IsConversationStreaming(string? conversationId)
    {
        if (string.IsNullOrWhiteSpace(conversationId)) return false;
        lock (sync) return activeStreams.ContainsKey(conversationId);
    }

    public IReadOnlyList<OuroMessage> MessagesForConversation(string? conversationId)
    {
        if (string.IsNullOrWhiteSpace(conversationId)) return [];
        var conversation = Conversations.FirstOrDefault(item => item.Id == conversationId);
        var baseMessages = conversation?.Messages ?? [];
        OuroMessage? streaming;
        lock (sync) activeStreams.TryGetValue(conversationId, out streaming);
        if (streaming is null)
            return baseMessages;
        return [.. baseMessages, streaming];
    }

    public async Task RefreshAsync(CancellationToken cancellationToken = default)
    {
        IsLoading = true;
        Error = null;
        try
        {
            var healthTask = client.GetHealthAsync(cancellationToken);
            var statusTask = client.GetStatusAsync(cancellationToken);
            var bundleTask = TryLoadBundleAsync(cancellationToken);
            var conversationsTask = client.GetConversationsAsync(cancellationToken);
            var continuityTask = client.GetContinuityAsync(cancellationToken);
            var sensesTask = client.GetSensesAsync(cancellationToken);
            var approvalsTask = client.GetApprovalsAsync(cancellationToken);

            await Task.WhenAll(healthTask, statusTask, bundleTask, conversationsTask, continuityTask, sensesTask, approvalsTask);

            Health = await healthTask;
            Status = await statusTask;
            var fetchedConversations = await conversationsTask;
            HashSet<string> unreadSnapshot;
            lock (sync) unreadSnapshot = [.. localUnreadConversations];
            Conversations = fetchedConversations
                .Select(c => unreadSnapshot.Contains(c.Id) && c.Id != SelectedConversationId
                    ? c with { Unread = true }
                    : c)
                .ToArray();

            var continuity = await continuityTask;
            var (loadedBundle, unavailable) = await bundleTask;
            Bundle = loadedBundle;
            BundleUnavailable = unavailable;

            Obligations = continuity.Obligations;
            Habits = continuity.Habits.Count > 0 ? continuity.Habits : (loadedBundle?.Habits ?? []);
            ScheduledTasks = continuity.ScheduledTasks.Count > 0 ? continuity.ScheduledTasks : (loadedBundle?.ScheduledTasks ?? []);
            Episodes = continuity.Episodes;
            Cares = continuity.Cares;
            Senses = await sensesTask;
            Approvals = await approvalsTask;
            LastRefreshedAt = DateTimeOffset.UtcNow;

            if (SelectedConversationId is null || !Conversations.Any(item => item.Id == SelectedConversationId))
                SelectedConversationId = Conversations.FirstOrDefault()?.Id;
            if (SelectedApprovalId is null || !Approvals.Any(item => item.Id == SelectedApprovalId))
                SelectedApprovalId = Approvals.FirstOrDefault()?.Id;

            NotifyComputedChanged();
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

    public async Task RefreshApprovalsAsync(CancellationToken cancellationToken = default)
    {
        Approvals = await client.GetApprovalsAsync(cancellationToken);
        if (SelectedApprovalId is null || !Approvals.Any(item => item.Id == SelectedApprovalId))
            SelectedApprovalId = Approvals.FirstOrDefault()?.Id;
    }

    public async Task<OuroMessage> SendMessageAsync(string conversationId, string text, bool confirmed, CancellationToken cancellationToken = default)
    {
        OuroActionGuard.EnsureAllowed(OuroActions.All["send_message"], OuroActor.Person, confirmed);
        try
        {
            var message = await client.SendMessageAsync(conversationId, text, cancellationToken);
            lock (sync) activeStreams.Remove(conversationId);
            UpsertConversationMessage(conversationId, message);
            Error = null;
            return message;
        }
        catch
        {
            lock (sync) activeStreams.Remove(conversationId);
            PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Conversations)));
            throw;
        }
    }

    public Task SearchAsync(string query, CancellationToken cancellationToken = default)
    {
        CancelPendingDebounce();
        var trimmed = (query ?? "").Trim();
        var seq = Interlocked.Increment(ref searchSequence);
        return ExecuteSearchAsync(trimmed, seq, cancellationToken);
    }

    public async Task<bool> SearchDebouncedAsync(string query, int delayMilliseconds = 250, CancellationToken cancellationToken = default)
    {
        var cts = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        var token = cts.Token;
        var previous = Interlocked.Exchange(ref searchDebounceCts, cts);
        try { previous?.Cancel(); } catch (ObjectDisposedException) { }

        var trimmed = (query ?? "").Trim();
        var seq = Interlocked.Increment(ref searchSequence);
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
            if (delayMilliseconds > 0)
                await Task.Delay(delayMilliseconds, token);
            if (token.IsCancellationRequested || seq != Volatile.Read(ref searchSequence))
                return false;

            await ExecuteSearchAsync(trimmed, seq, token);
            return seq == Volatile.Read(ref searchSequence);
        }
        catch (OperationCanceledException)
        {
            return false;
        }
        finally
        {
            Interlocked.CompareExchange(ref searchDebounceCts, null, cts);
            cts.Dispose();
        }
    }

    private void CancelPendingDebounce()
    {
        var pending = Interlocked.Exchange(ref searchDebounceCts, null);
        if (pending is null) return;
        try { pending.Cancel(); } catch (ObjectDisposedException) { }
    }

    private async Task ExecuteSearchAsync(string trimmed, long seq, CancellationToken cancellationToken)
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
            if (seq != Volatile.Read(ref searchSequence)) return;
            SearchMatches = response.Matches;
            SearchTruncated = response.Truncated;
            SearchError = null;
        }
        catch (OperationCanceledException)
        {
            // Superseded by a newer query.
        }
        catch (Exception exception) when (exception is HttpRequestException or InvalidDataException)
        {
            if (seq != Volatile.Read(ref searchSequence)) return;
            SearchMatches = [];
            SearchTruncated = false;
            SearchError = exception.Message;
        }
        finally
        {
            if (seq == Volatile.Read(ref searchSequence))
                IsSearching = false;
        }
    }

    public OuroEventEffect ApplyEvent(OuroEvent ev)
    {
        var data = ev.Data;
        var session = ReadString(data, "session") ?? ReadString(data, "conversationId") ?? ReadString(data, "conversation_id");

        switch (ev.Type)
        {
            case "hello":
                EventStreamStatus = "live";
                return new OuroEventEffect();

            case "turn_started":
                if (!string.IsNullOrWhiteSpace(session))
                {
                    lock (sync)
                    {
                        if (!activeStreams.ContainsKey(session))
                        {
                            activeStreams[session] = new OuroMessage(
                                Id: $"stream-{session}",
                                Role: "assistant",
                                Text: "",
                                CreatedAt: DateTimeOffset.UtcNow,
                                IsStreaming: true);
                        }
                    }
                    PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Conversations)));
                }
                return new OuroEventEffect();

            case "turn_delta":
            case "message_delta":
            case "text_delta":
            case "stream_delta":
                if (!string.IsNullOrWhiteSpace(session))
                {
                    var delta = ReadString(data, "delta") ?? ReadString(data, "text") ?? "";
                    var replace = ReadBool(data, "replace") ?? false;
                    var attachments = OuroDaemonClient.ParseAttachments(data, $"stream-{session}");
                    lock (sync)
                    {
                        activeStreams.TryGetValue(session, out var current);
                        var nextText = replace ? delta : (current?.Text ?? "") + delta;
                        var mergedAttachments = attachments.Count > 0 ? attachments : current?.Attachments;
                        activeStreams[session] = new OuroMessage(
                            Id: $"stream-{session}",
                            Role: ReadString(data, "role") ?? "assistant",
                            Text: nextText,
                            CreatedAt: current?.CreatedAt ?? DateTimeOffset.UtcNow,
                            Attachments: mergedAttachments,
                            IsStreaming: true);
                    }
                    PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Conversations)));
                }
                return new OuroEventEffect();

            case "turn_completed":
                if (!string.IsNullOrWhiteSpace(session))
                {
                    lock (sync) activeStreams.Remove(session);
                    var completed = OuroDaemonClient.ParseMessage(data, fallbackId: $"{session}-done-{DateTimeOffset.UtcNow.ToUnixTimeMilliseconds()}");
                    UpsertConversationMessage(session, completed);
                    if (!string.Equals(session, SelectedConversationId, StringComparison.Ordinal))
                    {
                        lock (sync) localUnreadConversations.Add(session);
                        Conversations = Conversations.Select(c => c.Id == session ? c with { Unread = true } : c).ToArray();
                    }
                }
                return new OuroEventEffect(RefreshStatus: true);

            case "approval_required":
                if (!string.IsNullOrWhiteSpace(session))
                {
                    lock (sync) activeStreams.Remove(session);
                    PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Conversations)));
                }
                return new OuroEventEffect(RefreshApprovals: true, RefreshStatus: true);

            case "approval_decided":
                return new OuroEventEffect(RefreshApprovals: true, RefreshStatus: true);

            case "pause_changed":
            case "action_executed":
                return new OuroEventEffect(RefreshStatus: true);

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
        if (!hadAny) return;
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Conversations)));
    }

    public async Task DecideApprovalAsync(OuroApproval approval, string reviewedDigest, string decision, bool confirmed, CancellationToken cancellationToken = default)
    {
        var current = Approvals.FirstOrDefault(item => item.Id == approval.Id);
        if (current is null || current.Digest != reviewedDigest)
            throw new InvalidOperationException("The checkpoint changed after review. Refresh approvals and review the new digest before deciding.");
        OuroActionGuard.EnsureDigest(current, reviewedDigest);
        OuroActionGuard.EnsureAllowed(OuroActions.All["decide_checkpoint"], OuroActor.Person, confirmed);
        if (decision is not ("approve" or "deny")) throw new ArgumentOutOfRangeException(nameof(decision));
        await client.DecideApprovalAsync(current.Id, new OuroApprovalDecision(decision, reviewedDigest), cancellationToken);
        Approvals = Approvals.Where(item => item.Id != approval.Id).ToArray();
        if (SelectedApprovalId == approval.Id)
            SelectedApprovalId = Approvals.FirstOrDefault()?.Id;
        Error = null;
    }

    public async Task SetSensePausedAsync(OuroSense sense, bool paused, CancellationToken cancellationToken = default)
    {
        await client.InvokeActionAsync("set_sense_paused", new { senseId = sense.Id, paused }, cancellationToken);
        Senses = Senses.Select(item => item.Id == sense.Id ? item with { Paused = paused } : item).ToArray();
        Error = null;
    }

    public async Task MigrateBundleAsync(string destination, OuroActor actor, CancellationToken cancellationToken = default)
    {
        OuroActionGuard.EnsureAllowed(OuroActions.All["migrate_bundle"], actor);
        if (string.IsNullOrWhiteSpace(destination))
            throw new ArgumentException("Choose a destination before migrating the bundle.", nameof(destination));
        await client.InvokeActionAsync("migrate_bundle", new { destination }, cancellationToken);
        Error = null;
    }

    private async Task<(OuroBundleInfo? Bundle, bool Unavailable)> TryLoadBundleAsync(CancellationToken cancellationToken)
    {
        try
        {
            var result = await client.GetBundleAsync(cancellationToken);
            return (result, result is null);
        }
        catch (Exception error) when (error is HttpRequestException or InvalidDataException)
        {
            // Keep optional /v1/bundle failures isolated from core chat, status, senses, and approvals.
            return (null, true);
        }
    }

    private void UpsertConversationMessage(string conversationId, OuroMessage message)
    {
        var existing = Conversations.FirstOrDefault(item => item.Id == conversationId);
        if (existing is null)
        {
            Conversations =
            [
                .. Conversations,
                new OuroConversation(conversationId, conversationId, message.Text, Unread: false, Messages: [message]),
            ];
            return;
        }

        var currentMessages = existing.Messages ?? [];
        var idx = -1;
        for (var i = 0; i < currentMessages.Count; i++)
        {
            if (string.Equals(currentMessages[i].Id, message.Id, StringComparison.Ordinal))
            {
                idx = i;
                break;
            }
        }

        IReadOnlyList<OuroMessage> nextMessages;
        if (idx >= 0)
        {
            var updated = currentMessages.ToArray();
            updated[idx] = message;
            nextMessages = updated;
        }
        else
        {
            nextMessages = [.. currentMessages, message];
        }

        Conversations = Conversations.Select(item => item.Id == conversationId
            ? item with { Messages = nextMessages, Preview = string.IsNullOrWhiteSpace(message.Text) ? item.Preview : message.Text }
            : item).ToArray();
    }

    private void NotifyComputedChanged()
    {
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(EngineVersion)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(EffectiveLanes)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Skills)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Plugins)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(SkillsCount)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(McpServers)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(ObligationsCount)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(HabitsCount)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(ScheduledTasksCount)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(EpisodesCount)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(CaresCount)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(ContinuityTotalCount)));
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(SelectedApproval)));
    }

    private static string? ReadString(JsonElement el, string name) =>
        el.ValueKind == JsonValueKind.Object && el.TryGetProperty(name, out var prop) && prop.ValueKind == JsonValueKind.String
            ? prop.GetString()
            : null;

    private static bool? ReadBool(JsonElement el, string name) =>
        el.ValueKind == JsonValueKind.Object && el.TryGetProperty(name, out var prop) && (prop.ValueKind == JsonValueKind.True || prop.ValueKind == JsonValueKind.False)
            ? prop.GetBoolean()
            : null;

    private void Set<T>(ref T field, T value, [CallerMemberName] string? propertyName = null)
    {
        if (EqualityComparer<T>.Default.Equals(field, value)) return;
        field = value;
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(propertyName));
    }
}
