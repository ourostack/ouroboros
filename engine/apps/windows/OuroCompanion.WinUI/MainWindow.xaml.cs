using System.ComponentModel;
using System.Globalization;
using System.Net.Http;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Documents;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using Ouro.Actions;
using Ouro.UI.Windows;
using OuroCompanion.Core;
using Windows.ApplicationModel.DataTransfer;
using Windows.Storage.Pickers;
using Windows.Storage.Streams;
using HxMessage = Ouro.UI.Windows.OuroMessage;
using VirtualKey = global::Windows.System.VirtualKey;
using VirtualKeyModifiers = global::Windows.System.VirtualKeyModifiers;

namespace OuroCompanion.WinUI;

/// <summary>
/// The companion's window. It looks for Ouro on this PC, connects to the agent the person picks, and shows that Ouro's
/// state, conversations, approvals and senses. What it shows comes from <see cref="OuroCompanionViewModel"/>; this class
/// draws it and passes on what the person does.
/// </summary>
public sealed partial class MainWindow : Window
{
    private const string OverviewPage = "Overview";
    private const string ConversationsPage = "Conversations";
    private const string ApprovalsPage = "Approvals";
    private const string SensesPage = "Senses";
    private const string ContinuityPage = "Continuity";
    private const string SearchPage = "Search";
    private const string ImportPage = "Import v1 history";
    private const string ComposedPage = "Composed view";

    /// <summary>The pages Ctrl+1 to Ctrl+6 open, in the Mac companion's order.</summary>
    private static readonly string[] ShortcutPages = [OverviewPage, ConversationsPage, ApprovalsPage, SensesPage, ContinuityPage, SearchPage];

    private static readonly (string Value, string Label)[] ComposedViews =
    [
        ("status", "Status"),
        ("conversations", "Conversations"),
        ("obligations", "Obligations"),
        ("senses", "Senses"),
        ("approvals", "Approvals"),
        ("doctor", "Doctor"),
    ];

    // Each request sets its own time limit, so the shared client never cuts a long turn short.
    private readonly HttpClient http = new() { Timeout = Timeout.InfiniteTimeSpan };
    private readonly DispatcherQueue ui;
    private readonly DispatcherQueueTimer lookTimer;
    private readonly DispatcherQueueTimer tickTimer;
    private readonly FontFamily mono = new("Consolas");
    private readonly HashSet<string> failedRuns = new(StringComparer.Ordinal);
    private readonly Dictionary<string, ChooserEntry> chooserEntries = new(StringComparer.Ordinal);
    private readonly Dictionary<string, (StackPanel Container, HxMessage Bubble, StackPanel Attachments)> renderedMessages = new(StringComparer.Ordinal);
    private readonly Dictionary<string, string> renderedAttachmentSignatures = new(StringComparer.Ordinal);
    private readonly Dictionary<object, string> shown = new();
    private readonly KeyedViews<ApprovalView> approvalViews;
    private readonly KeyedViews<ApprovalView> threadApprovalViews;
    private readonly KeyedViews<SenseView> senseViews;
    private readonly TextBlock sidebarAgent;
    private readonly OuroBadge connectionBadge;
    private readonly OuroButton bannerTryAgain;
    private readonly OuroButton bannerDismiss;

    private OuroCompanionPreferences preferences;
    private OuroDiscoveryScan? scan;
    private bool hasLooked;
    private bool looking;
    private bool choosing;
    private OuroDiscoveredDaemon? connectingTo;
    private string? connectError;

    private OuroCompanionViewModel? vm;
    private OuroActionRuntime? actionRuntime;
    private CancellationTokenSource? session;
    private string? sessionAgent;
    private string activePage = OverviewPage;
    private string? renderedConversationId;
    private string? bannerAnnounced;
    private bool replyingShown;
    private bool dialogOpen;
    private bool importing;
    private int tickCount;
    private int renderQueued;

