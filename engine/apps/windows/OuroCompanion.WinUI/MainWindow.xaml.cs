using System.Net.Http;
using System.Net.WebSockets;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using Ouro.Actions;
using Ouro.UI.Windows;
using OuroCompanion.Core;
using Windows.ApplicationModel.DataTransfer;
using Windows.Security.Credentials;
using Windows.Storage.Streams;
using CoreMessage = OuroCompanion.Core.OuroMessage;
using DispatcherQueueTimer = Microsoft.UI.Dispatching.DispatcherQueueTimer;
using HxMessage = Ouro.UI.Windows.OuroMessage;
using VirtualKey = global::Windows.System.VirtualKey;
using VirtualKeyModifiers = global::Windows.System.VirtualKeyModifiers;

namespace OuroCompanion.WinUI;

public sealed partial class MainWindow : Window
{
    private readonly HttpClient http = new();
    private readonly Dictionary<string, (StackPanel Container, HxMessage Bubble, StackPanel Attachments)> renderedMessages = new(StringComparer.Ordinal);
    private readonly Dictionary<string, string> renderedAttachmentSignatures = new(StringComparer.Ordinal);
    private OuroCompanionViewModel? viewModel;
    private OuroDaemonClient? client;
    private OuroActionRuntime? actionRuntime;
    private CancellationTokenSource? eventLoopCts;
    private DispatcherQueueTimer? periodicRefreshTimer;
    private string activePage = "Overview";
    private string? renderedConversationId;
    private string? pendingApprovalId;
    private string? pendingDigest;
    private string pendingDecision = "approve";
    private bool dialogOpen;

    public MainWindow()
    {
        InitializeComponent();
        Title = "Ouro companion";
        ConfigureNavigation();
        ConfigureTabs();
        ConfigureKeyboardAccelerators();

        ConnectButton.Click += async (_, _) => await ConnectAsync(TokenInput.Password);
        RefreshButton.Click += async (_, _) => await RefreshAsync();
        ConversationFilter.TextChanged += (_, _) => ApplyConversationFilter();
        ConversationList.Selected += (_, id) => SelectConversation(id);
        Composer.Send += (_, text) => ConfirmMessage(text);
        JumpToLatestButton.Click += (_, _) => ScrollMessagesToLatest();
        MessageScroller.ViewChanged += (_, _) => UpdateJumpToLatestVisibility();
        MemorySearchInput.TextChanged += async (_, query) => await RunDebouncedSearchAsync(query);
        MemorySearchInput.Submitted += async (_, query) => await RunImmediateSearchAsync(query);
        MigrateButton.Click += (_, _) => ShowMigrationConfirmation();
        LoadComposedButton.Click += async (_, _) => await LoadComposedViewAsync();
        Closed += (_, _) => StopBackgroundLoops();

        ComposedSurface.OnPress = async (press, _) =>
        {
            if (client is null || actionRuntime is null || !OuroCompanion.Core.OuroActions.All.TryGetValue(press.Action, out var action))
            {
                ShowError(new InvalidOperationException("This composed action is not available in the companion. Ask Ouro to regenerate the view."));
                return;
            }
            try
            {
                OuroActionGuard.EnsureComposedActionAllowed(action, press.Confirmed);
                if (action.Id == "decide_checkpoint")
                    EnsureCheckpointDigest(press.Input);
            }
            catch (InvalidOperationException error)
            {
                ShowError(error);
                return;
            }
            var outcome = await actionRuntime.InvokeAsync(new OuroCall(action.Id, press.Input, OuroDoor.Person)
            {
                Caller = "person",
            });
            if (outcome.State != OuroOutcomeState.Done)
            {
                ShowError(new InvalidOperationException(outcome.Summary));
                return;
            }
            await RefreshAsync();
        };
        ComposedSurface.OnHandoff = handoff =>
        {
            if (handoff.Action != "migrate_bundle") return;
            SwitchPage("Bundle migration");
            MigrationDestination.Focus(FocusState.Programmatic);
        };

        try
        {
            if (ReadToken() is { Length: > 0 } savedToken)
                _ = ConnectAsync(savedToken);
        }
        catch (InvalidOperationException error)
        {
            ShowError(error);
        }
    }

    private void ConfigureNavigation()
    {
        UpdateSidebarSections();
        Navigation.Current = activePage;
        Navigation.Pressed += (_, label) => SwitchPage(label);
    }

    private void UpdateSidebarSections()
    {
        var approvalBadge = viewModel is { Approvals.Count: > 0 } ? viewModel.Approvals.Count.ToString() : "";
        var continuityBadge = viewModel is { ContinuityTotalCount: > 0 } ? viewModel.ContinuityTotalCount.ToString() : "";
        Navigation.Sections =
        [
            new OuroSidebarSection("Workspace",
            [
                new OuroSidebarItem("Overview", "\uE9D9"),
                new OuroSidebarItem("Conversations", "\uE8BD"),
                new OuroSidebarItem("Continuity", "\uE762", continuityBadge),
                new OuroSidebarItem("Search", "\uE721"),
                new OuroSidebarItem("Senses", "\uE701"),
                new OuroSidebarItem("Approvals", "\uEA18", approvalBadge),
            ]),
            new OuroSidebarSection("Tools",
            [
                new OuroSidebarItem("Bundle migration", "\uE8DE"),
                new OuroSidebarItem("Composed view", "\uE8A9"),
            ]),
        ];
    }

    private void SwitchPage(string label)
    {
        activePage = label;
        Navigation.Current = label;
        OverviewSection.Visibility = label == "Overview" ? Visibility.Visible : Visibility.Collapsed;
        ConversationSection.Visibility = label == "Conversations" ? Visibility.Visible : Visibility.Collapsed;
        ContinuitySection.Visibility = label == "Continuity" ? Visibility.Visible : Visibility.Collapsed;
        SearchSection.Visibility = label == "Search" ? Visibility.Visible : Visibility.Collapsed;
        SensesSection.Visibility = label == "Senses" ? Visibility.Visible : Visibility.Collapsed;
        ApprovalsSection.Visibility = label == "Approvals" ? Visibility.Visible : Visibility.Collapsed;
        BundleSection.Visibility = label == "Bundle migration" ? Visibility.Visible : Visibility.Collapsed;
        ComposedSection.Visibility = label == "Composed view" ? Visibility.Visible : Visibility.Collapsed;
        MainScroller.ChangeView(null, 0, null, true);
    }

