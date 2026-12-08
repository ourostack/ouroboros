using System.Net.Http;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Ouro.Actions;
using Ouro.UI.Windows;
using OuroCompanion.Core;
using Windows.Security.Credentials;

namespace OuroCompanion.WinUI;

public sealed partial class MainWindow : Window
{
    private readonly HttpClient http = new();
    private OuroCompanionViewModel? viewModel;
    private OuroDaemonClient? client;
    private OuroActionRuntime? actionRuntime;
    private string? pendingApprovalId;
    private string? pendingDigest;
    private string pendingDecision = "approve";

    public MainWindow()
    {
        InitializeComponent();
        Title = "Ouro companion";
        ConfigureNavigation();
        ConnectButton.Click += async (_, _) => await ConnectAsync(TokenInput.Password);
        ConversationFilter.TextChanged += (_, _) => ApplyConversationFilter();
        ConversationList.Selected += (_, id) => SelectConversation(id);
        Composer.Send += async (_, text) => await ConfirmMessageAsync(text);
        MigrateButton.Click += (_, _) => ShowMigrationConfirmation();
        LoadComposedButton.Click += async (_, _) => await LoadComposedViewAsync();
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
            BundleSection.StartBringIntoView();
            MigrationDestination.Focus(Microsoft.UI.Xaml.FocusState.Programmatic);
        };
        ConversationTabs.Items = [new OuroTabItem("All", "all"), new OuroTabItem("Unread", "unread")];
        ConversationTabs.Value = "all";
        ConversationTabs.Changed += (_, _) => ApplyConversationFilter();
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
        Navigation.Sections =
        [
            new OuroSidebarSection("Your work",
            [
                new OuroSidebarItem("Conversations", "Comment"),
                new OuroSidebarItem("Obligations", "List"),
                new OuroSidebarItem("Senses", "Network"),
                new OuroSidebarItem("Approvals", "Permissions"),
                new OuroSidebarItem("Bundle migration", "Move"),
                new OuroSidebarItem("Composed view", "View"),
            ]),
        ];
        Navigation.Pressed += (_, label) =>
        {
            Navigation.Current = label;
            var target = label switch
            {
                "Conversations" => ConversationSection,
                "Obligations" => ObligationsSection,
                "Senses" => SensesSection,
                "Approvals" => ApprovalsSection,
                "Bundle migration" => BundleSection,
                "Composed view" => ComposedSection,
                _ => ConversationSection,
            };
            target.StartBringIntoView();
        };
    }

    private async Task ConnectAsync(string token)
    {
        try
        {
            client = new OuroDaemonClient(http, new Uri("http://127.0.0.1:4318"), token);
            actionRuntime = CompanionActions.CreateRuntime(client);
            viewModel = new OuroCompanionViewModel(client);
            await RefreshAsync();
            if (!string.IsNullOrEmpty(viewModel.Error))
                throw new HttpRequestException(viewModel.Error);
            SaveToken(token);
            CredentialPanel.Visibility = Visibility.Collapsed;
        }
        catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException or UriFormatException or COMException)
        {
            ErrorText.Text = $"Could not connect to Ouro. {error.Message}";
            ErrorText.Visibility = Visibility.Visible;
            CredentialPanel.Visibility = Visibility.Visible;
        }
    }

    private async Task RefreshAsync()
    {
        if (viewModel is null) return;
        try
        {
            await viewModel.RefreshAsync();
            DaemonStatus.Text = viewModel.Health?.Status ?? "Unknown";
            ErrorText.Text = viewModel.Error ?? "";
            ErrorText.Visibility = string.IsNullOrEmpty(viewModel.Error) ? Visibility.Collapsed : Visibility.Visible;
            RenderSenses();
            RenderApprovals();
            RenderObligations();
            ApplyConversationFilter();
        }
        catch (Exception error) when (error is HttpRequestException or InvalidDataException or OperationCanceledException)
        {
            ErrorText.Text = $"Ouro refresh failed. {error.Message}";
            ErrorText.Visibility = Visibility.Visible;
        }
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
        ConversationList.SelectedId = viewModel.Conversations.FirstOrDefault(item => item.Id == ConversationList.SelectedId)?.Id
            ?? viewModel.Conversations.FirstOrDefault()?.Id
            ?? "";
        SelectConversation(ConversationList.SelectedId);
    }

    private void SelectConversation(string id)
    {
        if (viewModel is null) return;
        viewModel.SelectedConversationId = id;
        var conversation = viewModel.Conversations.FirstOrDefault(item => item.Id == id);
        if (conversation is null)
        {
            MessageList.Label = "Conversation messages";
            MessageList.Messages = "";
            Composer.Label = "Message";
            return;
        }
        MessageList.Label = $"Conversation with {conversation.Title}";
        MessageList.Messages = string.Join('\n', (conversation.Messages ?? [])
            .Select(message => $"{Safe(message.Id)}: {Safe(message.Role)} | {message.CreatedAt?.ToLocalTime().ToString("g") ?? ""} | {Safe(message.Text)} | {message.Role == "person"}"));
        Composer.Label = $"Message {conversation.Title}";
    }

    private async Task ConfirmMessageAsync(string text)
    {
        if (viewModel is null || string.IsNullOrWhiteSpace(viewModel.SelectedConversationId)) return;
        var conversation = viewModel.Conversations.First(item => item.Id == viewModel.SelectedConversationId);
        var dialog = new OuroConfirmDialog
        {
            Title = "Send message?",
            Description = $"Send this to {conversation.Title}: {text}",
            ConfirmLabel = "Send",
            PanelContent = new TextBlock { Text = text, TextWrapping = TextWrapping.Wrap },
        };
        dialog.Confirmed += async (_, _) =>
        {
            dialog.IsBusy = true;
            try
            {
                await viewModel.SendMessageAsync(conversation.Id, text, confirmed: true);
                Composer.Value = "";
                await RefreshAsync();
                dialog.Close(OuroCloseReason.Button);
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
        foreach (var sense in viewModel?.Senses ?? [])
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
            SenseControls.Children.Add(toggle);
        }
    }

    private async Task SetSensePausedAsync(OuroSense sense, bool paused, OuroSwitch toggle, Action beginRestore, Action endRestore)
    {
        if (viewModel is null) return;
        try { await viewModel.SetSensePausedAsync(sense, paused); }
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
        foreach (var approval in viewModel?.Approvals ?? [])
        {
            var row = new StackPanel { Spacing = 6 };
            row.Children.Add(new TextBlock { Text = approval.Title, FontWeight = Microsoft.UI.Text.FontWeights.SemiBold });
            row.Children.Add(new TextBlock { Text = approval.Summary ?? "Review the checkpoint before deciding.", TextWrapping = TextWrapping.Wrap });
            row.Children.Add(new TextBlock { Text = $"Digest: {approval.Digest}", TextWrapping = TextWrapping.Wrap });
            var actions = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
            var approve = new Button { Content = "Approve" };
            var deny = new Button { Content = "Deny" };
            approve.Click += (_, _) => ShowApprovalConfirmation(approval, "approve");
            deny.Click += (_, _) => ShowApprovalConfirmation(approval, "deny");
            actions.Children.Add(approve);
            actions.Children.Add(deny);
            row.Children.Add(actions);
            ApprovalControls.Children.Add(row);
        }
        if (ApprovalControls.Children.Count == 0)
            ApprovalControls.Children.Add(new TextBlock { Text = "No checkpoints need review." });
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
        dialog.Confirmed += async (_, _) =>
        {
            if (viewModel is null || pendingDigest is null) return;
            try
            {
                var current = viewModel.Approvals.FirstOrDefault(item => item.Id == pendingApprovalId);
                if (current is null) throw new InvalidOperationException("Checkpoint is no longer pending. Refresh approvals and review the current list.");
                await viewModel.DecideApprovalAsync(current, pendingDigest, pendingDecision, confirmed: true);
                dialog.Close(OuroCloseReason.Button);
                RenderApprovals();
            }
            catch (Exception error) when (error is HttpRequestException or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                ShowError(error);
            }
        };
        OuroOverlay.Show(RootGrid, dialog);
    }

    private void RenderObligations()
    {
        ObligationsTable.Rows = string.Join(';', (viewModel?.Obligations ?? [])
            .Select(item => $"{Safe(item.Title)} | {Safe(item.Status ?? "Open")} | {item.DueAt?.ToLocalTime().ToString("d") ?? "No due date"}"));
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
        dialog.Confirmed += async (_, _) =>
        {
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
        };
        OuroOverlay.Show(RootGrid, dialog);
    }

    private async Task LoadComposedViewAsync()
    {
        if (client is null) return;
        try
        {
            var view = await client.GetComposedViewAsync("overview");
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

    private static string Safe(string value) =>
        value.Replace("\r", " ").Replace("\n", " ").Replace("|", "¦").Replace(";", ",");
}