    public MainWindow()
    {
        InitializeComponent();
        Title = "Ouro";
        ui = DispatcherQueue;
        preferences = OuroCompanionPreferences.Load();

        sidebarAgent = new TextBlock
        {
            Text = "Ouro",
            FontWeight = FontWeights.SemiBold,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        connectionBadge = new OuroBadge
        {
            Text = "Connecting",
            Tone = OuroTone.Secondary,
            Variant = OuroVariant.Soft,
            HorizontalAlignment = HorizontalAlignment.Left,
        };
        var header = new StackPanel { Spacing = 6 };
        header.Children.Add(sidebarAgent);
        header.Children.Add(connectionBadge);
        Navigation.Header = header;

        var chooseAgent = new OuroButton
        {
            Label = "Choose agent…",
            Tone = OuroTone.Secondary,
            Variant = OuroVariant.Plain,
            Size = OuroSize.Small,
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        ToolTipService.SetToolTip(chooseAgent, "Choose agent (Ctrl+Shift+O)");
        chooseAgent.Click += (_, _) => ChooseAgent();
        Navigation.Footer = chooseAgent;

        bannerTryAgain = new OuroButton { Label = "Try again", Tone = OuroTone.Primary, Variant = OuroVariant.Outline, Size = OuroSize.Small };
        bannerTryAgain.Click += (_, _) => Refresh();
        bannerDismiss = new OuroButton { Label = "Dismiss", Tone = OuroTone.Secondary, Variant = OuroVariant.Plain, Size = OuroSize.Small };
        bannerDismiss.Click += (_, _) => vm?.DismissError();

        approvalViews = new KeyedViews<ApprovalView>(ApprovalCards, view => view.Card);
        threadApprovalViews = new KeyedViews<ApprovalView>(ThreadApprovals, view => view.Card);
        senseViews = new KeyedViews<SenseView>(SenseCards, view => view.Card);

        MarkHeadings();
        ConfigureTabs();
        ConfigureAccelerators();
        WireEvents();

        lookTimer = ui.CreateTimer();
        lookTimer.Interval = TimeSpan.FromSeconds(2);
        lookTimer.Tick += (_, _) => Observe(LookAsync());
        tickTimer = ui.CreateTimer();
        tickTimer.Interval = TimeSpan.FromSeconds(5);
        tickTimer.Tick += (_, _) => Tick();
        Closed += (_, _) =>
        {
            lookTimer.Stop();
            EndSession();
        };

        Observe(LookAsync());
        lookTimer.Start();
    }

    // Setup

    private void MarkHeadings()
    {
        foreach (var title in new TextBlock[] { ConnectTitle, OverviewTitle, ConversationsTitle, ApprovalsTitle, SensesTitle, ContinuityTitle, SearchTitle, BundleTitle, ComposedTitle })
            AutomationProperties.SetHeadingLevel(title, AutomationHeadingLevel.Level1);
        AutomationProperties.SetHeadingLevel(ThreadTitle, AutomationHeadingLevel.Level2);
    }

    private void ConfigureTabs()
    {
        ConversationTabs.Items = new OuroTabItem[] { new("all", "All"), new("unread", "Unread") };
        ConversationTabs.Value = "all";
        ConversationTabs.Changed += (_, _) => RenderConversationsNow();

        ContinuityTabs.Items = new OuroTabItem[]
        {
            new("obligations", "Obligations"),
            new("habits", "Habits & schedule"),
            new("cares", "Cares & episodes"),
        };
        ContinuityTabs.Value = "obligations";
        ContinuityTabs.Changed += (_, _) => RenderAll();

        ComposedViewTabs.Items = ComposedViews.Select(view => new OuroTabItem(view.Value, view.Label)).ToArray();
        ComposedViewTabs.Value = "status";
        ComposedViewTabs.Changed += (_, value) => LoadComposedButton.Label = $"Load the {ComposedLabel(value).ToLowerInvariant()} view";
    }

    private void WireEvents()
    {
        OpenBundleButton.Click += (_, _) => Observe(OpenBundleAsync());
        Navigation.Pressed += (_, label) => ShowPage(label);
        RefreshButton.Click += (_, _) => Refresh();
        ReviewApprovalsButton.Click += (_, _) => ShowPage(ApprovalsPage);
        SensesAttentionButton.Click += (_, _) => ShowPage(SensesPage);
        StartConversationButton.Click += (_, _) => StartConversation();
        ConversationFilter.TextChanged += (_, _) => RenderConversationsNow();
        ConversationList.Selected += (_, id) =>
        {
            if (vm is not null) vm.SelectedConversationId = id;
        };
        Composer.Send += (_, text) => Send(text);
        JumpToLatestButton.Click += (_, _) => ScrollMessagesToLatest();
        MessageScroller.ViewChanged += (_, _) => UpdateJumpToLatestVisibility();
        StopWaitingButton.Click += (_, _) => StopWaiting();
        SearchInput.TextChanged += (_, query) =>
        {
            if (vm is { } model) Observe(model.SearchDebouncedAsync(query));
        };
        SearchInput.Submitted += (_, query) =>
        {
            if (vm is { } model) Observe(model.SearchAsync(query));
        };
        ImportButton.Click += (_, _) => ConfirmImport();
        LoadComposedButton.Click += (_, _) => Observe(LoadComposedViewAsync());

        ComposedSurface.OnPress = async (press, _) =>
        {
            if (vm is not { } model || actionRuntime is not { } runtime ||
                !OuroCompanion.Core.OuroActions.All.TryGetValue(press.Action, out var action))
            {
                vm?.ReportError(new InvalidOperationException("The companion doesn't know this action. Ask Ouro to compose the view again."));
                return;
            }
            try
            {
                OuroActionGuard.EnsureComposedActionAllowed(action, press.Confirmed);
                if (action.Id == "decide_checkpoint")
                    EnsureCheckpointDigest(model, press.Input);
                var outcome = await runtime.InvokeAsync(new OuroCall(action.Id, press.Input, OuroDoor.Person)
                {
                    Caller = "person",
                });
                if (outcome.State != OuroOutcomeState.Done)
                {
                    model.ReportError(new InvalidOperationException(outcome.Summary));
                    return;
                }
                if (session is { } current)
                    await model.RefreshAsync(current.Token);
            }
            catch (Exception error) when (error is InvalidOperationException or OuroDaemonException or HttpRequestException or JsonException or OperationCanceledException)
            {
                model.ReportError(error);
            }
        };
        ComposedSurface.OnHandoff = handoff =>
        {
            if (handoff.Action != "migrate_bundle") return;
            ShowPage(ImportPage);
            BundleSection.UpdateLayout();
            ImportButton.Focus(FocusState.Programmatic);
        };
    }

    private void ConfigureAccelerators()
    {
        RootGrid.KeyboardAcceleratorPlacementMode = KeyboardAcceleratorPlacementMode.Hidden;
        for (var index = 0; index < ShortcutPages.Length; index++)
        {
            var page = ShortcutPages[index];
            AddAccelerator(VirtualKey.Number1 + index, VirtualKeyModifiers.Control, () =>
            {
                if (vm is null || dialogOpen) return false;
                ShowPage(page);
                return true;
            });
        }
        AddAccelerator(VirtualKey.F5, VirtualKeyModifiers.None, RefreshShortcut);
        AddAccelerator(VirtualKey.R, VirtualKeyModifiers.Control, RefreshShortcut);
        AddAccelerator(VirtualKey.F, VirtualKeyModifiers.Control, () =>
        {
            if (vm is null || dialogOpen) return false;
            ShowPage(SearchPage);
            SearchSection.UpdateLayout();
            SearchInput.FocusInput(FocusState.Keyboard);
            return true;
        });
        AddAccelerator(VirtualKey.O, VirtualKeyModifiers.Control | VirtualKeyModifiers.Shift, () =>
        {
            if (vm is null || dialogOpen) return false;
            ChooseAgent();
            return true;
        });
        AddAccelerator(VirtualKey.Enter, VirtualKeyModifiers.Control, () => DecideSelected("approve"));
        AddAccelerator(VirtualKey.Back, VirtualKeyModifiers.Control, () => DecideSelected("deny"));
        AddAccelerator(VirtualKey.Escape, VirtualKeyModifiers.None, () =>
        {
            if (vm is not { } model || dialogOpen || activePage != ConversationsPage) return false;
            if (!model.CanStopWaiting(model.SelectedConversationId)) return false;
            StopWaiting();
            return true;
        });
    }

    /// <summary>Adds a shortcut; <paramref name="handler"/> says whether it acted, so a key it didn't use still reaches the control.</summary>
    private void AddAccelerator(VirtualKey key, VirtualKeyModifiers modifiers, Func<bool> handler)
    {
        var accelerator = new KeyboardAccelerator { Key = key, Modifiers = modifiers };
        accelerator.Invoked += (_, args) => args.Handled = handler();
        RootGrid.KeyboardAccelerators.Add(accelerator);
    }

    // Finding Ouro and connecting

    private async Task LookAsync()
    {
        if (looking || vm is not null) return;
        looking = true;
        OuroDiscoveryScan found;
        try
        {
            var remembered = preferences.LastBundlePath;
            found = await Task.Run(() => OuroDaemonDiscovery.Scan(remembered));
        }
        finally
        {
            looking = false;
        }
        if (vm is not null) return;
        scan = found;
        hasLooked = true;
        // A run that failed stays skipped only while it runs; when Ouro restarts, it's a new run.
        failedRuns.IntersectWith(found.Running.Select(daemon => daemon.RunKey));
        if (!choosing && connectingTo is null &&
            OuroDaemonDiscovery.AutoConnectChoice(found.Running, preferences.LastBundlePath, failedRuns) is { } choice)
        {
            await ConnectAsync(choice);
            return;
        }
        RenderConnect();
    }

    private async Task ConnectAsync(OuroDiscoveredDaemon daemon)
    {
        if (connectingTo is not null || vm is not null) return;
        connectingTo = daemon;
        connectError = null;
        RenderConnect();
        try
        {
            var client = daemon.MakeClient(http);
            await client.GetHealthAsync();
            var bundle = daemon.BundlePath;
            var model = new OuroCompanionViewModel(
                client,
                bundle,
                rediscover: () => Task.Run(() => OuroDaemonDiscovery.Running(bundle)?.MakeClient(http)),
                agentSettings: () => OuroDaemonDiscovery.Running(bundle)?.AgentSettings() ?? OuroAgentSettings.Load(bundle, null));
            preferences = preferences with { LastBundlePath = bundle };
            preferences.Save();
            connectingTo = null;
            StartSession(model, daemon.Agent);
        }
        catch (Exception error) when (error is OuroDaemonException or HttpRequestException or ArgumentException or InvalidOperationException or OperationCanceledException)
        {
            failedRuns.Add(daemon.RunKey);
            connectError = $"{daemon.Agent}: {error.Message}";
        }
        finally
        {
            connectingTo = null;
        }
        if (vm is null) RenderConnect();
    }

    private async Task OpenBundleAsync()
    {
        var picker = new FolderPicker { SuggestedStartLocation = PickerLocationId.ComputerFolder };
        picker.FileTypeFilter.Add("*");
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(this));
        var folder = await picker.PickSingleFolderAsync();
        if (folder is null || vm is not null) return;
        if (!folder.Path.TrimEnd('\\', '/').EndsWith(".ouro", StringComparison.OrdinalIgnoreCase))
        {
            connectError = "That folder isn't an agent bundle. Choose a folder whose name ends in .ouro.";
            RenderConnect();
            return;
        }
        preferences = preferences with { LastBundlePath = folder.Path };
        preferences.Save();
        choosing = false;
        connectError = null;
        await LookAsync();
    }

    private void RenderConnect()
    {
        ConnectErrorCard.Visibility = Vis(connectError is not null);
        if (connectError is null) shown.Remove(ConnectErrorText);
        else if (SetRichText(ConnectErrorText, connectError)) Announce(ConnectErrorText);

        var running = scan?.Running ?? Array.Empty<OuroDiscoveredDaemon>();
        var idle = scan?.Idle ?? Array.Empty<string>();
        var showChooser = hasLooked && running.Count > 0 && (running.Count > 1 || choosing || connectingTo is null);
        var showNotRunning = hasLooked && running.Count == 0 && connectingTo is null;
        LookingPanel.Visibility = Vis(!showChooser && !showNotRunning);
        var lookingText = connectingTo is { } target ? $"Connecting to {target.Agent}" : "Looking for Ouro on this PC";
        if (LookingText.Text != lookingText)
        {
            LookingText.Text = lookingText;
            Announce(LookingText);
        }
        NotRunningPanel.Visibility = Vis(showNotRunning);
        if (showNotRunning) RenderStartCommands(idle);
        ChooserPanel.Visibility = Vis(showChooser);
        if (showChooser) RenderChooser(running);
        ConnectFooterText.Text = showChooser ? "Choose an agent to connect to."
            : connectingTo is not null ? ""
            : "Looking again every few seconds.";
    }

    private void RenderStartCommands(IReadOnlyList<string> idle)
    {
        NotRunningText.Text = idle.Count switch
        {
            0 => $"There are no agent bundles in {OuroDaemonDiscovery.DefaultBundlesDirectory}. Open a bundle kept somewhere else, or set up an agent with Ouro first.",
            1 => "Start it in a terminal, and the companion connects as soon as it's up.",
            _ => "Start one in a terminal, and the companion connects as soon as it's up.",
        };
        var listed = idle.Take(4).ToArray();
        if (!Changed(StartCommands, string.Join("\n", listed) + "\n" + idle.Count)) return;
        StartCommands.Children.Clear();
        foreach (var bundle in listed)
        {
            var command = OuroDaemonDiscovery.StartCommand(bundle);
            var row = new Grid { ColumnSpacing = 8 };
            row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
            row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
            var text = new TextBlock
            {
                Text = command,
                FontFamily = mono,
                IsTextSelectionEnabled = true,
                TextWrapping = TextWrapping.Wrap,
                VerticalAlignment = VerticalAlignment.Center,
            };
            var copy = new OuroButton { Label = "Copy", Tone = OuroTone.Secondary, Variant = OuroVariant.Outline, Size = OuroSize.Small };
            AutomationProperties.SetName(copy, $"Copy the command that starts {BundleName(bundle)}");
            copy.Click += (_, _) => Observe(CopyAsync(copy, command));
            Grid.SetColumn(copy, 1);
            row.Children.Add(text);
            row.Children.Add(copy);
            StartCommands.Children.Add(row);
        }
        if (idle.Count > listed.Length)
        {
            StartCommands.Children.Add(new TextBlock
            {
                Text = $"…and {OuroCompanionText.Count(idle.Count - listed.Length, "more agent")}.",
                Opacity = 0.7,
                TextWrapping = TextWrapping.Wrap,
            });
        }
    }

    private void RenderChooser(IReadOnlyList<OuroDiscoveredDaemon> running)
    {
        RunningAgentsText.Text = OuroCompanionText.RunningAgents(running.Count);
        var now = DateTimeOffset.Now;
        foreach (var daemon in running)
        {
            if (!chooserEntries.TryGetValue(daemon.RunKey, out var entry))
            {
                var button = new OuroButton { Label = "Connect", Tone = OuroTone.Primary, Variant = OuroVariant.Solid, Size = OuroSize.Small };
                AutomationProperties.SetName(button, $"Connect to {daemon.Agent}");
                var created = new ChooserEntry(new OuroItem { Title = daemon.Agent, Actions = button }, button, daemon);
                button.Click += (_, _) => Observe(ConnectAsync(created.Daemon));
                chooserEntries[daemon.RunKey] = created;
                entry = created;
            }
            entry.Daemon = daemon;
            var lastUsed = preferences.LastBundlePath is { } last && OuroDaemonDiscovery.SamePath(daemon.BundlePath, last);
            entry.Item.Description = OuroCompanionText.Started(daemon, now) + (lastUsed ? " · Last used" : "");
            var busy = connectingTo?.RunKey == daemon.RunKey;
            entry.Button.IsBusy = busy;
            entry.Button.IsEnabled = connectingTo is null || busy;
        }
        var keys = running.Select(daemon => daemon.RunKey).ToArray();
        foreach (var stale in chooserEntries.Keys.Except(keys).ToArray())
            chooserEntries.Remove(stale);
        if (Changed(RunningAgentsGroup, string.Join("\n", keys)))
            RunningAgentsGroup.Items = keys.Select(key => (FrameworkElement)chooserEntries[key].Item).ToArray();
    }

    // One agent's session

    private void StartSession(OuroCompanionViewModel model, string agent)
    {
        lookTimer.Stop();
        choosing = false;
        connectError = null;
        vm = model;
        sessionAgent = agent;
        session = new CancellationTokenSource();
        actionRuntime = CompanionActions.CreateRuntime(() => model.Client);
        ResetSessionViews();
        model.PropertyChanged += OnModelChanged;
        ConnectView.Visibility = Visibility.Collapsed;
        CompanionView.Visibility = Visibility.Visible;
        ShowPage(OverviewPage);
        var token = session.Token;
        Observe(model.RefreshAsync(token));
        Observe(model.RunEventLoopAsync(token));
        tickCount = 0;
        tickTimer.Start();
    }

    private void EndSession()
    {
        tickTimer.Stop();
        // Cancelled, not disposed: the session's requests may still hold its token.
        session?.Cancel();
        session = null;
        if (vm is { } model) model.PropertyChanged -= OnModelChanged;
        vm = null;
        actionRuntime = null;
    }

    private void ChooseAgent()
    {
        if (vm is null) return;
        EndSession();
        choosing = true;
        connectError = null;
        Title = "Ouro";
        CompanionView.Visibility = Visibility.Collapsed;
        ConnectView.Visibility = Visibility.Visible;
        RenderConnect();
        Observe(LookAsync());
        lookTimer.Start();
    }

    private void ResetSessionViews()
    {
        shown.Clear();
        renderedMessages.Clear();
        renderedAttachmentSignatures.Clear();
        renderedConversationId = null;
        bannerAnnounced = null;
        replyingShown = false;
        MessageStack.Children.Clear();
        SearchResults.Children.Clear();
        approvalViews.Clear();
        threadApprovalViews.Clear();
        senseViews.Clear();
        ConversationFilter.Text = "";
        SearchInput.Text = "";
        ComposedSurface.Visibility = Visibility.Collapsed;
        ComposedEmpty.Visibility = Visibility.Visible;
    }

    private void OnModelChanged(object? sender, PropertyChangedEventArgs e) => QueueRender();

    private void Tick()
    {
        if (vm is not { } model || session is not { } current) return;
        model.PruneExpiredApprovals();
        tickCount++;
        // Ouro's events bring conversations and approvals; a refresh every half minute brings the rest, such as senses.
        if (tickCount % 6 == 0 && !model.IsLoading && !dialogOpen)
            Observe(model.RefreshAsync(current.Token));
        // Drawing again keeps times such as "Expires in 2 min" current.
        RenderAll();
    }

    private void Refresh()
    {
        if (vm is not { } model || session is not { } current || model.IsLoading) return;
        Observe(model.RefreshAsync(current.Token));
    }

    private bool RefreshShortcut()
    {
        if (vm is null || dialogOpen) return false;
        Refresh();
        return true;
    }

    private void ShowPage(string page)
    {
        activePage = page;
        Navigation.Current = page;
        OverviewSection.Visibility = Vis(page == OverviewPage);
        ConversationSection.Visibility = Vis(page == ConversationsPage);
        ApprovalsSection.Visibility = Vis(page == ApprovalsPage);
        SensesSection.Visibility = Vis(page == SensesPage);
        ContinuitySection.Visibility = Vis(page == ContinuityPage);
        SearchSection.Visibility = Vis(page == SearchPage);
        BundleSection.Visibility = Vis(page == ImportPage);
        ComposedSection.Visibility = Vis(page == ComposedPage);
        RenderAll();
        if (page == ConversationsPage && renderedMessages.Count > 0)
        {
            MessageScroller.UpdateLayout();
            ScrollMessagesToLatest();
        }
    }

    // Rendering

    /// <summary>Draws again on the window's thread; the view model reports changes from any thread.</summary>
    private void QueueRender()
    {
        if (Interlocked.Exchange(ref renderQueued, 1) == 1) return;
        if (!ui.TryEnqueue(() =>
            {
                Interlocked.Exchange(ref renderQueued, 0);
                RenderAll();
            }))
        {
            Interlocked.Exchange(ref renderQueued, 0);
        }
    }

    private void RenderAll()
    {
        if (vm is not { } model) return;
        var now = DateTimeOffset.Now;
        RenderChrome(model);
        RenderBanner(model);
        RenderOverview(model);
        RenderConversations(model);
        RenderApprovals(model, now);
        RenderSenses(model, now);
        RenderContinuity(model);
        RenderSearch(model);
        RenderImport(model);
    }

    /// <summary>Whether the first refresh is still on its way: nothing loaded yet, and nothing has gone wrong.</summary>
    private static bool StillLoading(OuroCompanionViewModel model) =>
        model.LastRefreshedAt is null && !model.IsOffline && model.Error is null;

    private void RenderChrome(OuroCompanionViewModel model)
    {
        var agent = model.AgentName ?? sessionAgent ?? "Ouro";
        var title = $"Ouro · {agent}";
        if (Title != title) Title = title;
        sidebarAgent.Text = agent;
        var connection = OuroCompanionText.ConnectionLabel(model.IsOffline, model.EventStreamStatus, model.LastRefreshedAt is not null);
        connectionBadge.Text = connection;
        connectionBadge.Tone = connection switch
        {
            "Offline" => OuroTone.Destructive,
            "Live" => OuroTone.Success,
            "Reconnecting" => OuroTone.Warning,
            _ => OuroTone.Secondary,
        };
        AutomationProperties.SetName(connectionBadge, $"Connection: {connection}");

        var unread = model.Conversations.Count(item => item.Unread);
        var approvals = model.Approvals.Count;
        var attention = model.SensesNeedingAttention;
        if (Changed(Navigation, $"{unread}|{approvals}|{attention}"))
        {
            Navigation.Sections = new OuroSidebarSection[]
            {
                new("Ouro", new OuroSidebarItem[]
                {
                    new(OverviewPage, ""),
                    new(ConversationsPage, "", CountBadge(unread)),
                    new(ApprovalsPage, "", CountBadge(approvals)),
                    new(SensesPage, "", CountBadge(attention)),
                    new(ContinuityPage, ""),
                    new(SearchPage, ""),
                }),
                new("Tools", new OuroSidebarItem[]
                {
                    new(ImportPage, ""),
                    new(ComposedPage, ""),
                }),
            };
            Navigation.Current = activePage;
        }
    }

    private void RenderBanner(OuroCompanionViewModel model)
    {
        string? text;
        if (model.IsOffline)
        {
            Banner.Title = "Ouro isn't answering";
            text = model.Error ?? $"The companion lost its connection to Ouro at {model.Address}. It keeps trying, in case Ouro restarted.";
            bannerTryAgain.IsBusy = model.IsLoading;
            Banner.Action = bannerTryAgain;
        }
        else if (model.Error is { Length: > 0 } error)
        {
            Banner.Title = "That didn't work";
            text = error;
            Banner.Action = bannerDismiss;
        }
        else
        {
            text = null;
        }
        Banner.Visibility = Vis(text is not null);
        if (text is null)
        {
            bannerAnnounced = null;
            return;
        }
        SetRichText(BannerText, text);
        if (text != bannerAnnounced)
        {
            bannerAnnounced = text;
            Announce(BannerText);
        }
    }

    private void RenderOverview(OuroCompanionViewModel model)
    {
        var agent = model.AgentName ?? sessionAgent;
        OverviewTitle.Text = agent is null ? "Ouro" : $"Ouro · {agent}";
        var description = model.Status?.Message ?? (StillLoading(model) ? "Connecting to Ouro…" : "");
        OverviewDescription.Text = description;
        OverviewDescription.Visibility = Vis(description.Length > 0);
        LastRefreshedText.Text = model.LastRefreshedAt is { } at ? $"Updated {at.ToLocalTime().ToString("t", CultureInfo.CurrentCulture)}" : "";
        RefreshButton.IsBusy = model.IsLoading;

        var status = model.Status;
        OverviewLoading.Visibility = Vis(status is null && StillLoading(model));
        OverviewBody.Visibility = Vis(status is not null);
        if (status is null) return;

        RuntimeStateBadge.Text = OuroCompanionText.RuntimeStateLabel(model.IsPaused, status.Status);
        RuntimeStateBadge.Tone = model.IsPaused ? OuroTone.Warning : status.Status switch
        {
            "ready" => OuroTone.Success,
            "needs_attention" => OuroTone.Destructive,
            _ => OuroTone.Secondary,
        };
        if (model.EffectiveLanes?.Outward?.ModelAndEffort is { } replies)
        {
            ModelBadge.Text = replies;
            AutomationProperties.SetName(ModelBadge, $"Replies use {replies}");
            ModelBadge.Visibility = Visibility.Visible;
        }
        else
        {
            ModelBadge.Visibility = Visibility.Collapsed;
        }
        ReviewApprovalsButton.Visibility = Vis(model.Approvals.Count > 0);
        ReviewApprovalsButton.Label = OuroCompanionText.ReviewApprovals(model.Approvals.Count);
        SensesAttentionButton.Visibility = Vis(model.SensesNeedingAttention > 0);
        SensesAttentionButton.Label = OuroCompanionText.SensesNeedingAttention(model.SensesNeedingAttention);

        RenderFindings(model, status);
        RenderLanes(model, status);
        RenderRuntimeFacts(model, status);
        RenderMcp(status);
    }

    private void RenderFindings(OuroCompanionViewModel model, OuroStatus status)
    {
        var findings = model.DoctorFindings;
        var title = OuroCompanionText.FindingsTitle(status.Diagnostics, findings);
        FindingsCard.Visibility = Vis(title is not null);
        if (title is null) return;
        FindingsCard.Title = title;
        FindingsFallbackText.Visibility = Vis(findings.Count == 0);
        FindingsGroup.Visibility = Vis(findings.Count > 0);
        if (findings.Count == 0)
        {
            // Ouro counted problems, but doctor didn't list them: say where to see them.
            SetRichText(FindingsFallbackText, $"Run {OuroCompanionText.DoctorCommand(model.BundlePath)} to see each one and how to fix it.");
            return;
        }
        if (!Changed(FindingsGroup, string.Join("\n", findings.Select(finding => $"{finding.Id}|{finding.Severity}|{finding.Repair}|{finding.Actor}")))) return;
        FindingsGroup.Items = findings.Select(FindingItem).ToArray();
    }

    private static FrameworkElement FindingItem(OuroDiagnostic finding)
    {
        var (label, tone) = finding.Severity switch
        {
            "error" => ("Problem", OuroTone.Destructive),
            "warning" => ("Warning", OuroTone.Warning),
            _ => ("Note", OuroTone.Secondary),
        };
        var badges = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6, VerticalAlignment = VerticalAlignment.Center };
        if (finding.ActorLabel is { } actor)
            badges.Children.Add(new OuroBadge { Text = actor, Tone = OuroTone.Secondary, Variant = OuroVariant.Outline });
        badges.Children.Add(new OuroBadge { Text = label, Tone = tone, Variant = OuroVariant.Soft });
        return new OuroItem
        {
            Title = Plain(finding.Message),
            Description = Plain(finding.Repair ?? ""),
            Actions = badges,
        };
    }