    private void ConfigureTabs()
    {
        ConversationTabs.Items = [new OuroTabItem("all", "All"), new OuroTabItem("unread", "Unread")];
        ConversationTabs.Value = "all";
        ConversationTabs.Changed += (_, _) => ApplyConversationFilter();

        ContinuityTabs.Items =
        [
            new OuroTabItem("obligations", "Obligations"),
            new OuroTabItem("habits", "Habits & schedule"),
            new OuroTabItem("cares", "Cares & episodes"),
        ];
        ContinuityTabs.Value = "obligations";
        ContinuityTabs.Changed += (_, value) =>
        {
            ObligationsTabPanel.Visibility = value == "obligations" ? Visibility.Visible : Visibility.Collapsed;
            HabitsTabPanel.Visibility = value == "habits" ? Visibility.Visible : Visibility.Collapsed;
            CaresEpisodesTabPanel.Visibility = value == "cares" ? Visibility.Visible : Visibility.Collapsed;
        };

        ComposedViewTabs.Items =
        [
            new OuroTabItem("status", "Status"),
            new OuroTabItem("conversations", "Conversations"),
            new OuroTabItem("obligations", "Obligations"),
            new OuroTabItem("senses", "Senses"),
            new OuroTabItem("approvals", "Approvals"),
            new OuroTabItem("doctor", "Doctor"),
        ];
        ComposedViewTabs.Value = "status";
    }

    private void ConfigureKeyboardAccelerators()
    {
        var approveShortcut = new KeyboardAccelerator
        {
            Key = VirtualKey.Enter,
            Modifiers = VirtualKeyModifiers.Control,
        };
        approveShortcut.Invoked += (_, args) =>
        {
            if (activePage != "Approvals" || dialogOpen || viewModel?.SelectedApproval is not { } approval) return;
            args.Handled = true;
            ShowApprovalConfirmation(approval, "approve");
        };

        var denyShortcut = new KeyboardAccelerator
        {
            Key = VirtualKey.Back,
            Modifiers = VirtualKeyModifiers.Control,
        };
        denyShortcut.Invoked += (_, args) =>
        {
            if (activePage != "Approvals" || dialogOpen || viewModel?.SelectedApproval is not { } approval) return;
            args.Handled = true;
            ShowApprovalConfirmation(approval, "deny");
        };

        RootGrid.KeyboardAccelerators.Add(approveShortcut);
        RootGrid.KeyboardAccelerators.Add(denyShortcut);
    }