    private void RenderLanes(OuroCompanionViewModel model, OuroStatus status)
    {
        var lanes = model.EffectiveLanes;
        var outward = Plain(OuroCompanionText.LaneSummary(lanes?.Outward, status.LanesComplete?.Outward));
        var inner = Plain(OuroCompanionText.LaneSummary(lanes?.Inner, status.LanesComplete?.Inner));
        if (Changed(LanesList, outward + "\n" + inner))
            LanesList.Items = new OuroDescriptionItem[] { new("Outward", outward), new("Inner", inner) };

        var source = model.LaneSource;
        LanesChangedCard.Visibility = Vis(source == OuroLaneSource.AgentFileChangedSinceStart);
        if (source == OuroLaneSource.AgentFileChangedSinceStart)
            SetRichText(LanesChangedText, "Ouro still runs with the settings it read at startup. Restart it with `ouro-v2 up` to use these.");
        var note = source switch
        {
            OuroLaneSource.AgentFile => "From this agent's agent.json, which Ouro read when it started.",
            OuroLaneSource.Unknown => "The companion couldn't read this agent's agent.json, and Ouro doesn't report its model over its API.",
            _ => null,
        };
        LaneSourceText.Visibility = Vis(note is not null);
        LaneSourceText.Text = note ?? "";
    }

    private void RenderRuntimeFacts(OuroCompanionViewModel model, OuroStatus status)
    {
        // Only what Ouro reports: a fact it leaves out is left out here, never shown as zero.
        var facts = new List<OuroDescriptionItem>
        {
            new("Engine", status.Engine is { } engine ? $"{engine.Name} {engine.Version}" : "Unknown"),
        };
        if (model.Health?.UptimeMs is { } uptime)
            facts.Add(new("Running for", OuroCompanionText.Duration(uptime)));
        facts.Add(new("Address", model.Address));
        if (status.RunningJobs is { } jobs)
            facts.Add(new("Background jobs", $"{jobs} running"));
        var extensions = new List<string>();
        if (status.SkillsCount is { } skills) extensions.Add(OuroCompanionText.Count(skills, "skill"));
        if (status.PluginsCount is { } plugins) extensions.Add(OuroCompanionText.Count(plugins, "plugin"));
        if (extensions.Count > 0)
            facts.Add(new("Extensions", string.Join(", ", extensions)));
        if (model.BundlePath is { } bundle)
            facts.Add(new("Bundle", bundle));
        if (Changed(RuntimeFactsList, string.Join("\n", facts.Select(fact => fact.Term + "|" + fact.Details))))
            RuntimeFactsList.Items = facts.ToArray();
    }

    private void RenderMcp(OuroStatus status)
    {
        var mcp = status.McpServers;
        var servers = mcp?.Servers ?? Array.Empty<OuroMcpServerStatus>();
        var diagnostics = mcp?.Diagnostics ?? Array.Empty<string>();
        McpServersTable.Visibility = Vis(servers.Count > 0);
        var rows = string.Join(";", servers.Select(server => string.Join("|",
            SafeTable(server.Name),
            SafeTable(server.Transport),
            SafeTable(server.Connected ? "Connected"
                : server.Error is { Length: > 0 } error ? $"Failed ({error})"
                : TitleCase(server.Status)),
            server.ToolsCount.ToString(CultureInfo.CurrentCulture))));
        if (Changed(McpServersTable, rows)) McpServersTable.Rows = rows;
        McpDiagnosticsCard.Visibility = Vis(diagnostics.Count > 0);
        McpDiagnosticsText.Text = string.Join("\n", diagnostics);
        McpEmptyText.Visibility = Vis(servers.Count == 0 && diagnostics.Count == 0);
        McpEmptyText.Text = mcp is null
            ? "This version of Ouro doesn't report its tool servers."
            : "This agent's bundle doesn't configure any tool servers.";
    }

    // Conversations

    private void RenderConversationsNow()
    {
        if (vm is { } model) RenderConversations(model);
    }

    private void RenderConversations(OuroCompanionViewModel model)
    {
        ConversationsDescription.Text = OuroCompanionText.ConversationsDescription(model.EffectiveLanes);
        var conversations = model.Conversations;
        ConversationsLoading.Visibility = Vis(conversations.Count == 0 && StillLoading(model));
        ConversationsEmpty.Visibility = Vis(conversations.Count == 0 && model.LastRefreshedAt is not null);
        ConversationsBody.Visibility = Vis(conversations.Count > 0);
        if (conversations.Count == 0) return;

        var unread = conversations.Count(item => item.Unread);
        if (Changed(ConversationTabs, $"{conversations.Count}|{unread}"))
        {
            var value = ConversationTabs.Value;
            ConversationTabs.Items = new OuroTabItem[]
            {
                new("all", $"All ({conversations.Count})"),
                new("unread", $"Unread ({unread})"),
            };
            ConversationTabs.Value = value == "unread" ? "unread" : "all";
        }

        var unreadOnly = ConversationTabs.Value == "unread";
        var term = ConversationFilter.Text.Trim();
        var rows = conversations
            .Where(item => !unreadOnly || item.Unread)
            .Where(item => term.Length == 0 ||
                item.Title.Contains(term, StringComparison.CurrentCultureIgnoreCase) ||
                (item.Preview?.Contains(term, StringComparison.CurrentCultureIgnoreCase) ?? false))
            .Select(item => new OuroConversationRow(
                item.Id,
                item.Title,
                item.UpdatedAt is { } at ? ShortTime(at) : "",
                OneLine(item.Preview),
                item.Unread))
            .ToArray();
        if (Changed(ConversationList, string.Join("\n", rows.Select(row => $"{row.Id}|{row.Title}|{row.Time}|{row.Preview}|{row.Unread}"))))
            ConversationList.Rows = rows;
        var empty = unreadOnly && term.Length == 0
            ? "All caught up. Nothing unread right now."
            : "No matching conversations. Clear the filter to see every conversation.";
        if (ConversationList.Empty != empty) ConversationList.Empty = empty;

        var selected = model.SelectedConversationId;
        if (selected is null || !conversations.Any(item => item.Id == selected))
        {
            // Opening a conversation marks it read, so open one only while the person is looking at this page.
            if (activePage != ConversationsPage) return;
            selected = conversations[0].Id;
            model.SelectedConversationId = selected;
        }
        if (ConversationList.SelectedId != selected) ConversationList.SelectedId = selected;
        RenderThread(model, conversations.First(item => item.Id == selected));
    }