    private async Task ConnectAsync(string token)
    {
        try
        {
            StopBackgroundLoops();
            client = new OuroDaemonClient(http, new Uri("http://127.0.0.1:4318"), token);
            actionRuntime = CompanionActions.CreateRuntime(client);
            viewModel = new OuroCompanionViewModel(client);
            await RefreshAsync();
            if (!string.IsNullOrEmpty(viewModel.Error))
                throw new HttpRequestException(viewModel.Error);
            SaveToken(token);
            CredentialPanel.Visibility = Visibility.Collapsed;
            StartBackgroundLoops();
        }
        catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException or UriFormatException or COMException)
        {
            ErrorText.Text = $"Could not connect to Ouro. {error.Message}";
            ErrorText.Visibility = Visibility.Visible;
            CredentialPanel.Visibility = Visibility.Visible;
        }
    }

    private void StartBackgroundLoops()
    {
        if (client is null || viewModel is null) return;
        eventLoopCts = new CancellationTokenSource();
        _ = RunEventLoopAsync(client, viewModel, eventLoopCts.Token);

        periodicRefreshTimer = DispatcherQueue.CreateTimer();
        periodicRefreshTimer.Interval = TimeSpan.FromSeconds(30);
        periodicRefreshTimer.Tick += async (_, _) =>
        {
            if (viewModel is not null && !viewModel.IsLoading && !dialogOpen)
                await RefreshAsync();
        };
        periodicRefreshTimer.Start();
    }

    private void StopBackgroundLoops()
    {
        periodicRefreshTimer?.Stop();
        periodicRefreshTimer = null;
        eventLoopCts?.Cancel();
        eventLoopCts?.Dispose();
        eventLoopCts = null;
    }

    private async Task RunEventLoopAsync(OuroDaemonClient activeClient, OuroCompanionViewModel vm, CancellationToken cancellationToken)
    {
        var backoffSeconds = 1;
        var reconnected = false;
        while (!cancellationToken.IsCancellationRequested)
        {
            try
            {
                await foreach (var ev in activeClient.ReadEventsAsync(cancellationToken))
                {
                    backoffSeconds = 1;
                    var shouldRefreshAfterReconnect = reconnected;
                    reconnected = false;
                    var isStreamingDelta = ev.Type is "turn_started" or "turn_delta" or "message_delta" or "text_delta" or "stream_delta";
                    DispatcherQueue.TryEnqueue(async () =>
                    {
                        var effect = vm.ApplyEvent(ev);
                        UpdateStreamStatusBadge();
                        RenderConversationMessages(vm.SelectedConversationId);
                        if (!isStreamingDelta)
                            UpdateConversationTabsAndList();
                        if (shouldRefreshAfterReconnect || effect.RefreshStatus)
                            await RefreshAsync();
                        else if (effect.RefreshApprovals)
                        {
                            await vm.RefreshApprovalsAsync();
                            UpdateSidebarSections();
                            RenderOverview();
                            RenderApprovals();
                        }
                    });
                }
            }
            catch (OperationCanceledException)
            {
                return;
            }
            catch (Exception error) when (error is WebSocketException or HttpRequestException or InvalidDataException or IOException)
            {
                // Fall through to unified reconnect, stream cleanup, and exponential backoff below.
            }

            if (cancellationToken.IsCancellationRequested)
                return;

            reconnected = true;
            DispatcherQueue.TryEnqueue(() =>
            {
                vm.EventStreamStatus = "reconnecting";
                vm.ClearActiveStreams();
                UpdateStreamStatusBadge();
                RenderConversationMessages(vm.SelectedConversationId);
            });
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

    private async Task RefreshAsync()
    {
        if (viewModel is null) return;
        RefreshButton.IsBusy = true;
        ContinuityLoadingRing.IsActive = true;
        ContinuityLoadingRing.Visibility = Visibility.Visible;
        try
        {
            await viewModel.RefreshAsync();
            DaemonStatus.Text = viewModel.Health?.Status ?? "Unknown";
            DaemonStatus.Tone = string.Equals(viewModel.Health?.Status, "ok", StringComparison.OrdinalIgnoreCase)
                ? OuroTone.Success
                : OuroTone.Warning;
            LastRefreshedText.Text = viewModel.LastRefreshedAt is { } ts
                ? $"Updated {ts.ToLocalTime():t}"
                : "";
            ErrorText.Text = viewModel.Error ?? "";
            ErrorText.Visibility = string.IsNullOrEmpty(viewModel.Error) ? Visibility.Collapsed : Visibility.Visible;
            UpdateStreamStatusBadge();
            UpdateSidebarSections();
            RenderOverview();
            RenderContinuity();
            RenderSenses();
            RenderApprovals();
            ApplyConversationFilter();
        }
        catch (Exception error) when (error is HttpRequestException or InvalidDataException or OperationCanceledException)
        {
            ErrorText.Text = $"Ouro refresh failed. {error.Message}";
            ErrorText.Visibility = Visibility.Visible;
        }
        finally
        {
            RefreshButton.IsBusy = false;
            ContinuityLoadingRing.IsActive = false;
            ContinuityLoadingRing.Visibility = Visibility.Collapsed;
        }
    }

    private void UpdateStreamStatusBadge()
    {
        var state = viewModel?.EventStreamStatus ?? "disconnected";
        StreamStatusBadge.Text = state switch
        {
            "live" => "Live",
            "reconnecting" => "Reconnecting…",
            _ => "Polling",
        };
        StreamStatusBadge.Tone = state switch
        {
            "live" => OuroTone.Success,
            "reconnecting" => OuroTone.Warning,
            _ => OuroTone.Secondary,
        };
    }

    private void RenderOverview()
    {
        if (viewModel is null) return;
        var status = viewModel.Status;
        var mcp = viewModel.McpServers;

        HeaderTitle.Text = !string.IsNullOrWhiteSpace(status?.Agent)
            ? $"Ouro · {status.Agent}"
            : "Ouro companion";
        StatusSummaryText.Text = status?.Message ?? "Status updates come from the local Ouro daemon.";

        EngineVersionBadge.Text = !string.IsNullOrWhiteSpace(viewModel.EngineVersion)
            ? $"Engine {viewModel.EngineVersion}"
            : "Engine —";
        McpSummaryBadge.Text = mcp is not null
            ? $"MCP: {mcp.Connected}/{mcp.Configured} connected"
            : "MCP: none";
        McpSummaryBadge.Tone = mcp is { Failed: > 0 }
            ? OuroTone.Warning
            : mcp is { Connected: > 0 }
                ? OuroTone.Success
                : OuroTone.Secondary;
        SkillsSummaryBadge.Text = $"Skills: {viewModel.SkillsCount}";
        PendingApprovalsBadge.Text = $"Approvals: {viewModel.Approvals.Count}";
        PendingApprovalsBadge.Tone = viewModel.Approvals.Count > 0 ? OuroTone.Warning : OuroTone.Secondary;

        var facts = new List<OuroDescriptionItem>
        {
            new("Agent", status?.Agent ?? "Unknown"),
            new("Engine", status?.Engine is { } eng ? $"{eng.Name} {eng.Version}" : "Unknown"),
            new("State", status?.Paused == true ? "Paused" : status?.Ready == false ? "Needs attention" : status?.Status ?? "Unknown"),
            new("Outward lane", FormatLaneSummary(viewModel.EffectiveLanes?.Outward, status?.LanesComplete?.Outward)),
            new("Inner lane", FormatLaneSummary(viewModel.EffectiveLanes?.Inner, status?.LanesComplete?.Inner)),
            new("Running jobs", (status?.RunningJobs ?? 0).ToString()),
        };
        RuntimeFactsList.Items = facts;

        if (viewModel.EffectiveLanes is null && viewModel.BundleUnavailable)
        {
            LanesAvailabilityNote.Text = "Model and effort details become available when the daemon exposes /v1/bundle.";
            LanesAvailabilityNote.Visibility = Visibility.Visible;
        }
        else
        {
            LanesAvailabilityNote.Visibility = Visibility.Collapsed;
        }

        var servers = mcp?.Servers ?? [];
        McpServersTable.Rows = string.Join(';', servers.Select(server =>
        {
            var statusLabel = server.Connected
                ? "Connected"
                : !string.IsNullOrWhiteSpace(server.Error)
                    ? $"Failed ({server.Error})"
                    : server.Status;
            return $"{SafeTable(server.Name)} | {SafeTable(server.Transport)} | {SafeTable(statusLabel)} | {server.ToolsCount}";
        }));

        var diagnostics = mcp?.Diagnostics ?? [];
        if (diagnostics.Count > 0)
        {
            McpDiagnosticsGroup.Visibility = Visibility.Visible;
            McpDiagnosticsGroup.Items = diagnostics
                .Select(diag => (FrameworkElement)new OuroItem { Title = diag, Variant = OuroFrame.Plain, Density = OuroDensity.Small })
                .ToArray();
        }
        else
        {
            McpDiagnosticsGroup.Visibility = Visibility.Collapsed;
            McpDiagnosticsGroup.Items = [];
        }

        if (viewModel.Skills.Count == 0 && viewModel.SkillsCount > 0 && viewModel.BundleUnavailable)
        {
            SkillsAvailabilityNote.Text = $"{viewModel.SkillsCount} skill(s) installed. Upgrade to a daemon exposing /v1/bundle to list skill names here.";
            SkillsAvailabilityNote.Visibility = Visibility.Visible;
            SkillsGroup.Empty = "";
            SkillsGroup.Items = [];
        }
        else
        {
            SkillsAvailabilityNote.Visibility = Visibility.Collapsed;
            SkillsGroup.Empty = "No skills installed.";
            SkillsGroup.Items = viewModel.Skills
                .Select(skill => (FrameworkElement)new OuroItem
                {
                    Title = skill.Name,
                    Description = skill.Description ?? "",
                    Variant = OuroFrame.Plain,
                    Density = OuroDensity.Small,
                })
                .ToArray();
        }

        if (viewModel.Plugins.Count > 0)
        {
            PluginsGroup.Visibility = Visibility.Visible;
            PluginsGroup.Items = viewModel.Plugins
                .Select(plugin =>
                {
                    var details = new List<string>();
                    if (!string.IsNullOrWhiteSpace(plugin.Version)) details.Add($"v{plugin.Version}");
                    if (plugin.Skills is { Count: > 0 }) details.Add($"{plugin.Skills.Count} skill(s)");
                    if (plugin.McpServers is { Count: > 0 }) details.Add($"{plugin.McpServers.Count} MCP");
                    return (FrameworkElement)new OuroItem
                    {
                        Title = plugin.Name,
                        Description = string.Join(" · ", details),
                        Variant = OuroFrame.Plain,
                        Density = OuroDensity.Small,
                    };
                })
                .ToArray();
        }
        else
        {
            PluginsGroup.Visibility = Visibility.Collapsed;
            PluginsGroup.Items = [];
        }
    }

    private static string FormatLaneSummary(OuroLaneConfig? lane, bool? completeFlag)
    {
        if (lane is not null)
        {
            var parts = new List<string>();
            if (!string.IsNullOrWhiteSpace(lane.Provider) || !string.IsNullOrWhiteSpace(lane.Model))
                parts.Add($"{lane.Provider ?? "?"}/{lane.Model ?? "?"}");
            if (!string.IsNullOrWhiteSpace(lane.Effort))
                parts.Add($"effort: {lane.Effort}");
            if (lane.Thinking == true)
                parts.Add("thinking");
            if (lane.Complete == false)
                parts.Add("incomplete");
            if (parts.Count > 0)
                return string.Join(" · ", parts);
        }
        if (completeFlag.HasValue)
            return completeFlag.Value ? "Configured" : "Incomplete";
        return "Not configured";
    }

    private void RenderContinuity()
    {
        if (viewModel is null) return;
        ObligationsCountBadge.Text = $"Obligations: {viewModel.ObligationsCount}";
        HabitsCountBadge.Text = $"Habits: {viewModel.HabitsCount}";
        ScheduledCountBadge.Text = $"Scheduled: {viewModel.ScheduledTasksCount}";
        EpisodesCountBadge.Text = $"Episodes: {viewModel.EpisodesCount}";
        CaresCountBadge.Text = $"Cares: {viewModel.CaresCount}";

        ObligationsTable.Rows = string.Join(';', viewModel.Obligations.Select(item =>
            $"{SafeTable(item.Title)} | {SafeTable(item.Lane ?? "outward")} | {SafeTable(item.Status ?? "open")} | {item.DueAt?.ToLocalTime().ToString("d") ?? "No due date"}"));

        RenderContinuityGroup(
            HabitsGroup,
            HabitsAvailabilityNote,
            viewModel.Habits,
            viewModel.HabitsCount,
            emptyText: "No habits configured.",
            unavailableLabel: "habit");

        RenderContinuityGroup(
            ScheduledTasksGroup,
            ScheduledAvailabilityNote,
            viewModel.ScheduledTasks,
            viewModel.ScheduledTasksCount,
            emptyText: "No scheduled tasks.",
            unavailableLabel: "scheduled task");

        RenderContinuityGroup(
            CaresGroup,
            CaresAvailabilityNote,
            viewModel.Cares,
            viewModel.CaresCount,
            emptyText: "No cares recorded.",
            unavailableLabel: "care");

        RenderContinuityGroup(
            EpisodesGroup,
            EpisodesAvailabilityNote,
            viewModel.Episodes,
            viewModel.EpisodesCount,
            emptyText: "No episodes recorded.",
            unavailableLabel: "episode");
    }

    private static void RenderContinuityGroup(
        OuroItemGroup group,
        TextBlock availabilityNote,
        IReadOnlyList<OuroContinuityItem> items,
        int totalCount,
        string emptyText,
        string unavailableLabel)
    {
        if (items.Count == 0 && totalCount > 0)
        {
            availabilityNote.Text = $"{totalCount} {unavailableLabel}(s) stored in the daemon. Item details are not exposed by this daemon version yet.";
            availabilityNote.Visibility = Visibility.Visible;
            group.Empty = "";
            group.Items = [];
            return;
        }

        availabilityNote.Visibility = Visibility.Collapsed;
        group.Empty = emptyText;
        group.Items = items.Select(item =>
        {
            var meta = new List<string>();
            if (!string.IsNullOrWhiteSpace(item.Schedule)) meta.Add(item.Schedule);
            if (!string.IsNullOrWhiteSpace(item.Status)) meta.Add(item.Status);
            if (!string.IsNullOrWhiteSpace(item.LastRun)) meta.Add($"Last: {item.LastRun}");
            if (item.DueAt is { } due) meta.Add($"Due {due.ToLocalTime():d}");
            if (!string.IsNullOrWhiteSpace(item.Summary)) meta.Add(item.Summary);
            return (FrameworkElement)new OuroItem
            {
                Title = item.Title,
                Description = string.Join(" · ", meta),
                Variant = OuroFrame.Plain,
                Density = OuroDensity.Small,
            };
        }).ToArray();
    }

    private async Task RunDebouncedSearchAsync(string query)
    {
        if (viewModel is null) return;
        var hasText = !string.IsNullOrWhiteSpace(query);
        SearchLoadingRing.IsActive = hasText;
        SearchLoadingRing.Visibility = hasText ? Visibility.Visible : Visibility.Collapsed;
        var completed = await viewModel.SearchDebouncedAsync(query);
        if (completed)
            RenderSearchResults();
    }

    private async Task RunImmediateSearchAsync(string query)
    {
        if (viewModel is null) return;
        SearchLoadingRing.IsActive = !string.IsNullOrWhiteSpace(query);
        SearchLoadingRing.Visibility = !string.IsNullOrWhiteSpace(query) ? Visibility.Visible : Visibility.Collapsed;
        await viewModel.SearchAsync(query);
        RenderSearchResults();
    }

    private void RenderSearchResults()
    {
        if (viewModel is null) return;
        SearchLoadingRing.IsActive = viewModel.IsSearching;
        SearchLoadingRing.Visibility = viewModel.IsSearching ? Visibility.Visible : Visibility.Collapsed;
        SearchResultsList.Children.Clear();

        if (!string.IsNullOrWhiteSpace(viewModel.SearchError))
        {
            SearchErrorText.Text = $"Search failed: {viewModel.SearchError}";
            SearchErrorText.Visibility = Visibility.Visible;
            SearchSummaryText.Text = "Check that the local daemon is running and try again.";
            return;
        }

        SearchErrorText.Visibility = Visibility.Collapsed;

        if (string.IsNullOrWhiteSpace(viewModel.SearchQuery))
        {
            SearchSummaryText.Text = "Enter a query to search Ouro's diary, notes, obligations, and episodes.";
            return;
        }

        if (viewModel.SearchMatches.Count == 0)
        {
            SearchSummaryText.Text = $"No matches for \"{viewModel.SearchQuery}\".";
            return;
        }

        SearchSummaryText.Text = viewModel.SearchTruncated
            ? $"Showing first {viewModel.SearchMatches.Count} match(es) for \"{viewModel.SearchQuery}\" (more results truncated)."
            : $"Found {viewModel.SearchMatches.Count} match(es) for \"{viewModel.SearchQuery}\".";

        foreach (var match in viewModel.SearchMatches)
        {
            var header = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
            header.Children.Add(new OuroBadge
            {
                Text = match.Category,
                Tone = SearchCategoryTone(match.Category),
                Variant = OuroVariant.Soft,
            });
            var location = match.Line.HasValue ? $"{match.Source}:{match.Line.Value}" : match.Source;
            header.Children.Add(new TextBlock
            {
                Text = location,
                VerticalAlignment = VerticalAlignment.Center,
                Opacity = 0.75,
                TextWrapping = TextWrapping.Wrap,
            });

            var body = new StackPanel { Spacing = 6 };
            body.Children.Add(header);
            body.Children.Add(new TextBlock
            {
                Text = match.Snippet,
                TextWrapping = TextWrapping.Wrap,
            });

            var card = new OuroCard
            {
                Variant = OuroFrame.Outline,
                Density = OuroDensity.Small,
                Content = body,
            };
            SearchResultsList.Children.Add(card);
        }
    }

    private static OuroTone SearchCategoryTone(string category) => category switch
    {
        "diary" => OuroTone.Primary,
        "notes" => OuroTone.Secondary,
        "obligations" => OuroTone.Warning,
        "episodes" => OuroTone.Success,
        "cares" => OuroTone.Primary,
        _ => OuroTone.Secondary,
    };

    private void UpdateConversationTabsAndList()
    {
        if (viewModel is null) return;
        var unreadCount = viewModel.Conversations.Count(c => c.Unread);
        ConversationTabs.Items =
        [
            new OuroTabItem("all", $"All ({viewModel.Conversations.Count})"),
            new OuroTabItem("unread", $"Unread ({unreadCount})"),
        ];
        ApplyConversationFilter();
    }

    private void ApplyConversationFilter()
    {
        if (viewModel is null) return;
        var term = ConversationFilter.Text.Trim();
        var rows = viewModel.Conversations
            .Where(item => ConversationTabs.Value != "unread" || item.Unread)
            .Where(item => item.Title.Contains(term, StringComparison.OrdinalIgnoreCase))
            .Select(item => new OuroConversationRow(item.Id, item.Title, "", item.Preview ?? "", item.Unread))
            .ToArray();
        ConversationList.Rows = rows;
        ConversationList.Empty = ConversationTabs.Value == "unread"
            ? "All caught up — no unread conversations."
            : "No conversations yet";

        var nextSelected = viewModel.Conversations.FirstOrDefault(item => item.Id == ConversationList.SelectedId)?.Id
            ?? viewModel.SelectedConversationId
            ?? viewModel.Conversations.FirstOrDefault()?.Id
            ?? "";
        ConversationList.SelectedId = nextSelected;
        SelectConversation(nextSelected);
    }

    private void SelectConversation(string id)
    {
        if (viewModel is null) return;
        viewModel.SelectedConversationId = id;
        var conversation = viewModel.Conversations.FirstOrDefault(item => item.Id == id);
        if (conversation is null)
        {
            ThreadCard.Title = "Conversation";
            ThreadCard.Description = "Select a conversation to read and send messages.";
            MessageStack.Children.Clear();
            renderedMessages.Clear();
            renderedAttachmentSignatures.Clear();
            renderedConversationId = null;
            Composer.Label = "Message";
            Composer.Sending = false;
            return;
        }

        ThreadCard.Title = conversation.Title;
        ThreadCard.Description = viewModel.IsConversationStreaming(conversation.Id)
            ? "Ouro is responding…"
            : $"{viewModel.MessagesForConversation(conversation.Id).Count} message(s)";
        AutomationProperties.SetName(MessageScroller, $"Conversation with {conversation.Title}");
        Composer.Label = $"Message {conversation.Title}";
        Composer.Sending = viewModel.IsConversationStreaming(conversation.Id);
        RenderConversationMessages(conversation.Id);
    }

    private void RenderConversationMessages(string? conversationId)
    {
        if (viewModel is null || string.IsNullOrWhiteSpace(conversationId)) return;
        if (!string.Equals(renderedConversationId, conversationId, StringComparison.Ordinal))
        {
            MessageStack.Children.Clear();
            renderedMessages.Clear();
            renderedAttachmentSignatures.Clear();
            renderedConversationId = conversationId;
        }

        var wasAtBottom = renderedMessages.Count == 0 ||
            OuroChatRules.AtBottom(MessageScroller.VerticalOffset, MessageScroller.ScrollableHeight);
        var messages = viewModel.MessagesForConversation(conversationId);
        var activeIds = new HashSet<string>(messages.Select(m => m.Id), StringComparer.Ordinal);

        foreach (var staleId in renderedMessages.Keys.Where(id => !activeIds.Contains(id)).ToList())
        {
            MessageStack.Children.Remove(renderedMessages[staleId].Container);
            renderedMessages.Remove(staleId);
            renderedAttachmentSignatures.Remove(staleId);
        }

        string? previousRole = null;
        for (var i = 0; i < messages.Count; i++)
        {
            var msg = messages[i];
            var role = ToMessageRole(msg.Role);
            var author = role switch
            {
                OuroMessageRole.User => "You",
                OuroMessageRole.System => "System",
                _ => "Ouro",
            };
            var continued = previousRole is not null && string.Equals(previousRole, msg.Role, StringComparison.OrdinalIgnoreCase);
            previousRole = msg.Role;

            var formattedText = OuroMarkdownFormatter.ToReadableText(msg.Text);
            var timeText = msg.CreatedAt?.ToLocalTime().ToString("g") ?? "";

            if (!renderedMessages.TryGetValue(msg.Id, out var entry))
            {
                var bubble = new HxMessage
                {
                    Author = author,
                    Time = timeText,
                    Text = formattedText,
                    Role = role,
                    Continued = continued,
                    Streaming = msg.IsStreaming,
                };
                var attachmentsPanel = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
                var container = new StackPanel { Spacing = 6 };
                container.Children.Add(bubble);
                container.Children.Add(attachmentsPanel);
                entry = (container, bubble, attachmentsPanel);
                renderedMessages[msg.Id] = entry;
                if (i <= MessageStack.Children.Count)
                    MessageStack.Children.Insert(i, container);
                else
                    MessageStack.Children.Add(container);
            }
            else
            {
                // Update in place by stable ID so streaming deltas never rebuild the list or jitter scroll.
                entry.Bubble.Author = author;
                entry.Bubble.Time = timeText;
                entry.Bubble.Text = formattedText;
                entry.Bubble.Role = role;
                entry.Bubble.Continued = continued;
                entry.Bubble.Streaming = msg.IsStreaming;

                var currentIndex = MessageStack.Children.IndexOf(entry.Container);
                if (currentIndex >= 0 && currentIndex != i)
                {
                    MessageStack.Children.RemoveAt(currentIndex);
                    MessageStack.Children.Insert(Math.Min(i, MessageStack.Children.Count), entry.Container);
                }
            }

            RenderMessageAttachments(msg.Id, entry.Attachments, msg.Attachments);
        }

        Composer.Sending = viewModel.IsConversationStreaming(conversationId);
        if (wasAtBottom)
        {
            MessageScroller.UpdateLayout();
            ScrollMessagesToLatest();
        }
        UpdateJumpToLatestVisibility();
    }

    private void RenderMessageAttachments(string messageId, StackPanel panel, IReadOnlyList<OuroMediaAttachment>? attachments)
    {
        if (attachments is null || attachments.Count == 0)
        {
            if (panel.Children.Count > 0) panel.Children.Clear();
            renderedAttachmentSignatures.Remove(messageId);
            panel.Visibility = Visibility.Collapsed;
            return;
        }

        var signature = string.Join(";", attachments.Select(a => $"{a.Id}|{a.Handle}|{a.MimeType}|{a.AltText}|{a.DataUrl?.Length ?? 0}"));
        if (renderedAttachmentSignatures.TryGetValue(messageId, out var existingSig) &&
            string.Equals(existingSig, signature, StringComparison.Ordinal))
        {
            panel.Visibility = Visibility.Visible;
            return;
        }
        renderedAttachmentSignatures[messageId] = signature;

        panel.Children.Clear();
        panel.Visibility = Visibility.Visible;
        foreach (var attachment in attachments)
        {
            var cardContent = new StackPanel { Spacing = 6 };
            if (attachment.IsImage && attachment.TryDecodeImageBytes(out var bytes))
            {
                var image = new Image
                {
                    MaxWidth = 180,
                    MaxHeight = 120,
                    Stretch = Stretch.UniformToFill,
                };
                AutomationProperties.SetName(image, attachment.DisplayLabel);
                _ = LoadBitmapAsync(image, bytes);
                cardContent.Children.Add(image);
            }

            var badges = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6 };
            badges.Children.Add(new OuroBadge
            {
                Text = attachment.IsImage ? "Image" : "Attachment",
                Tone = OuroTone.Primary,
                Variant = OuroVariant.Soft,
            });
            badges.Children.Add(new OuroBadge
            {
                Text = attachment.MimeType,
                Tone = OuroTone.Secondary,
                Variant = OuroVariant.Outline,
            });
            cardContent.Children.Add(badges);
            cardContent.Children.Add(new TextBlock
            {
                Text = attachment.DisplayLabel,
                TextWrapping = TextWrapping.Wrap,
                MaxWidth = 200,
                Opacity = 0.8,
            });

            panel.Children.Add(new OuroCard
            {
                Variant = OuroFrame.Outline,
                Density = OuroDensity.Small,
                Content = cardContent,
            });
        }
    }

    private static async Task LoadBitmapAsync(Image target, byte[] bytes)
    {
        try
        {
            using var stream = new InMemoryRandomAccessStream();
            using (var writer = new DataWriter(stream.GetOutputStreamAt(0)))
            {
                writer.WriteBytes(bytes);
                await writer.StoreAsync();
                writer.DetachStream();
            }
            stream.Seek(0);
            var bitmap = new BitmapImage();
            await bitmap.SetSourceAsync(stream);
            target.Source = bitmap;
        }
        catch (Exception)
        {
            // Keep badge metadata visible if image decoding fails.
        }
    }

    private void ScrollMessagesToLatest() =>
        MessageScroller.ChangeView(null, MessageScroller.ScrollableHeight, null, true);

    private void UpdateJumpToLatestVisibility()
    {
        var atBottom = OuroChatRules.AtBottom(MessageScroller.VerticalOffset, MessageScroller.ScrollableHeight);
        JumpToLatestButton.Visibility = atBottom ? Visibility.Collapsed : Visibility.Visible;
    }

    private static OuroMessageRole ToMessageRole(string role) => role.ToLowerInvariant() switch
    {
        "person" or "user" => OuroMessageRole.User,
        "system" => OuroMessageRole.System,
        _ => OuroMessageRole.Assistant,
    };

    private void ConfirmMessage(string text)
    {
        if (viewModel is null || string.IsNullOrWhiteSpace(viewModel.SelectedConversationId)) return;
        var conversation = viewModel.Conversations.FirstOrDefault(item => item.Id == viewModel.SelectedConversationId);
        if (conversation is null) return;
        var dialog = new OuroConfirmDialog
        {
            Title = "Send message?",
            Description = $"Send this to {conversation.Title}: {text}",
            ConfirmLabel = "Send",
            PanelContent = new TextBlock { Text = text, TextWrapping = TextWrapping.Wrap },
        };
        dialogOpen = true;
        dialog.Closed += (_, _) => dialogOpen = false;
        dialog.Confirmed += async (_, _) =>
        {
            dialog.IsBusy = true;
            try
            {
                await viewModel.SendMessageAsync(conversation.Id, text, confirmed: true);
                Composer.Value = "";
                dialog.Close(OuroCloseReason.Button);
                await RefreshAsync();
            }
            catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException or JsonException)
            {
                ShowError(error);
            }
            finally { dialog.IsBusy = false; }
        };
        OuroOverlay.Show(RootGrid, dialog);
    }

    private void RenderSenses()
    {
        SenseControls.Children.Clear();
        var senses = viewModel?.Senses ?? [];
        if (senses.Count == 0)
        {
            SenseControls.Children.Add(new TextBlock { Text = "No senses configured.", Opacity = 0.75 });
            return;
        }

        foreach (var sense in senses)
        {
            var toggle = new OuroSwitch
            {
                Label = $"Pause {sense.Name}",
                Description = $"Current status: {sense.Status}",
                IsOn = sense.Paused,
            };
            var restoring = false;
            toggle.Checked += async (_, _) =>
            {
                if (!restoring) await SetSensePausedAsync(sense, true, toggle, () => restoring = true, () => restoring = false);
            };
            toggle.Unchecked += async (_, _) =>
            {
                if (!restoring) await SetSensePausedAsync(sense, false, toggle, () => restoring = true, () => restoring = false);
            };

            var badge = new OuroBadge
            {
                Text = sense.Paused ? "Paused" : sense.Status,
                Tone = sense.Paused ? OuroTone.Warning : OuroTone.Success,
                Variant = OuroVariant.Soft,
            };

            SenseControls.Children.Add(new OuroCard
            {
                Title = sense.Name,
                Description = $"Sense ID: {sense.Id}",
                Action = badge,
                Variant = OuroFrame.Outline,
                Density = OuroDensity.Small,
                Content = toggle,
            });
        }
    }

    private async Task SetSensePausedAsync(OuroSense sense, bool paused, OuroSwitch toggle, Action beginRestore, Action endRestore)
    {
        if (viewModel is null) return;
        try
        {
            await viewModel.SetSensePausedAsync(sense, paused);
            RenderSenses();
        }
        catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException)
        {
            beginRestore();
            try
            {
                toggle.IsOn = viewModel.Senses.FirstOrDefault(item => item.Id == sense.Id)?.Paused ?? sense.Paused;
            }
            finally { endRestore(); }
            ShowError(error);
        }
    }

    private void RenderApprovals()
    {
        ApprovalControls.Children.Clear();
        var approvals = viewModel?.Approvals ?? [];
        if (approvals.Count == 0)
        {
            ApprovalControls.Children.Add(new OuroCard
            {
                Title = "No checkpoints need review",
                Description = "Sensitive tool actions waiting on your confirmation will appear here with their digest.",
                Variant = OuroFrame.Outline,
                Density = OuroDensity.Small,
            });
            return;
        }

        foreach (var approval in approvals)
        {
            var isSelected = string.Equals(viewModel?.SelectedApproval?.Id, approval.Id, StringComparison.Ordinal);
            var body = new StackPanel { Spacing = 8 };

            var badges = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
            if (isSelected)
                badges.Children.Add(new OuroBadge { Text = "Selected · Ctrl+Enter / Ctrl+Backspace", Tone = OuroTone.Primary, Variant = OuroVariant.Soft });
            if (!string.IsNullOrWhiteSpace(approval.Tool))
                badges.Children.Add(new OuroBadge { Text = approval.Tool, Tone = OuroTone.Warning, Variant = OuroVariant.Soft });
            if (!string.IsNullOrWhiteSpace(approval.SessionId))
                badges.Children.Add(new OuroBadge { Text = $"Session: {approval.SessionId}", Tone = OuroTone.Secondary, Variant = OuroVariant.Outline });
            if (badges.Children.Count > 0)
                body.Children.Add(badges);

            body.Children.Add(new TextBlock
            {
                Text = approval.Summary ?? "Review the checkpoint contents before deciding.",
                TextWrapping = TextWrapping.Wrap,
            });
            body.Children.Add(new TextBlock
            {
                Text = $"Digest: {approval.Digest}",
                FontFamily = new FontFamily("Consolas"),
                IsTextSelectionEnabled = true,
                TextWrapping = TextWrapping.Wrap,
                Opacity = 0.85,
            });

            var actions = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
            var selectButton = new OuroButton
            {
                Label = isSelected ? "Selected" : "Select",
                Tone = OuroTone.Secondary,
                Variant = OuroVariant.Outline,
                Size = OuroSize.Small,
            };
            selectButton.Click += (_, _) =>
            {
                if (viewModel is null) return;
                viewModel.SelectedApprovalId = approval.Id;
                RenderApprovals();
            };

            var copyButton = new OuroButton
            {
                Label = "Copy digest",
                Tone = OuroTone.Secondary,
                Variant = OuroVariant.Outline,
                Size = OuroSize.Small,
            };
            copyButton.Click += (_, _) => CopyToClipboard(approval.Digest);

            var approve = new OuroButton
            {
                Label = "Approve",
                Tone = OuroTone.Primary,
                Variant = OuroVariant.Solid,
                Size = OuroSize.Small,
            };
            var deny = new OuroButton
            {
                Label = "Deny",
                Tone = OuroTone.Destructive,
                Variant = OuroVariant.Outline,
                Size = OuroSize.Small,
            };
            approve.Click += (_, _) =>
            {
                if (viewModel is not null) viewModel.SelectedApprovalId = approval.Id;
                ShowApprovalConfirmation(approval, "approve");
            };
            deny.Click += (_, _) =>
            {
                if (viewModel is not null) viewModel.SelectedApprovalId = approval.Id;
                ShowApprovalConfirmation(approval, "deny");
            };

            actions.Children.Add(approve);
            actions.Children.Add(deny);
            actions.Children.Add(copyButton);
            if (approvals.Count > 1)
                actions.Children.Add(selectButton);
            body.Children.Add(actions);

            var card = new OuroCard
            {
                Title = approval.Title,
                Variant = OuroFrame.Outline,
                Density = OuroDensity.Small,
                Content = body,
            };
            ApprovalControls.Children.Add(card);
        }
    }

    private static void CopyToClipboard(string text)
    {
        try
        {
            var package = new DataPackage();
            package.SetText(text);
            Clipboard.SetContent(package);
        }
        catch (COMException)
        {
            // Ignore transient clipboard lock errors.
        }
    }

    private void ShowApprovalConfirmation(OuroApproval approval, string decision)
    {
        pendingApprovalId = approval.Id;
        pendingDigest = approval.Digest;
        pendingDecision = decision;
        var dialog = new OuroConfirmDialog
        {
            Title = decision == "approve" ? "Approve checkpoint?" : "Deny checkpoint?",
            Description = $"Reviewed digest: {approval.Digest}",
            ConfirmLabel = decision == "approve" ? "Approve" : "Deny",
            Tone = decision == "deny" ? OuroTone.Destructive : OuroTone.Primary,
        };
        dialogOpen = true;
        dialog.Closed += (_, _) => dialogOpen = false;
        dialog.Confirmed += async (_, _) =>
        {
            if (viewModel is null || pendingDigest is null) return;
            dialog.IsBusy = true;
            try
            {
                var current = viewModel.Approvals.FirstOrDefault(item => item.Id == pendingApprovalId);
                if (current is null) throw new InvalidOperationException("Checkpoint is no longer pending. Refresh approvals and review the current list.");
                await viewModel.DecideApprovalAsync(current, pendingDigest, pendingDecision, confirmed: true);
                dialog.Close(OuroCloseReason.Button);
                UpdateSidebarSections();
                RenderOverview();
                RenderApprovals();
            }
            catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                ShowError(error);
            }
            finally { dialog.IsBusy = false; }
        };
        OuroOverlay.Show(RootGrid, dialog);
    }

    private void ShowMigrationConfirmation()
    {
        if (viewModel is null || string.IsNullOrWhiteSpace(MigrationDestination.Text))
        {
            DestinationField.Error = "Enter a destination before migrating the bundle.";
            return;
        }
        DestinationField.Error = "";
        var destination = MigrationDestination.Text.Trim();
        var dialog = new OuroConfirmDialog
        {
            Title = "Migrate this bundle?",
            Description = $"Move the agent bundle to {destination}. This must be started by you.",
            ConfirmLabel = "Migrate",
            Tone = OuroTone.Destructive,
        };
        dialogOpen = true;
        dialog.Closed += (_, _) => dialogOpen = false;
        dialog.Confirmed += async (_, _) =>
        {
            dialog.IsBusy = true;
            try
            {
                await viewModel.MigrateBundleAsync(destination, OuroActor.Person);
                dialog.Close(OuroCloseReason.Button);
                await RefreshAsync();
            }
            catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                ShowError(error);
            }
            finally { dialog.IsBusy = false; }
        };
        OuroOverlay.Show(RootGrid, dialog);
    }

    private async Task LoadComposedViewAsync()
    {
        if (client is null) return;
        var selectedView = string.IsNullOrWhiteSpace(ComposedViewTabs.Value) ? "status" : ComposedViewTabs.Value;
        LoadComposedButton.IsBusy = true;
        try
        {
            var view = await client.GetComposedViewAsync(selectedView);
            var json = JsonNode.Parse(view.GetRawText());
            if (json is not JsonObject objectValue)
                throw new InvalidDataException("The composed view was not an object. Ask Ouro to return a valid composed view.");
            var result = Ouro.Actions.OuroComposedResult.From(objectValue);
            if (result is null)
                throw new InvalidDataException("The daemon returned no structuredContent.ouro tree. Check the selected composed view and retry.");
            var catalog = CompanionComposedCatalog.Create();
            var problems = ComposedSurface.Show(catalog, result);
            if (problems.Count > 0)
                throw new InvalidDataException($"The composed view did not pass Ouro HX validation: {problems[0].Message}. Ask Ouro to regenerate it.");
        }
        catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException or JsonException)
        {
            ShowError(error);
        }
        finally
        {
            LoadComposedButton.IsBusy = false;
        }
    }

    private void ShowError(Exception error)
    {
        ErrorText.Text = error.Message;
        ErrorText.Visibility = Visibility.Visible;
    }

    private void EnsureCheckpointDigest(JsonObject input)
    {
        var id = input["approvalId"]?.GetValue<string>();
        var digest = input["digest"]?.GetValue<string>();
        if (string.IsNullOrWhiteSpace(id) || string.IsNullOrWhiteSpace(digest) || viewModel is null)
            throw new InvalidOperationException("The composed checkpoint action is missing its reviewed ID or digest. Refresh approvals and try again.");
        var approval = viewModel.Approvals.FirstOrDefault(item => item.Id == id)
            ?? throw new InvalidOperationException("The checkpoint is no longer pending. Refresh approvals and review the current list.");
        OuroActionGuard.EnsureDigest(approval, digest);
    }

    private static string? ReadToken()
    {
        try
        {
            var vault = new PasswordVault();
            var credential = vault.FindAllByResource("ouro-daemon").FirstOrDefault();
            credential?.RetrievePassword();
            return credential?.Password;
        }
        catch (COMException error) when (error.HResult == unchecked((int)0x80070490))
        {
            return null;
        }
        catch (COMException error)
        {
            throw new InvalidOperationException("Windows Credential Locker could not read the Ouro daemon token. Check Credential Manager access.", error);
        }
    }

    private static void SaveToken(string token)
    {
        var vault = new PasswordVault();
        IReadOnlyList<PasswordCredential> existing;
        try { existing = vault.FindAllByResource("ouro-daemon"); }
        catch (COMException error) when (error.HResult == unchecked((int)0x80070490)) { existing = []; }
        foreach (var item in existing)
            vault.Remove(item);
        vault.Add(new PasswordCredential("ouro-daemon", "127.0.0.1", token));
    }

    private static string SafeTable(string value) =>
        value.Replace("\r", " ").Replace("\n", " ").Replace("|", "¦").Replace(";", ",");
}