    private void RenderThread(OuroCompanionViewModel model, OuroConversation conversation)
    {
        ThreadTitle.Text = conversation.Title;
        AutomationProperties.SetName(MessageScroller, $"Conversation with {conversation.Title}");

        var firstRender = !string.Equals(renderedConversationId, conversation.Id, StringComparison.Ordinal);
        if (firstRender)
        {
            MessageStack.Children.Clear();
            renderedMessages.Clear();
            renderedAttachmentSignatures.Clear();
            renderedConversationId = conversation.Id;
        }

        var wasAtBottom = renderedMessages.Count == 0 ||
            OuroChatRules.AtBottom(MessageScroller.VerticalOffset, MessageScroller.ScrollableHeight);
        var messages = model.MessagesForConversation(conversation.Id).Where(message => message.HasContent).ToArray();
        var activeIds = new HashSet<string>(messages.Select(message => message.Id), StringComparer.Ordinal);
        foreach (var staleId in renderedMessages.Keys.Where(id => !activeIds.Contains(id)).ToArray())
        {
            MessageStack.Children.Remove(renderedMessages[staleId].Container);
            renderedMessages.Remove(staleId);
            renderedAttachmentSignatures.Remove(staleId);
        }

        string? previousRole = null;
        for (var index = 0; index < messages.Length; index++)
        {
            var message = messages[index];
            var role = ToMessageRole(message.Role);
            var author = role switch
            {
                OuroMessageRole.User => "You",
                OuroMessageRole.System => "",
                _ => "Ouro",
            };
            var continued = previousRole is not null && string.Equals(previousRole, message.Role, StringComparison.OrdinalIgnoreCase);
            previousRole = message.Role;
            var text = OuroMarkdownFormatter.ToReadableText(message.Text);
            var time = message.CreatedAt is { } at ? ShortTime(at) : "";

            if (!renderedMessages.TryGetValue(message.Id, out var entry))
            {
                var bubble = new HxMessage
                {
                    Author = author,
                    Time = time,
                    Text = text,
                    Role = role,
                    Continued = continued,
                    Streaming = message.IsStreaming,
                };
                var attachments = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
                var container = new StackPanel { Spacing = 6 };
                container.Children.Add(bubble);
                container.Children.Add(attachments);
                entry = (container, bubble, attachments);
                renderedMessages[message.Id] = entry;
                MessageStack.Children.Insert(Math.Min(index, MessageStack.Children.Count), container);
                if (!firstRender && activePage == ConversationsPage && role != OuroMessageRole.User && text.Length > 0)
                    Notify(MessageScroller, author.Length > 0 ? $"{author}: {Truncate(text, 280)}" : Truncate(text, 280));
            }
            else
            {
                // Update in place by id, so a new message never rebuilds the thread or moves the person's place in it.
                if (entry.Bubble.Author != author) entry.Bubble.Author = author;
                if (entry.Bubble.Time != time) entry.Bubble.Time = time;
                if (entry.Bubble.Text != text) entry.Bubble.Text = text;
                if (entry.Bubble.Role != role) entry.Bubble.Role = role;
                if (entry.Bubble.Continued != continued) entry.Bubble.Continued = continued;
                if (entry.Bubble.Streaming != message.IsStreaming) entry.Bubble.Streaming = message.IsStreaming;
                var current = MessageStack.Children.IndexOf(entry.Container);
                if (current >= 0 && current != index)
                {
                    MessageStack.Children.RemoveAt(current);
                    MessageStack.Children.Insert(Math.Min(index, MessageStack.Children.Count), entry.Container);
                }
            }
            RenderMessageAttachments(message.Id, entry.Attachments, message.Attachments);
        }

        var now = DateTimeOffset.Now;
        var approvals = model.ApprovalsForConversation(conversation.Id);
        threadApprovalViews.Show(
            approvals,
            ApprovalKey,
            approval => CreateApprovalView(approval, inConversation: true),
            (view, approval) => UpdateApprovalView(view, approval, inConversation: true, model, now));
        ThreadEmptyText.Visibility = Vis(messages.Length == 0 && approvals.Count == 0);

        var streaming = model.IsConversationStreaming(conversation.Id);
        ReplyingRow.Visibility = Vis(streaming);
        StopWaitingButton.Visibility = Vis(model.CanStopWaiting(conversation.Id));
        if (streaming && !replyingShown) Announce(ReplyingText);
        replyingShown = streaming;
        Composer.Sending = streaming;
        var reason = model.IsOffline ? "Ouro isn't answering right now." : "";
        if (Composer.SendDisabledReason != reason) Composer.SendDisabledReason = reason;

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

        var signature = string.Join(";", attachments.Select(item => $"{item.Id}|{item.Handle}|{item.MimeType}|{item.AltText}|{item.DataUrl?.Length ?? 0}"));
        panel.Visibility = Visibility.Visible;
        if (renderedAttachmentSignatures.TryGetValue(messageId, out var existing) && existing == signature) return;
        renderedAttachmentSignatures[messageId] = signature;

        panel.Children.Clear();
        foreach (var attachment in attachments)
        {
            var content = new StackPanel { Spacing = 6 };
            if (attachment.IsImage && attachment.TryDecodeImageBytes(out var bytes))
            {
                var image = new Image { MaxWidth = 180, MaxHeight = 120, Stretch = Stretch.UniformToFill };
                AutomationProperties.SetName(image, attachment.DisplayLabel);
                Observe(LoadBitmapAsync(image, bytes));
                content.Children.Add(image);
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
            content.Children.Add(badges);
            content.Children.Add(new TextBlock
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
                Content = content,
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
            // The image couldn't be decoded. Its badges and label still say what it is, so there's nothing to report.
        }
    }

    private void ScrollMessagesToLatest() =>
        MessageScroller.ChangeView(null, MessageScroller.ScrollableHeight, null, true);

    private void UpdateJumpToLatestVisibility() =>
        JumpToLatestButton.Visibility = Vis(!OuroChatRules.AtBottom(MessageScroller.VerticalOffset, MessageScroller.ScrollableHeight));

    private static OuroMessageRole ToMessageRole(string role) => role.ToLowerInvariant() switch
    {
        "person" or "user" => OuroMessageRole.User,
        "system" or "notice" => OuroMessageRole.System,
        _ => OuroMessageRole.Assistant,
    };

    private void StartConversation()
    {
        if (vm is not { } model) return;
        model.StartConversation();
        RenderAll();
        ConversationsBody.UpdateLayout();
        FocusComposer();
    }

    private void Send(string text)
    {
        if (vm is not { } model || string.IsNullOrWhiteSpace(text)) return;
        if (model.SelectedConversationId is null) model.StartConversation();
        if (model.IsConversationStreaming(model.SelectedConversationId)) return;
        Composer.Value = "";
        Observe(model.SendAsync(text));
        RenderAll();
    }

    private void StopWaiting()
    {
        if (vm is { } model && model.SelectedConversationId is { } id && model.CanStopWaiting(id))
            model.StopWaiting(id);
    }

    private void FocusComposer()
    {
        if (FindDescendant<TextBox>(Composer) is { } box)
            box.Focus(FocusState.Programmatic);
    }

    // Approvals

    private void RenderApprovals(OuroCompanionViewModel model, DateTimeOffset now)
    {
        var approvals = model.Approvals;
        ApprovalsLoading.Visibility = Vis(approvals.Count == 0 && StillLoading(model));
        ApprovalsEmpty.Visibility = Vis(approvals.Count == 0 && model.LastRefreshedAt is not null);
        approvalViews.Show(
            approvals,
            ApprovalKey,
            approval => CreateApprovalView(approval, inConversation: false),
            (view, approval) => UpdateApprovalView(view, approval, inConversation: false, model, now));
    }

    private static string ApprovalKey(OuroApproval approval) => $"{approval.Id}|{approval.Digest}";

    /// <summary>
    /// One checkpoint: what Ouro asked to do and the digest it's bound to. The card is the review, so Approve and Deny
    /// decide it in one press.
    /// </summary>
    private ApprovalView CreateApprovalView(OuroApproval approval, bool inConversation)
    {
        var badges = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
        if (approval.Tool is { Length: > 0 } tool)
            badges.Children.Add(new OuroBadge { Text = tool, Tone = OuroTone.Warning, Variant = OuroVariant.Soft });
        if (!inConversation && approval.SessionId is { Length: > 0 } conversation)
            badges.Children.Add(new OuroBadge { Text = $"In {conversation}", Tone = OuroTone.Secondary, Variant = OuroVariant.Outline });
        var expires = new TextBlock { FontSize = 12, Opacity = 0.7, VerticalAlignment = VerticalAlignment.Center };
        badges.Children.Add(expires);

        var summary = new TextBlock { TextWrapping = TextWrapping.Wrap, IsTextSelectionEnabled = true };
        var digest = new TextBlock
        {
            Text = $"Digest {approval.Digest}",
            FontFamily = mono,
            FontSize = 12,
            Opacity = 0.75,
            IsTextSelectionEnabled = true,
            TextWrapping = TextWrapping.Wrap,
        };

        var approve = new OuroButton { Label = "Approve", Tone = OuroTone.Primary, Variant = OuroVariant.Solid, Size = OuroSize.Small };
        var deny = new OuroButton { Label = "Deny", Tone = OuroTone.Destructive, Variant = OuroVariant.Outline, Size = OuroSize.Small };
        var copy = new OuroButton { Label = "Copy digest", Tone = OuroTone.Secondary, Variant = OuroVariant.Plain, Size = OuroSize.Small };
        var select = new OuroButton { Label = "Select", Tone = OuroTone.Secondary, Variant = OuroVariant.Plain, Size = OuroSize.Small, Visibility = Visibility.Collapsed };
        var actions = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
        actions.Children.Add(approve);
        actions.Children.Add(deny);
        actions.Children.Add(copy);
        actions.Children.Add(select);

        var body = new StackPanel { Spacing = 10 };
        body.Children.Add(badges);
        body.Children.Add(summary);
        body.Children.Add(digest);
        body.Children.Add(actions);
        var card = new OuroCard { Title = approval.Title, Density = OuroDensity.Small, Content = body };
        AutomationProperties.SetName(card, $"Approval: {approval.Title}");

        var view = new ApprovalView
        {
            Card = card,
            Expires = expires,
            Summary = summary,
            Approve = approve,
            Deny = deny,
            Select = select,
            Selected = new OuroBadge { Text = "Selected", Tone = OuroTone.Primary, Variant = OuroVariant.Soft },
            Approval = approval,
        };
        approve.Click += (_, _) => Decide(view.Approval, "approve", view);
        deny.Click += (_, _) => Decide(view.Approval, "deny", view);
        copy.Click += (_, _) => Observe(CopyAsync(copy, view.Approval.Digest));
        select.Click += (_, _) =>
        {
            if (vm is not null) vm.SelectedApprovalId = view.Approval.Id;
        };
        return view;
    }

    private void UpdateApprovalView(ApprovalView view, OuroApproval approval, bool inConversation, OuroCompanionViewModel model, DateTimeOffset now)
    {
        view.Approval = approval;
        view.Card.Title = approval.Title;
        SetRichText(view.Summary, OuroCompanionText.ApprovalSummary(approval));
        view.Expires.Visibility = Vis(approval.ExpiresAt is not null);
        view.Expires.Text = approval.ExpiresAt is { } at ? $"Expires {OuroCompanionText.Relative(at, now)}" : "";

        var deciding = model.IsDeciding(approval.Id);
        view.Approve.IsBusy = deciding;
        view.Approve.IsEnabled = !deciding;
        view.Deny.IsEnabled = !deciding;

        var selected = !inConversation && model.SelectedApproval?.Id == approval.Id;
        var several = model.Approvals.Count > 1;
        view.Select.Visibility = Vis(!inConversation && several && !selected);
        view.Card.Action = selected && several ? view.Selected : null;
        ToolTipService.SetToolTip(view.Approve, selected ? "Approve (Ctrl+Enter)" : null);
        ToolTipService.SetToolTip(view.Deny, selected ? "Deny (Ctrl+Backspace)" : null);
    }

    private bool DecideSelected(string decision)
    {
        if (vm is not { } model || activePage != ApprovalsPage || dialogOpen) return false;
        if (model.SelectedApproval is not { } approval || model.IsDeciding(approval.Id)) return false;
        Decide(approval, decision, approvalViews.TryGet(ApprovalKey(approval)));
        return true;
    }

    private void Decide(OuroApproval approval, string decision, ApprovalView? view)
    {
        if (vm is not { } model || model.IsDeciding(approval.Id)) return;
        var hadFocus = view is not null && HasFocusWithin(view.Card);
        model.SelectedApprovalId = approval.Id;
        Observe(DecideAsync(model, approval, decision, hadFocus));
    }

    private async Task DecideAsync(OuroCompanionViewModel model, OuroApproval approval, string decision, bool hadFocus)
    {
        await model.DecideAsync(approval, decision);
        RenderAll();
        // The decided card is gone; keep a keyboard user's place by moving to the next approval.
        if (hadFocus && activePage == ApprovalsPage && model.SelectedApproval is { } next &&
            approvalViews.TryGet(ApprovalKey(next)) is { } nextView)
        {
            nextView.Approve.Focus(FocusState.Keyboard);
        }
    }

    private static void EnsureCheckpointDigest(OuroCompanionViewModel model, JsonObject input)
    {
        var id = input["approvalId"]?.GetValue<string>();
        var digest = input["digest"]?.GetValue<string>();
        if (string.IsNullOrWhiteSpace(id) || string.IsNullOrWhiteSpace(digest))
            throw new InvalidOperationException("This approval is missing the approval or the digest it was shown with. Refresh and try again.");
        var approval = model.Approvals.FirstOrDefault(item => item.Id == id)
            ?? throw new InvalidOperationException("Ouro is no longer waiting on this approval. Refresh to see the ones it is waiting on.");
        OuroActionGuard.EnsureDigest(approval, digest);
    }

    // Senses

    private void RenderSenses(OuroCompanionViewModel model, DateTimeOffset now)
    {
        var senses = model.Senses;
        SensesLoading.Visibility = Vis(senses.Count == 0 && StillLoading(model));
        SensesEmpty.Visibility = Vis(senses.Count == 0 && model.LastRefreshedAt is not null);
        senseViews.Show(senses, sense => sense.Id, CreateSenseView, (view, sense) => UpdateSenseView(view, sense, model.IMessageHealth, now));
    }

    private SenseView CreateSenseView(OuroSense sense)
    {
        var condition = new OuroBadge { Variant = OuroVariant.Soft };
        var webhooks = new OuroBadge { Tone = OuroTone.Warning, Variant = OuroVariant.Soft, Visibility = Visibility.Collapsed };
        var badges = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6 };
        badges.Children.Add(webhooks);
        badges.Children.Add(condition);
        var detail = new TextBlock { TextWrapping = TextWrapping.Wrap, IsTextSelectionEnabled = true, Opacity = 0.8 };
        var imessage = new StackPanel { Spacing = 4, Visibility = Visibility.Collapsed };
        var pause = new OuroSwitch();
        var body = new StackPanel { Spacing = 10 };
        body.Children.Add(detail);
        body.Children.Add(imessage);
        body.Children.Add(pause);
        var view = new SenseView
        {
            Card = new OuroCard { Density = OuroDensity.Small, Action = badges, Content = body },
            Condition = condition,
            Webhooks = webhooks,
            Detail = detail,
            IMessage = imessage,
            Pause = pause,
            Sense = sense,
        };
        pause.Checked += (_, _) => TogglePause(view, paused: true);
        pause.Unchecked += (_, _) => TogglePause(view, paused: false);
        return view;
    }

    private void UpdateSenseView(SenseView view, OuroSense sense, OuroIMessageHealth? imessageHealth, DateTimeOffset now)
    {
        view.Sense = sense;
        view.Card.Title = sense.Name;
        view.Card.Description = sense.Name == sense.Id ? "" : sense.Id;
        var condition = sense.Condition;
        var imessage = OuroCompanionViewModel.IMessageSenseIds.Contains(sense.Id.ToLowerInvariant()) ? imessageHealth : null;
        view.Condition.Text = condition.Label;
        view.Condition.Tone = SenseTone(condition, imessage);
        AutomationProperties.SetName(view.Condition, $"{sense.Name}: {condition.Label}");

        var rejected = imessage?.RejectedWebhooks ?? 0;
        var rejectedText = $"{OuroCompanionText.Count(rejected, "webhook")} rejected";
        view.Webhooks.Visibility = Vis(rejected > 0);
        view.Webhooks.Text = rejectedText;
        AutomationProperties.SetName(view.Webhooks, $"{sense.Name}: {rejectedText}");

        var detail = sense.ConditionDetail;
        view.Detail.Visibility = Vis(detail is not null);
        SetRichText(view.Detail, detail ?? "");

        var lines = imessage is null ? Array.Empty<string>() : OuroCompanionText.IMessageLines(imessage, now);
        view.IMessage.Visibility = Vis(lines.Count > 0);
        if (Changed(view.IMessage, string.Join("\n", lines)))
        {
            view.IMessage.Children.Clear();
            // With rejected webhooks, the last line says what to do about them.
            var advice = rejected > 0 ? lines.Count - 1 : -1;
            for (var index = 0; index < lines.Count; index++)
            {
                view.IMessage.Children.Add(new TextBlock
                {
                    Text = lines[index],
                    TextWrapping = TextWrapping.Wrap,
                    IsTextSelectionEnabled = true,
                    FontSize = index == advice ? 12 : 14,
                    Opacity = index == advice ? 0.7 : 1,
                });
            }
        }

        view.Pause.Label = $"Pause {sense.Name}";
        view.Pause.Description = sense.Paused ? "Ouro isn't using this sense until you resume it." : "";
        // While the person's press is on its way, the switch shows their choice. It stays enabled, so keyboard focus stays on it.
        if (!view.Pending && view.Pause.IsOn != sense.Paused)
        {
            view.Restoring = true;
            try
            {
                view.Pause.IsOn = sense.Paused;
            }
            finally
            {
                view.Restoring = false;
            }
        }
    }

    private static OuroTone SenseTone(OuroSenseCondition condition, OuroIMessageHealth? imessage)
    {
        if (imessage is { Ok: false } && condition.Kind == OuroSenseConditionKind.Healthy) return OuroTone.Warning;
        return condition.Kind switch
        {
            OuroSenseConditionKind.Error => OuroTone.Destructive,
            OuroSenseConditionKind.Paused or OuroSenseConditionKind.NeedsSetup or OuroSenseConditionKind.NotConnected => OuroTone.Warning,
            OuroSenseConditionKind.Healthy => OuroTone.Success,
            _ => OuroTone.Secondary,
        };
    }

    private void TogglePause(SenseView view, bool paused)
    {
        if (view.Restoring || view.Pending || vm is not { } model || view.Sense.Paused == paused) return;
        view.Pending = true;
        Observe(SetPausedAsync(model, view, paused));
    }

    private async Task SetPausedAsync(OuroCompanionViewModel model, SenseView view, bool paused)
    {
        try
        {
            await model.SetSensePausedAsync(view.Sense, paused);
        }
        catch (Exception error) when (error is OuroDaemonException or HttpRequestException or InvalidOperationException or OperationCanceledException)
        {
            model.ReportError(error);
        }
        finally
        {
            view.Pending = false;
            // Drawing again puts the switch where Ouro has it, whether or not the change went through.
            RenderAll();
        }
    }

    // Continuity

    private void RenderContinuity(OuroCompanionViewModel model)
    {
        // Counts appear only once Ouro has answered, so a zero is a real zero.
        var loaded = model.LastRefreshedAt is not null;
        ContinuityLoading.Visibility = Vis(StillLoading(model));
        foreach (var badge in new OuroBadge[] { ObligationsCountBadge, HabitsCountBadge, ScheduledCountBadge, EpisodesCountBadge })
            badge.Visibility = Vis(loaded);
        ObligationsCountBadge.Text = $"Obligations {CountOrUnknown(model.ObligationsCount)}";
        HabitsCountBadge.Text = $"Habits {CountOrUnknown(model.HabitsCount)}";
        ScheduledCountBadge.Text = $"Scheduled {CountOrUnknown(model.ScheduledTasksCount)}";
        EpisodesCountBadge.Text = $"Episodes {CountOrUnknown(model.EpisodesCount)}";

        var tab = ContinuityTabs.Value;
        ContinuityTabs.Visibility = Vis(loaded);
        ObligationsTabPanel.Visibility = Vis(loaded && tab == "obligations");
        HabitsTabPanel.Visibility = Vis(loaded && tab == "habits");
        CaresTabPanel.Visibility = Vis(loaded && tab == "cares");
        if (!loaded) return;

        var obligations = model.Obligations;
        ObligationsEmpty.Visibility = Vis(model.ObligationsCount == 0);
        ObligationsTable.Visibility = Vis(model.ObligationsCount is not 0);
        var empty = obligations.Count == 0 ? Unlisted(model.ObligationsCount, "obligation") : "No obligations";
        if (ObligationsTable.Empty != empty) ObligationsTable.Empty = empty;
        var rows = string.Join(";", obligations.Select(obligation => string.Join("|",
            SafeTable(obligation.Title),
            SafeTable(TitleCase(obligation.Lane ?? "outward")),
            SafeTable(TitleCase(obligation.Status ?? "open")),
            obligation.DueAt is { } due ? due.ToLocalTime().ToString("d", CultureInfo.CurrentCulture) : "No due date")));
        if (Changed(ObligationsTable, rows)) ObligationsTable.Rows = rows;

        RenderContinuityGroup(HabitsGroup, HabitsNote, model.Habits, model.HabitsCount, "habit");
        RenderContinuityGroup(ScheduledTasksGroup, ScheduledNote, model.ScheduledTasks, model.ScheduledTasksCount, "scheduled task");
        var caresNote = model.CaresPage is { } page ? page.Note : "This page didn't load. Refresh to try again.";
        CaresNote.Text = caresNote ?? "";
        CaresNote.Visibility = Vis(caresNote is not null);
        var cares = caresNote is null ? OuroMarkdownFormatter.ToReadableText(model.CaresPage?.Text) : "";
        // Setting the same text again would drop the person's selection.
        if (CaresText.Text != cares) CaresText.Text = cares;
        CaresText.Visibility = Vis(caresNote is null);
        RenderContinuityGroup(EpisodesGroup, EpisodesNote, model.Episodes, model.EpisodesCount, "episode");
    }

    private void RenderContinuityGroup(OuroItemGroup group, TextBlock note, IReadOnlyList<OuroContinuityItem> items, int? total, string singular)
    {
        // Ouro has records it doesn't list, or couldn't count them: say so, rather than show an empty list.
        var unlisted = items.Count == 0 && total is not 0;
        note.Visibility = Vis(unlisted);
        note.Text = unlisted ? Unlisted(total, singular) : "";
        group.Visibility = Vis(!unlisted);
        if (!Changed(group, string.Join("\n", items.Select(item => $"{item.Id}|{item.Title}|{ContinuityDescription(item)}")))) return;
        group.Items = items.Select(item => (FrameworkElement)new OuroItem
        {
            Title = item.Title,
            Description = ContinuityDescription(item),
            Density = OuroDensity.Small,
        }).ToArray();
    }

    private static string CountOrUnknown(int? count) => count?.ToString(CultureInfo.CurrentCulture) ?? "unknown";

    private static string Unlisted(int? total, string singular) => total is { } count
        ? $"Ouro has {OuroCompanionText.Count(count, singular)} recorded. This version of Ouro doesn't list them over its API yet."
        : $"Ouro couldn't read its {singular}s. Refresh to try again.";

    private static string ContinuityDescription(OuroContinuityItem item)
    {
        var parts = new List<string>();
        if (item.Schedule is { Length: > 0 } schedule) parts.Add(schedule);
        if (item.Status is { Length: > 0 } status) parts.Add(TitleCase(status));
        if (item.LastRun is { Length: > 0 } last)
        {
            parts.Add(DateTimeOffset.TryParse(last, CultureInfo.InvariantCulture, DateTimeStyles.AssumeUniversal, out var ran)
                ? $"Last ran {ran.ToLocalTime().ToString("g", CultureInfo.CurrentCulture)}"
                : $"Last ran {last}");
        }
        if (item.DueAt is { } due) parts.Add($"Due {due.ToLocalTime().ToString("g", CultureInfo.CurrentCulture)}");
        if (item.Summary is { Length: > 0 } summary) parts.Add(OneLine(summary));
        return Plain(string.Join(" · ", parts));
    }

    // Search

    private void RenderSearch(OuroCompanionViewModel model)
    {
        var query = model.SearchQuery;
        var matches = model.SearchMatches;
        SearchErrorCard.Visibility = Vis(model.SearchError is not null);
        if (model.SearchError is not { } error) shown.Remove(SearchErrorText);
        else if (SetRichText(SearchErrorText, error)) Announce(SearchErrorText);
        SearchingRow.Visibility = Vis(model.IsSearching);
        SearchingText.Text = $"Searching for “{query}”…";

        var settled = !model.IsSearching && model.SearchError is null;
        SearchEmpty.Visibility = Vis(settled && (query.Length == 0 || matches.Count == 0));
        if (query.Length == 0)
        {
            SearchEmptyTitle.Text = "Search what Ouro remembers";
            SearchEmptyText.Text = "Type a word or phrase to search the diary, notes, obligations and episodes.";
        }
        else
        {
            SearchEmptyTitle.Text = $"No matches for “{query}”";
            SearchEmptyText.Text = "Try a shorter phrase or a different word.";
        }

        var showSummary = settled && query.Length > 0 && matches.Count > 0;
        SearchSummaryText.Visibility = Vis(showSummary);
        var summary = OuroCompanionText.SearchSummary(matches.Count, model.SearchTruncated);
        if (showSummary && Changed(SearchSummaryText, query + "\n" + summary))
        {
            SearchSummaryText.Text = summary;
            Announce(SearchSummaryText);
        }

        if (!Changed(SearchResults, query + "\n" + string.Join("\n", matches.Select(match => $"{match.Id}|{match.Line}|{match.Snippet}")))) return;
        SearchResults.Children.Clear();
        foreach (var match in matches)
            SearchResults.Children.Add(SearchResultCard(match));
    }

    private FrameworkElement SearchResultCard(OuroSearchMatch match)
    {
        var category = TitleCase(match.Category);
        var where = match.Line is { } line ? $"{match.Source}:{line}" : match.Source;
        var header = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
        header.Children.Add(new OuroBadge { Text = category, Tone = SearchCategoryTone(match.Category), Variant = OuroVariant.Soft });
        header.Children.Add(new TextBlock
        {
            Text = where,
            FontFamily = mono,
            FontSize = 12,
            Opacity = 0.7,
            IsTextSelectionEnabled = true,
            VerticalAlignment = VerticalAlignment.Center,
            TextTrimming = TextTrimming.CharacterEllipsis,
        });
        var body = new StackPanel { Spacing = 8 };
        body.Children.Add(header);
        body.Children.Add(new TextBlock
        {
            Text = OuroMarkdownFormatter.ToReadableText(match.Snippet),
            TextWrapping = TextWrapping.Wrap,
            IsTextSelectionEnabled = true,
        });
        var card = new OuroCard { Density = OuroDensity.Small, Content = body };
        AutomationProperties.SetName(card, $"{category} match in {where}");
        return card;
    }

    private static OuroTone SearchCategoryTone(string category) => category switch
    {
        "diary" or "cares" => OuroTone.Primary,
        "obligations" => OuroTone.Warning,
        "episodes" => OuroTone.Success,
        _ => OuroTone.Secondary,
    };

    // Import v1 history

    private void RenderImport(OuroCompanionViewModel model)
    {
        var bundle = model.BundlePath ?? "";
        BundleFacts.Visibility = Vis(bundle.Length > 0);
        if (Changed(BundleFacts, bundle))
            BundleFacts.Items = bundle.Length == 0 ? Array.Empty<OuroDescriptionItem>() : new OuroDescriptionItem[] { new("Bundle", bundle) };
        ImportButton.IsEnabled = !model.IsOffline && !importing;
        ImportFinishedCard.Visibility = Vis(model.MigrationSummary is not null);
        if (model.MigrationSummary is { } summary && Changed(ImportSummaryText, summary))
        {
            ImportSummaryText.Text = summary;
            Announce(ImportSummaryText);
        }
    }

    private void ConfirmImport()
    {
        if (vm is not { } model || dialogOpen || importing) return;
        var dialog = new OuroConfirmDialog
        {
            Title = "Import v1 history?",
            Description = "Ouro copies this agent's v1 records into its v2 store, in this bundle. Records it imported before aren't copied again or overwritten.",
            ConfirmLabel = "Import",
            Tone = OuroTone.Primary,
        };
        dialogOpen = true;
        dialog.Closed += (_, _) => dialogOpen = false;
        dialog.Confirmed += (_, _) => Observe(ImportAsync(model, dialog));
        OuroOverlay.Show(RootGrid, dialog);
    }

    private async Task ImportAsync(OuroCompanionViewModel model, OuroConfirmDialog dialog)
    {
        if (importing) return;
        dialog.IsBusy = true;
        importing = true;
        RenderAll();
        try
        {
            // Ouro imports in place. Its action still asks for a destination, so the companion names this bundle.
            await model.MigrateBundleAsync(model.BundlePath ?? model.AgentName ?? "this bundle", OuroCompanion.Core.OuroActor.Person);
            dialog.Close(OuroCloseReason.Button);
            if (session is { } current) Observe(model.RefreshAsync(current.Token));
        }
        catch (Exception error) when (error is OuroDaemonException or HttpRequestException or InvalidOperationException or OperationCanceledException)
        {
            dialog.Close(OuroCloseReason.Button);
            model.ReportError(error);
        }
        finally
        {
            importing = false;
            dialog.IsBusy = false;
            RenderAll();
        }
    }

    // Composed view

    private static string ComposedLabel(string value) =>
        ComposedViews.FirstOrDefault(view => view.Value == value).Label ?? "status";

    private async Task LoadComposedViewAsync()
    {
        if (vm is not { } model) return;
        var view = string.IsNullOrWhiteSpace(ComposedViewTabs.Value) ? "status" : ComposedViewTabs.Value;
        LoadComposedButton.IsBusy = true;
        try
        {
            var raw = await model.Client.GetComposedViewAsync(view);
            if (JsonNode.Parse(raw.GetRawText()) is not JsonObject json)
                throw new InvalidDataException("Ouro's composed view wasn't a JSON object. Ask Ouro to compose it again.");
            var result = Ouro.Actions.OuroComposedResult.From(json)
                ?? throw new InvalidDataException("Ouro's answer had no composed view in it (structuredContent.ouro). Ask Ouro to compose it again.");
            var problems = ComposedSurface.Show(CompanionComposedCatalog.Create(), result);
            if (problems.Count > 0)
                throw new InvalidDataException($"Ouro's composed view didn't pass Ouro HX's checks: {problems[0].Message}. Ask Ouro to compose it again.");
            ComposedSurface.Visibility = Visibility.Visible;
            ComposedEmpty.Visibility = Visibility.Collapsed;
        }
        catch (Exception error) when (error is OuroDaemonException or HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException or JsonException or OperationCanceledException)
        {
            model.ReportError(error);
        }
        finally
        {
            LoadComposedButton.IsBusy = false;
        }
    }

    // Helpers

    /// <summary>Runs <paramref name="task"/> to its end and puts any error it ends with in front of the person.</summary>
    private void Observe(Task task) => _ = ObserveAsync(task);

    private async Task ObserveAsync(Task task)
    {
        try
        {
            await task;
        }
        catch (OperationCanceledException)
        {
            // Cancelled on purpose: the window closed, or the person chose another agent.
        }
        catch (Exception error)
        {
            if (vm is { } model)
            {
                model.ReportError(error);
            }
            else
            {
                connectError = error.Message;
                RenderConnect();
            }
        }
    }

    /// <summary>Whether <paramref name="signature"/> differs from what <paramref name="target"/> last showed; remembers it if so.</summary>
    private bool Changed(object target, string signature)
    {
        if (shown.TryGetValue(target, out var last) && last == signature) return false;
        shown[target] = signature;
        return true;
    }

    private static Visibility Vis(bool visible) => visible ? Visibility.Visible : Visibility.Collapsed;

    private static string CountBadge(int count) => count > 0 ? count.ToString(CultureInfo.CurrentCulture) : "";

    private static string TitleCase(string value) =>
        CultureInfo.InvariantCulture.TextInfo.ToTitleCase(value.Replace('_', ' '));

    private static string BundleName(string bundle) =>
        Path.GetFileNameWithoutExtension(bundle.TrimEnd('\\', '/'));

    /// <summary>Text for a place that shows plain words only: <c>`code`</c> marks are dropped.</summary>
    private static string Plain(string text) => text.Replace("`", "", StringComparison.Ordinal);

    private static string OneLine(string? text) =>
        Plain(OuroMarkdownFormatter.ToReadableText(text)).ReplaceLineEndings(" ").Trim();

    private static string Truncate(string text, int length) =>
        text.Length <= length ? text : text[..length].TrimEnd() + "…";

    /// <summary>Today's times as "3:42 PM"; older ones with their date.</summary>
    private static string ShortTime(DateTimeOffset at)
    {
        var local = at.ToLocalTime();
        return local.Date == DateTime.Today
            ? local.ToString("t", CultureInfo.CurrentCulture)
            : local.ToString("g", CultureInfo.CurrentCulture);
    }

    /// <summary>Shows <paramref name="text"/>, with <c>`code`</c> spans in a monospaced font. Returns whether the text changed.</summary>
    private bool SetRichText(TextBlock target, string text)
    {
        if (!Changed(target, text)) return false;
        target.Inlines.Clear();
        var parts = text.Split('`');
        if (parts.Length % 2 == 0)
        {
            // An unmatched mark: show the words as they are.
            target.Inlines.Add(new Run { Text = text });
            return true;
        }
        for (var index = 0; index < parts.Length; index++)
        {
            if (parts[index].Length == 0) continue;
            var run = new Run { Text = parts[index] };
            if (index % 2 == 1) run.FontFamily = mono;
            target.Inlines.Add(run);
        }
        return true;
    }

    /// <summary>Has a screen reader read a live region's new text.</summary>
    private static void Announce(FrameworkElement element)
    {
        if (!AutomationPeer.ListenerExists(AutomationEvents.LiveRegionChanged)) return;
        FrameworkElementAutomationPeer.CreatePeerForElement(element)?.RaiseAutomationEvent(AutomationEvents.LiveRegionChanged);
    }

    /// <summary>Has a screen reader read <paramref name="text"/>, such as a reply that just arrived.</summary>
    private static void Notify(FrameworkElement element, string text)
    {
        FrameworkElementAutomationPeer.CreatePeerForElement(element)?.RaiseNotificationEvent(
            AutomationNotificationKind.ActionCompleted,
            AutomationNotificationProcessing.All,
            text,
            "OuroMessage");
    }

    private async Task CopyAsync(OuroButton button, string text)
    {
        if (button.Label == "Copied" || !CopyToClipboard(text)) return;
        var label = button.Label;
        button.Label = "Copied";
        await Task.Delay(TimeSpan.FromSeconds(2));
        button.Label = label;
    }

    private static bool CopyToClipboard(string text)
    {
        try
        {
            var package = new DataPackage();
            package.SetText(text);
            Clipboard.SetContent(package);
            return true;
        }
        catch (COMException)
        {
            // Another app has the clipboard open. The button doesn't say "Copied", so the person can press it again.
            return false;
        }
    }

    private static bool HasFocusWithin(UIElement container)
    {
        if (container.XamlRoot is null) return false;
        var focused = FocusManager.GetFocusedElement(container.XamlRoot) as DependencyObject;
        while (focused is not null)
        {
            if (ReferenceEquals(focused, container)) return true;
            focused = VisualTreeHelper.GetParent(focused);
        }
        return false;
    }

    private static T? FindDescendant<T>(DependencyObject root) where T : DependencyObject
    {
        var count = VisualTreeHelper.GetChildrenCount(root);
        for (var index = 0; index < count; index++)
        {
            var child = VisualTreeHelper.GetChild(root, index);
            if (child is T match) return match;
            if (FindDescendant<T>(child) is { } nested) return nested;
        }
        return null;
    }

    private static string SafeTable(string value) =>
        value.Replace("\r", " ", StringComparison.Ordinal)
            .Replace("\n", " ", StringComparison.Ordinal)
            .Replace("|", "¦", StringComparison.Ordinal)
            .Replace(";", ",", StringComparison.Ordinal);

    private sealed class ChooserEntry(OuroItem item, OuroButton button, OuroDiscoveredDaemon daemon)
    {
        public OuroItem Item { get; } = item;
        public OuroButton Button { get; } = button;
        public OuroDiscoveredDaemon Daemon { get; set; } = daemon;
    }

    private sealed class ApprovalView
    {
        public required OuroCard Card { get; init; }
        public required TextBlock Expires { get; init; }
        public required TextBlock Summary { get; init; }
        public required OuroButton Approve { get; init; }
        public required OuroButton Deny { get; init; }
        public required OuroButton Select { get; init; }
        public required OuroBadge Selected { get; init; }
        public required OuroApproval Approval { get; set; }
    }

    private sealed class SenseView
    {
        public required OuroCard Card { get; init; }
        public required OuroBadge Condition { get; init; }
        public required OuroBadge Webhooks { get; init; }
        public required TextBlock Detail { get; init; }
        public required StackPanel IMessage { get; init; }
        public required OuroSwitch Pause { get; init; }
        public required OuroSense Sense { get; set; }
        /// <summary>The window is putting the switch back where Ouro has it; that isn't the person's press.</summary>
        public bool Restoring { get; set; }
        /// <summary>The person's press is on its way to Ouro.</summary>
        public bool Pending { get; set; }
    }

    /// <summary>
    /// Shows one view per item in a panel, keyed so an item that stays keeps its view (and the person's focus in it),
    /// and the panel's children move only when the order changes.
    /// </summary>
    private sealed class KeyedViews<TView>(Panel host, Func<TView, UIElement> element) where TView : class
    {
        private readonly Dictionary<string, TView> views = new(StringComparer.Ordinal);

        public TView? TryGet(string key) => views.TryGetValue(key, out var view) ? view : null;

        public void Show<TItem>(IReadOnlyList<TItem> items, Func<TItem, string> key, Func<TItem, TView> create, Action<TView, TItem> update)
        {
            var wanted = new List<UIElement>(items.Count);
            var keep = new HashSet<string>(StringComparer.Ordinal);
            foreach (var item in items)
            {
                var id = key(item);
                if (!keep.Add(id)) continue;
                if (!views.TryGetValue(id, out var view))
                {
                    view = create(item);
                    views[id] = view;
                }
                update(view, item);
                wanted.Add(element(view));
            }
            foreach (var stale in views.Keys.Where(id => !keep.Contains(id)).ToArray())
                views.Remove(stale);

            var children = host.Children;
            if (children.Count == wanted.Count && !wanted.Where((child, index) => !ReferenceEquals(children[index], child)).Any())
                return;
            for (var index = children.Count - 1; index >= 0; index--)
            {
                if (!wanted.Contains(children[index])) children.RemoveAt(index);
            }
            for (var index = 0; index < wanted.Count; index++)
            {
                var current = children.IndexOf(wanted[index]);
                if (current == index) continue;
                if (current >= 0) children.RemoveAt(current);
                children.Insert(index, wanted[index]);
            }
        }

        public void Clear()
        {
            views.Clear();
            host.Children.Clear();
        }
    }
}
