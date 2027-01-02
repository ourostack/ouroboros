using System.Net;
using System.Text;
using System.Text.Json;
using OuroCompanion.Core;
using Xunit;

namespace OuroCompanion.Core.Tests;

public sealed class ClientAndStateTests
{
    private const string StoppedWaiting =
        "Stopped waiting for this reply. Ouro can't cancel a turn once it starts, so if it finishes, its reply appears here.";

    // Contract

    [Fact]
    public async Task Health_decodes_the_live_shape_and_uses_bearer_auth()
    {
        var ouro = new FakeOuro();
        var client = CreateClient(ouro, token: "test-token");

        var health = await client.GetHealthAsync();

        Assert.Equal("ok", health.Status);
        Assert.Equal("companion", health.Agent);
        Assert.Equal("2.0.0", health.Engine!.Version);
        Assert.Equal(3_600_000, health.UptimeMs);
        Assert.False(health.Paused);
        var request = Assert.Single(ouro.Requests);
        Assert.Equal("/v1/health", request.Path);
        Assert.Equal("Bearer test-token", request.Authorization);
    }

    [Theory]
    [InlineData("http://example.com:4318")]
    [InlineData("http://10.0.0.5:4318")]
    [InlineData("https://127.0.0.1:4318")]
    [InlineData("http://127.0.0.1:4318/v1")]
    [InlineData("http://127.0.0.1")]
    [InlineData("http://me@127.0.0.1:4318")]
    public void Client_refuses_anything_but_this_pcs_loopback(string address)
    {
        using var http = new HttpClient();
        var error = Assert.Throws<ArgumentException>(() => new OuroDaemonClient(http, new Uri(address), "token"));
        Assert.StartsWith("Use Ouro's loopback address", error.Message);
    }

    [Fact]
    public void Client_needs_a_token_and_accepts_every_loopback_spelling()
    {
        using var http = new HttpClient();
        Assert.Throws<ArgumentException>(() => new OuroDaemonClient(http, new Uri("http://127.0.0.1:4318"), " "));
        Assert.Equal("localhost:50123", new OuroDaemonClient(http, new Uri("http://localhost:50123"), "token").Address);
        Assert.Equal("[::1]:50123", new OuroDaemonClient(http, new Uri("http://[::1]:50123"), "token").Address);
    }

    [Fact]
    public async Task Send_message_posts_text_with_inbound_key_and_reads_the_turn_report()
    {
        var ouro = new FakeOuro(handle: (request, _, _) => Respond(request, "/v1/conversations/chat%2Fone/messages",
            """{"status":"completed","text":"Hello back","session":"chat/one","role":"assistant"}"""));
        var client = CreateClient(ouro);

        var result = await client.SendMessageAsync("chat/one", "Hello", "companion:k1");

        Assert.Equal("completed", result.Status);
        Assert.Equal("Hello back", result.ReplyText);
        Assert.Null(result.Notice);
        var request = Assert.Single(ouro.Requests);
        Assert.Equal(HttpMethod.Post, request.Method);
        Assert.Equal("/v1/conversations/chat%2Fone/messages", request.Path);
        var body = JsonBody(request);
        Assert.Equal("Hello", body.GetProperty("text").GetString());
        Assert.Equal("companion:k1", body.GetProperty("inbound_key").GetString());
    }

    [Fact]
    public async Task Approval_posts_the_decision_with_the_reviewed_digest_and_reads_the_resumed_turn()
    {
        var ouro = new FakeOuro(new() { ["/v1/approvals/a1/decide"] = """{"status":"completed","text":"Sent."}""" });

        var result = await CreateClient(ouro).DecideApprovalAsync("a1", new OuroApprovalDecision("approve", "d1"));

        Assert.Equal("Sent.", result.ReplyText);
        var request = Assert.Single(ouro.Requests);
        Assert.Equal("/v1/approvals/a1/decide", request.Path);
        Assert.Equal("""{"decision":"approve","digest":"d1"}""", request.Body);
    }

    [Fact]
    public void Turn_statuses_become_plain_notices()
    {
        Assert.Null(new OuroTurnResult("completed", "Hi").Notice);

        var broken = OuroTurnResult.Parse(Json("""{"status":"loop_broken","text":"the same tool call repeated 3 times"}"""));
        Assert.Equal("", broken.ReplyText);
        Assert.Equal("Ouro stopped this turn: the same tool call repeated 3 times", broken.Notice);

        var waiting = OuroTurnResult.Parse(Json("""
            {"status":"awaiting_approval","text":"","inbound_key":"k2",
             "approval":{"checkpoint_id":"cp-1","digest":"d1","tool":"send_mail","expires_at_ms":1900000000000}}
            """));
        Assert.Equal("k2", waiting.Id);
        Assert.Equal("cp-1", waiting.Checkpoint!.CheckpointId);
        Assert.Equal("send_mail", waiting.Checkpoint.Tool);
        Assert.Equal("Ouro is waiting for your approval before it continues.", waiting.Notice);
        Assert.Equal("Ouro stopped this turn because it reached its budget.", new OuroTurnResult("budget_exceeded", "").Notice);
    }

    [Fact]
    public async Task Error_envelopes_become_ouros_own_sentence()
    {
        async Task<OuroDaemonException> Described(HttpStatusCode status, string body, string mediaType = "application/json")
        {
            var ouro = new FakeOuro(handle: (_, _, _) => Task.FromResult<HttpResponseMessage?>(new HttpResponseMessage(status)
            {
                Content = new StringContent(body, Encoding.UTF8, mediaType),
            }));
            return await Assert.ThrowsAsync<OuroDaemonException>(() => CreateClient(ouro).GetStatusAsync());
        }

        var unauthorized = await Described(HttpStatusCode.Unauthorized, """{"ok":false,"error":{"code":"unauthorized","message":"missing or invalid bearer token"}}""");
        Assert.Contains("new token each time it starts", unauthorized.Message);
        Assert.True(unauthorized.SuggestsRediscovery);

        var paused = await Described(HttpStatusCode.Conflict, """{"ok":false,"error":{"code":"sense_paused","message":"sense `imessage` is paused"}}""");
        Assert.Equal("Sense `imessage` is paused.", paused.Message);
        Assert.False(paused.SuggestsRediscovery);
        Assert.Equal("sense_paused", paused.Code);
        Assert.Equal(409, paused.StatusCode);

        // Ouro's message already names its fix, so it isn't repeated.
        var credential = await Described(HttpStatusCode.BadRequest, """{"ok":false,"error":{"code":"credential_required","message":"provider `anthropic` needs a credential; run `ouro-v2 auth --provider anthropic`"}}""");
        Assert.Equal("Provider `anthropic` needs a credential; run `ouro-v2 auth --provider anthropic`.", credential.Message);

        var notReady = await Described(HttpStatusCode.Conflict, """{"ok":false,"error":{"code":"bundle_not_ready","message":"bundle has 2 blocking problem(s); run `ouro-v2 doctor`"}}""");
        Assert.Equal("Bundle has 2 blocking problem(s); run `ouro-v2 doctor`. The Overview lists each problem and its fix.", notReady.Message);

        var missing = await Described(HttpStatusCode.NotFound, """{"ok":false,"error":{"code":"not_found","message":"no route for GET /v1/bundle"}}""");
        Assert.StartsWith("This version of Ouro doesn't offer that.", missing.Message);

        var noSenses = await Described(HttpStatusCode.ServiceUnavailable, """{"ok":false,"error":{"code":"sense_host_unavailable","message":"no sense host is active on this daemon"}}""");
        Assert.Equal("Ouro has no senses connected right now, so it can't send through one.", noSenses.Message);

        Assert.Equal("Bad Gateway.", (await Described(HttpStatusCode.BadGateway, "<html>bad gateway</html>", "text/html")).Message);
        Assert.Equal("Proxy said no.", (await Described(HttpStatusCode.Forbidden, "proxy said no", "text/plain")).Message);
    }

    [Fact]
    public async Task Waits_that_run_out_and_refused_connections_say_what_happened()
    {
        var slow = CreateClient(new FakeOuro(handle: (_, _, _) => throw new TaskCanceledException("The request timed out.", new TimeoutException())));
        var timedOut = await Assert.ThrowsAsync<OuroDaemonException>(() => slow.GetStatusAsync());
        Assert.Equal(OuroDaemonErrorKind.TimedOut, timedOut.Kind);
        Assert.Equal("Ouro at 127.0.0.1:4318 didn't answer in time. It may still be working on this, and anything it finishes appears here.", timedOut.Message);
        Assert.False(timedOut.SuggestsRediscovery);

        var gone = CreateClient(new FakeOuro(handle: (_, _, _) => throw new HttpRequestException("Connection refused")));
        var unreachable = await Assert.ThrowsAsync<OuroDaemonException>(() => gone.GetStatusAsync());
        Assert.Equal(OuroDaemonErrorKind.Unreachable, unreachable.Kind);
        Assert.Equal("Ouro isn't answering at 127.0.0.1:4318. Start it with `ouro-v2 up`; the companion reconnects when it's back.", unreachable.Message);
        Assert.True(unreachable.SuggestsRediscovery);

        // The person's own cancel is theirs, not a timeout.
        using var cancelled = new CancellationTokenSource();
        cancelled.Cancel();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => gone.GetStatusAsync(cancelled.Token));

        Assert.Equal(TimeSpan.FromSeconds(30), OuroDaemonClient.ReadTimeout);
        Assert.Equal(TimeSpan.FromMinutes(5), OuroDaemonClient.TurnTimeout);
    }

    [Fact]
    public async Task An_answer_in_the_wrong_shape_says_so_instead_of_crashing()
    {
        var client = CreateClient(new FakeOuro(new() { ["/v1/status"] = """{"message":"no status"}""", ["/v1/approvals"] = """{"approvals":[{"id":"a1","title":"No digest"}]}""" }));

        var status = await Assert.ThrowsAsync<OuroDaemonException>(() => client.GetStatusAsync());
        Assert.Equal(OuroDaemonErrorKind.InvalidResponse, status.Kind);
        Assert.Equal("Ouro's answer for v1/status wasn't in the shape the companion expects. Update Ouro and the companion together.", status.Message);
        var approvals = await Assert.ThrowsAsync<OuroDaemonException>(() => client.GetApprovalsAsync());
        Assert.Equal(OuroDaemonErrorKind.InvalidResponse, approvals.Kind);
    }

    [Fact]
    public void Composed_result_reads_ouro_tree_and_rejects_unknown_action()
    {
        var valid = Json("""{"structuredContent":{"ouro":{"version":"1.0","catalogId":"ouro-companion","tree":{"id":"root","component":"Text","props":{"text":"Hello"},"children":[{"id":"button","component":"ActionButton","props":{"action":"get_status"},"children":[]}]}}}}""");
        var invalid = Json("""{"structuredContent":{"ouro":{"version":"1.0","catalogId":"ouro-companion","tree":{"id":"root","component":"ActionButton","props":{"action":"unlisted"},"children":[]}}}}""");

        Assert.Equal("ouro-companion", new OuroComposedResult(valid).ReadOuroSurface()!.CatalogId);
        Assert.Throws<InvalidDataException>(() => new OuroComposedResult(invalid).ReadOuroSurface());
    }

    [Fact]
    public void Consent_guard_requires_human_confirmation_and_person_only_initiation()
    {
        var consequential = OuroActions.All["decide_checkpoint"];
        var personOnly = OuroActions.All["migrate_bundle"];

        Assert.Throws<InvalidOperationException>(() => OuroActionGuard.EnsureAllowed(consequential, OuroActor.Person));
        OuroActionGuard.EnsureAllowed(consequential, OuroActor.Person, confirmed: true);
        var agent = Assert.Throws<InvalidOperationException>(() => OuroActionGuard.EnsureAllowed(personOnly, OuroActor.Agent));
        Assert.Contains("choose Import v1 history", agent.Message);
        OuroActionGuard.EnsureAllowed(personOnly, OuroActor.Person);
    }

    [Fact]
    public void Composed_actions_cannot_bypass_consequential_or_person_only_flows()
    {
        Assert.Throws<InvalidOperationException>(() =>
            OuroActionGuard.EnsureComposedActionAllowed(OuroActions.All["send_message"], confirmed: false));
        OuroActionGuard.EnsureComposedActionAllowed(OuroActions.All["send_message"], confirmed: true);
        Assert.Throws<InvalidOperationException>(() =>
            OuroActionGuard.EnsureComposedActionAllowed(OuroActions.All["migrate_bundle"], confirmed: true));
        OuroActionGuard.EnsureComposedActionAllowed(OuroActions.All["set_sense_paused"], confirmed: false);
    }

    // Finding Ouro

    [Fact]
    public void Discovery_finds_running_ouro_from_bundle_state_and_skips_stale_ones()
    {
        using var root = new TemporaryDirectory();
        void Bundle(string name, string? descriptor)
        {
            var state = Directory.CreateDirectory(Path.Combine(root.Path, name, "state")).FullName;
            if (descriptor is not null) File.WriteAllText(Path.Combine(state, "daemon.json"), descriptor);
        }
        Bundle("alpha.ouro", """{"pid":101,"addr":"127.0.0.1:50001","token":"t-alpha","agent":"alpha","started_at_ms":2000}""");
        Bundle("beta.ouro", """{"pid":102,"addr":"127.0.0.1:50002","token":"t-beta","agent":"beta","started_at_ms":3000,"sense_socket":"/tmp/beta.sock"}""");
        Bundle("crashed.ouro", """{"pid":999,"addr":"127.0.0.1:50003","token":"t","agent":"crashed","started_at_ms":4000}""");
        Bundle("remote.ouro", """{"pid":103,"addr":"10.0.0.5:50004","token":"t","agent":"remote","started_at_ms":5000}""");
        Bundle("tokenless.ouro", """{"pid":104,"addr":"127.0.0.1:50005","token":" ","agent":"tokenless","started_at_ms":6000}""");
        Bundle("garbled.ouro", "{not json");
        Bundle("idle.ouro", null);
        Bundle("not-a-bundle", """{"pid":101,"addr":"127.0.0.1:50006","token":"t","agent":"x","started_at_ms":7000}""");
        bool Alive(int pid) => pid is 101 or 102 or 103 or 104;

        var found = OuroDaemonDiscovery.Discover(root.Path, Alive);

        // Most recently started first; crashed, remote, tokenless and garbled are skipped.
        Assert.Equal(["beta", "alpha"], found.Select(daemon => daemon.Agent));
        Assert.Equal("/tmp/beta.sock", found[0].Descriptor.SenseSocket);
        Assert.Equal(
            ["alpha.ouro", "beta.ouro", "crashed.ouro", "garbled.ouro", "idle.ouro", "remote.ouro", "tokenless.ouro"],
            OuroDaemonDiscovery.Bundles(root.Path).Select(Path.GetFileName));
        Assert.Null(OuroDaemonDiscovery.Running(Path.Combine(root.Path, "idle.ouro"), Alive));
        var alpha = OuroDaemonDiscovery.Running(Path.Combine(root.Path, "alpha.ouro"), Alive)!;
        using var http = new HttpClient();
        Assert.Equal("127.0.0.1:50001", alpha.MakeClient(http).Address);
        Assert.NotEqual(alpha.RunKey, found[0].RunKey);
        Assert.Empty(OuroDaemonDiscovery.Discover(Path.Combine(root.Path, "missing"), Alive));
        Assert.True(OuroDaemonDiscovery.ProcessIsRunning(Environment.ProcessId));
        Assert.False(OuroDaemonDiscovery.ProcessIsRunning(0));
    }

    [Fact]
    public void Scan_includes_a_remembered_bundle_and_auto_connect_prefers_the_last_one_used()
    {
        using var root = new TemporaryDirectory();
        using var elsewhere = new TemporaryDirectory();
        string Bundle(string parent, string name, string? descriptor)
        {
            var bundle = Path.Combine(parent, name);
            var state = Directory.CreateDirectory(Path.Combine(bundle, "state")).FullName;
            if (descriptor is not null) File.WriteAllText(Path.Combine(state, "daemon.json"), descriptor);
            return bundle;
        }
        var alpha = Bundle(root.Path, "alpha.ouro", """{"pid":101,"addr":"127.0.0.1:50001","token":"t","agent":"alpha","started_at_ms":2000}""");
        Bundle(root.Path, "idle.ouro", null);
        var work = Bundle(elsewhere.Path, "work.ouro", """{"pid":102,"addr":"127.0.0.1:50002","token":"t","agent":"work","started_at_ms":3000}""");
        bool Alive(int pid) => pid is 101 or 102;

        var scan = OuroDaemonDiscovery.Scan(work + Path.DirectorySeparatorChar, root.Path, Alive);

        Assert.Equal(["work", "alpha"], scan.Running.Select(daemon => daemon.Agent));
        Assert.Equal(["idle.ouro"], scan.Idle.Select(Path.GetFileName));
        // A remembered bundle that's already listed, or gone, isn't added twice or at all.
        Assert.Single(OuroDaemonDiscovery.Scan(alpha, root.Path, Alive).Running);
        Assert.Single(OuroDaemonDiscovery.Scan(Path.Combine(root.Path, "gone.ouro"), root.Path, Alive).Running);

        var none = new HashSet<string>();
        Assert.Equal("alpha", OuroDaemonDiscovery.AutoConnectChoice(scan.Running, alpha, none)?.Agent);
        // Two running and none used before: the person chooses.
        Assert.Null(OuroDaemonDiscovery.AutoConnectChoice(scan.Running, null, none));
        var onlyAlpha = scan.Running.Where(daemon => daemon.Agent == "alpha").ToArray();
        Assert.Equal("alpha", OuroDaemonDiscovery.AutoConnectChoice(onlyAlpha, null, none)?.Agent);
        // A run that already refused waits for a restart.
        var refused = new HashSet<string> { onlyAlpha[0].RunKey };
        Assert.Null(OuroDaemonDiscovery.AutoConnectChoice(onlyAlpha, alpha, refused));
        Assert.True(OuroDaemonDiscovery.SamePath(alpha, alpha + Path.DirectorySeparatorChar));
        Assert.False(OuroDaemonDiscovery.SamePath(alpha, work));
    }

    [Fact]
    public void Preferences_remember_only_the_last_bundle()
    {
        using var folder = new TemporaryDirectory();
        var file = Path.Combine(folder.Path, "OuroCompanion", "preferences.json");

        Assert.Null(OuroCompanionPreferences.Load(file).LastBundlePath);
        Assert.True(new OuroCompanionPreferences(@"C:\Users\me\AgentBundles\me.ouro").Save(file));
        Assert.Equal(@"C:\Users\me\AgentBundles\me.ouro", OuroCompanionPreferences.Load(file).LastBundlePath);
        Assert.Equal("""{"lastBundlePath":"C:\\Users\\me\\AgentBundles\\me.ouro"}""", File.ReadAllText(file));
        File.WriteAllText(file, "{not json");
        Assert.Null(OuroCompanionPreferences.Load(file).LastBundlePath);
        // A file where its folder should be: saving fails quietly.
        Assert.False(new OuroCompanionPreferences("x").Save(Path.Combine(file, "preferences.json")));
        Assert.EndsWith(Path.Combine("OuroCompanion", "preferences.json"), OuroCompanionPreferences.DefaultPath);
    }

    [Fact]
    public void Overview_words_match_the_mac_companion()
    {
        Assert.Equal("Offline", OuroCompanionText.ConnectionLabel(isOffline: true, "live", hasRefreshed: true));
        Assert.Equal("Live", OuroCompanionText.ConnectionLabel(false, "live", true));
        Assert.Equal("Reconnecting", OuroCompanionText.ConnectionLabel(false, "reconnecting", true));
        Assert.Equal("Connecting", OuroCompanionText.ConnectionLabel(false, "disconnected", false));
        Assert.Equal("Not live", OuroCompanionText.ConnectionLabel(false, "disconnected", true));

        Assert.Equal("Paused", OuroCompanionText.RuntimeStateLabel(isPaused: true, "ready"));
        Assert.Equal("Running", OuroCompanionText.RuntimeStateLabel(false, "ready"));
        Assert.Equal("Needs attention", OuroCompanionText.RuntimeStateLabel(false, "needs_attention"));
        Assert.Equal("Starting Up", OuroCompanionText.RuntimeStateLabel(false, "starting_up"));
        Assert.Equal("Unknown", OuroCompanionText.RuntimeStateLabel(false, null));

        var lane = new OuroLaneConfig(Provider: "anthropic", Model: "claude-opus-4", Effort: "max");
        Assert.Equal("claude-opus-4 · max effort (anthropic)", OuroCompanionText.LaneSummary(lane, true));
        Assert.Equal("gpt-5 · default effort", OuroCompanionText.LaneSummary(new OuroLaneConfig(Model: "gpt-5"), null));
        Assert.Equal("Set up", OuroCompanionText.LaneSummary(null, true));
        Assert.Equal("Not set up: choose a provider and model with `ouro use`", OuroCompanionText.LaneSummary(new OuroLaneConfig(Provider: "openai"), false));
        Assert.Equal("Unknown", OuroCompanionText.LaneSummary(null, null));

        Assert.Null(OuroCompanionText.FindingsTitle(new OuroDiagnosticCounts(0, 0, 4), []));
        Assert.Equal("Ouro found 2 problems and 1 warning", OuroCompanionText.FindingsTitle(new OuroDiagnosticCounts(2, 1, 0), []));
        Assert.Equal("Ouro found 1 warning", OuroCompanionText.FindingsTitle(
            new OuroDiagnosticCounts(0, 0, 0),
            [new OuroDiagnostic("warning", "imessage_webhook_rejected", "Turned away")]));
        Assert.Equal("`ouro-v2 doctor --bundle \"C:\\Users\\Me Too\\me.ouro\"`", OuroCompanionText.DoctorCommand(@"C:\Users\Me Too\me.ouro"));
        Assert.Equal("`ouro-v2 doctor` in this agent's bundle", OuroCompanionText.DoctorCommand(null));

        Assert.Equal("3 hours, 12 minutes", OuroCompanionText.Duration((3 * 60 + 12) * 60_000));
        Assert.Equal("2 days, 5 minutes", OuroCompanionText.Duration((2 * 24 * 60 + 5) * 60_000L));
        Assert.Equal("less than a minute", OuroCompanionText.Duration(30_000));
        Assert.Equal("Review 1 approval", OuroCompanionText.ReviewApprovals(1));
        Assert.Equal("2 senses need attention", OuroCompanionText.SensesNeedingAttention(2));
        Assert.Equal("1 sense needs attention", OuroCompanionText.SensesNeedingAttention(1));
        Assert.Equal("Ouro replies with gpt-5 · low effort.", OuroCompanionText.ConversationsDescription(new OuroLanes(new OuroLaneConfig(Model: "gpt-5", Effort: "low"))));
        Assert.Equal("Read Ouro's conversations and reply.", OuroCompanionText.ConversationsDescription(null));
        Assert.Equal("1 match.", OuroCompanionText.SearchSummary(1, truncated: false));
        Assert.Equal("Showing the first 50 matches; there are more.", OuroCompanionText.SearchSummary(50, truncated: true));
    }

    [Fact]
    public void Times_approvals_and_imessage_health_read_plainly()
    {
        var now = DateTimeOffset.FromUnixTimeMilliseconds(1_765_000_000_000);
        Assert.Equal("just now", OuroCompanionText.Relative(now.AddSeconds(-10), now));
        Assert.Equal("in a few seconds", OuroCompanionText.Relative(now.AddSeconds(10), now));
        Assert.Equal("in 4 minutes", OuroCompanionText.Relative(now.AddMinutes(4), now));
        Assert.Equal("1 minute ago", OuroCompanionText.Relative(now.AddSeconds(-50), now));
        Assert.Equal("2 hours ago", OuroCompanionText.Relative(now.AddHours(-2), now));
        Assert.Equal("in 3 days", OuroCompanionText.Relative(now.AddDays(3), now));

        var daemon = new OuroDiscoveredDaemon(@"C:\b\me.ouro", new OuroDaemonDescriptor(1, "127.0.0.1:52011", "t", "me", now.AddMinutes(-5).ToUnixTimeMilliseconds()));
        Assert.Equal("Started 5 minutes ago · 127.0.0.1:52011", OuroCompanionText.Started(daemon, now));
        Assert.Equal("One agent is running on this PC.", OuroCompanionText.RunningAgents(1));
        Assert.Equal("2 agents are running on this PC.", OuroCompanionText.RunningAgents(2));

        Assert.Equal("Send the email", OuroCompanionText.ApprovalSummary(new OuroApproval("a", "t", "d", Summary: "Send the email")));
        Assert.Equal("Ouro wants to run send_mail and is waiting for you.", OuroCompanionText.ApprovalSummary(new OuroApproval("a", "t", "d", Tool: "send_mail")));
        Assert.Equal("Ouro wants to run a step and is waiting for you.", OuroCompanionText.ApprovalSummary(new OuroApproval("a", "t", "d")));

        Assert.Empty(OuroCompanionText.IMessageLines(new OuroIMessageHealth(true), now));
        Assert.Equal(
            [
                "The last send failed.",
                "Turned away 1 incoming webhook.",
                "Messages from those webhooks didn't reach Ouro. Check the BlueBubbles webhook URL and password.",
            ],
            OuroCompanionText.IMessageLines(new OuroIMessageHealth(false, ConsecutiveSendFailures: 1, RejectedWebhooks: 1), now));
        Assert.Equal(
            [
                "The last 2 sends failed: timed out",
                "Turned away 3 incoming webhooks. Last: HTTP 401 on /webhook, wrong password (2 hours ago).",
                "Messages from those webhooks didn't reach Ouro. Check the BlueBubbles webhook URL and password.",
            ],
            OuroCompanionText.IMessageLines(
                new OuroIMessageHealth(false, 2, "timed out", 3, new OuroWebhookRejection(401, "/webhook", "wrong password", now.AddHours(-2).ToUnixTimeMilliseconds())),
                now));
    }

    [Fact]
    public void Start_command_names_the_bundle_and_quotes_a_path_with_spaces()
    {
        var plain = Path.Combine(Path.GetTempPath(), "AgentBundles", "me.ouro");
        Assert.Equal($"ouro-v2 up --bundle {Path.GetFullPath(plain)}", OuroDaemonDiscovery.StartCommand(plain));
        var spaced = Path.Combine(Path.GetTempPath(), "Work Drive", "me.ouro");
        Assert.Equal($"ouro-v2 up --bundle \"{Path.GetFullPath(spaced)}\"", OuroDaemonDiscovery.StartCommand(spaced + Path.DirectorySeparatorChar));
    }

    [Fact]
    public void Agent_settings_read_lanes_the_way_ouro_does()
    {
        using var bundle = new TemporaryDirectory();
        var agentFile = Path.Combine(bundle.Path, "agent.json");
        File.WriteAllText(agentFile, """{"name":"me","outward":{"provider":"anthropic","model":"claude-opus-4","effort":"X-High","maxTokens":4096},"agentFacing":{"provider":"openai","model":"gpt-5","reasoning_effort":"low"}}""");

        var settings = OuroAgentSettings.Load(bundle.Path, null)!;
        Assert.Equal("claude-opus-4", settings.Lanes.Outward!.Model);
        Assert.Equal("xhigh", settings.Lanes.Outward.Effort);
        Assert.Equal(4096, settings.Lanes.Outward.MaxTokens);
        Assert.Equal("claude-opus-4 · extra-high effort", settings.Lanes.Outward.ModelAndEffort);
        // The legacy agentFacing key still names the inner lane.
        Assert.Equal("openai", settings.Lanes.Inner!.Provider);
        Assert.Equal("gpt-5 · low effort", settings.Lanes.Inner.ModelAndEffort);
        Assert.True(settings.Lanes.Inner.Complete);
        Assert.False(settings.ChangedSinceStart);

        // An effort Ouro doesn't know is ignored, so the provider's default applies; a blank model is missing. The first
        // effort key present decides, even when it's blank.
        File.WriteAllText(agentFile, """{"outward":{"provider":"anthropic","model":"claude-opus-4","effort":"turbo"},"inner":{"provider":"openai","model":" ","effort":" ","reasoningEffort":"high"}}""");
        var lenient = OuroAgentSettings.Load(bundle.Path, null)!;
        Assert.Null(lenient.Lanes.Outward!.Effort);
        Assert.Equal("claude-opus-4 · default effort", lenient.Lanes.Outward.ModelAndEffort);
        Assert.Null(lenient.Lanes.Inner!.ModelAndEffort);
        Assert.Null(lenient.Lanes.Inner.Effort);
        Assert.False(lenient.Lanes.Inner.Complete);

        // Ouro reads agent.json once, at start: an edit after that isn't what it runs with.
        Assert.True(OuroAgentSettings.Load(bundle.Path, 1_000)!.ChangedSinceStart);
        Assert.False(OuroAgentSettings.Load(bundle.Path, DateTimeOffset.UtcNow.ToUnixTimeMilliseconds() + 60_000)!.ChangedSinceStart);
        Assert.Null(OuroAgentSettings.Load(Path.Combine(bundle.Path, "missing"), null));
        File.WriteAllText(agentFile, "[]");
        Assert.Null(OuroAgentSettings.Load(bundle.Path, null));
    }

    [Fact]
    public async Task Refresh_follows_ouro_to_its_new_address_after_a_restart()
    {
        var gone = CreateClient(new FakeOuro(handle: (_, _, _) => throw new HttpRequestException("Connection refused")), token: "old");
        var fresh = CreateClient(new FakeOuro(), port: 50123, token: "new");
        var viewModel = new OuroCompanionViewModel(gone, rediscover: () => Task.FromResult<OuroDaemonClient?>(fresh));

        await viewModel.RefreshAsync();

        Assert.False(viewModel.IsOffline);
        Assert.Null(viewModel.Error);
        Assert.Equal("127.0.0.1:50123", viewModel.Address);
        Assert.Same(fresh, viewModel.Client);
        Assert.Equal("ready", viewModel.Status!.Status);
    }

    [Fact]
    public async Task Refresh_says_ouro_is_not_running_when_nothing_answers()
    {
        var gone = CreateClient(new FakeOuro(handle: (_, _, _) => throw new HttpRequestException("Connection refused")));
        var viewModel = new OuroCompanionViewModel(gone, rediscover: () => Task.FromResult<OuroDaemonClient?>(null));

        await viewModel.RefreshAsync();

        Assert.True(viewModel.IsOffline);
        Assert.False(viewModel.IsLoading);
        Assert.Equal("Ouro isn't answering at 127.0.0.1:4318. Start it with `ouro-v2 up`; the companion reconnects when it's back.", viewModel.Error);
    }

    [Fact]
    public async Task Event_loop_looks_for_ouro_again_when_its_stream_drops_and_stops_when_asked()
    {
        // Nothing listens on these ports, so each event stream fails to open, as it does after Ouro stops.
        var stopped = CreateClient(new FakeOuro(), port: 1, token: "old");
        var restarted = CreateClient(new FakeOuro(), port: 2, token: "new");
        var lookedAgain = 0;
        var viewModel = new OuroCompanionViewModel(stopped, rediscover: () =>
        {
            Interlocked.Increment(ref lookedAgain);
            return Task.FromResult<OuroDaemonClient?>(restarted);
        });
        using var stop = new CancellationTokenSource();

        var loop = viewModel.RunEventLoopAsync(stop.Token);
        await WaitUntil(() => viewModel.Address == "127.0.0.1:2" && viewModel.Status is not null);

        Assert.True(Volatile.Read(ref lookedAgain) >= 1);
        Assert.Equal("reconnecting", viewModel.EventStreamStatus);
        stop.Cancel();
        await loop.WaitAsync(TimeSpan.FromSeconds(10));
    }

    // Overview

    [Fact]
    public async Task Counts_Ouro_could_not_read_are_unknown_not_zero()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/status"] = """{"status":"partial","message":"Partly read.","agent":"companion","ready":false,"paused":null,"pending_approvals":null,"running_jobs":null,"state":{"db_present":null,"records":null,"read_error":"too slow","unread":["records"]}}""",
            ["/v1/obligations"] = """{"outward":[{"id":"o1","title":"Reply to Ari","status":"open"}],"inner":[],"total":1}""",
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));

        await viewModel.RefreshAsync();

        Assert.Equal("partial", viewModel.Status!.Status);
        Assert.Equal(1, viewModel.ObligationsCount);
        Assert.Null(viewModel.HabitsCount);
        Assert.Null(viewModel.EpisodesCount);
        Assert.Null(viewModel.ContinuityTotalCount);
    }

    [Fact]
    public async Task Partial_record_counts_keep_measured_values_beside_unknown_values()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/status"] = """{"status":"partial","message":"Partly read.","agent":"companion","ready":false,"state":{"db_present":true,"records":{"obligations":7,"cares":null},"read_error":"too slow","unread":["records.cares"]}}""",
        });
        var status = await CreateClient(ouro).GetStatusAsync();
        var state = Assert.IsType<OuroRuntimeState>(status.State);
        Assert.Equal(7, state.RecordCount("obligations"));
        Assert.Null(state.RecordCount("cares"));
    }

    [Fact]
    public async Task Partial_record_counts_stay_unknown_in_the_overview_totals()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/status"] = """{"status":"partial","agent":"companion","ready":false,"state":{"records":{"habits":null,"obligations":7,"obligations/inner":null}}}""",
            ["/v1/obligations"] = """{"outward":[],"inner":[],"total":0}""",
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));
        Assert.Null(viewModel.HabitsCount);
        await viewModel.RefreshAsync();
        Assert.Null(viewModel.HabitsCount);
        Assert.Null(viewModel.ObligationsCount);
        Assert.Null(viewModel.ContinuityTotalCount);
    }

    [Fact]
    public async Task Refresh_decodes_live_status_runtime_and_continuity()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/status"] = """
                {
                  "status":"ready",
                  "message":"Agent `companion` is ready.",
                  "engine":{"name":"ouroboros-v2","version":"2.0.0-alpha.5"},
                  "agent":"companion",
                  "ready":true,
                  "paused":false,
                  "lanes_complete":{"outward":true,"inner":false},
                  "skills_count":4,
                  "plugins_count":1,
                  "pending_approvals":0,
                  "running_jobs":2,
                  "diagnostics":{"error":0,"warning":0,"info":3},
                  "state":{"db_present":true,"records":{"obligations":1,"obligations/inner":1,"habits":3,"scheduled_tasks":2,"episodes":5,"cares":2}},
                  "mcp_servers":{
                    "configured":2,
                    "connected":1,
                    "failed":1,
                    "attempted":true,
                    "servers":[
                      {"name":"github","transport":"stdio","status":"connected","connected":true,"tools_count":12,"tools":["mcp__github__list_issues"]},
                      {"name":"browser","transport":"http","status":"failed","connected":false,"tools_count":0,"error":"connection refused"}
                    ],
                    "diagnostics":["browser: connection refused"]
                  }
                }
                """,
            ["/v1/obligations"] = """{"outward":[{"id":"o1","title":"Reply to Ari","status":"open"}],"inner":[{"id":"o2","title":"Consolidate diary","status":"pending"}],"total":2}""",
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));

        await viewModel.RefreshAsync();

        Assert.Null(viewModel.Error);
        Assert.Equal("companion", viewModel.AgentName);
        Assert.Equal("2.0.0-alpha.5", viewModel.EngineVersion);
        Assert.Equal(3_600_000, viewModel.Health!.UptimeMs);
        Assert.False(viewModel.Status!.LanesComplete!.Inner);
        Assert.Equal(2, viewModel.Status.RunningJobs);
        Assert.Equal(new OuroDiagnosticCounts(0, 0, 3), viewModel.Status.Diagnostics);
        Assert.Equal(4, viewModel.SkillsCount);
        Assert.Equal(1, viewModel.PluginsCount);
        Assert.Equal(2, viewModel.McpServers!.Servers!.Count);
        Assert.Equal(12, viewModel.McpServers.Servers[0].ToolsCount);
        Assert.Single(viewModel.McpServers.Diagnostics!);
        Assert.Equal(2, viewModel.ObligationsCount);
        Assert.Equal("outward", viewModel.Obligations[0].Lane);
        Assert.Equal("inner", viewModel.Obligations[1].Lane);
        Assert.Equal(3, viewModel.HabitsCount);
        Assert.Equal(2, viewModel.ScheduledTasksCount);
        Assert.Equal(5, viewModel.EpisodesCount);
        // Old care records are closed; what Ouro cares about is its page, which this Ouro doesn't send.
        Assert.Equal(12, viewModel.ContinuityTotalCount);
        Assert.Equal(new OuroCaresPage(), viewModel.CaresPage);
        Assert.Empty(viewModel.Habits);
        // Ouro doesn't report its model, and this view model has no bundle to read it from.
        Assert.Null(viewModel.EffectiveLanes);
        Assert.Equal(OuroLaneSource.Unknown, viewModel.LaneSource);
        Assert.Empty(viewModel.DoctorFindings);
        Assert.NotNull(viewModel.LastRefreshedAt);
        // No findings and no iMessage sense, so no doctor run; and no route the daemon doesn't have.
        Assert.DoesNotContain(ouro.Requests, request => request.Path is "/v1/actions/doctor" or "/v1/bundle");
    }

    [Theory]
    [InlineData("""{"text":"# Bikes\n\n- The blue one"}""", "# Bikes\n\n- The blue one", null)]
    [InlineData("""{"text":""}""", "", "Ouro hasn't written anything here yet.")]
    [InlineData("""{"error":"permission denied"}""", null, "Ouro couldn't read this page: permission denied")]
    [InlineData("null", null, "This version of Ouro doesn't share this page. Update Ouro to read it here.")]
    public async Task Cares_page_shows_what_Ouro_wrote_or_says_why_not(string page, string? text, string? note)
    {
        var ouro = new FakeOuro(new() { ["/v1/obligations"] = $$"""{"outward":[],"inner":[],"total":0,"cares_page":{{page}}}""" });

        var cares = (await CreateClient(ouro).GetContinuityAsync()).CaresPage;

        Assert.Equal(text, cares.Text);
        Assert.Equal(note, cares.Note);
    }

    [Fact]
    public async Task Model_and_effort_come_from_the_bundle_and_say_when_they_changed()
    {
        var settings = new OuroAgentSettings(
            new OuroLanes(Outward: new OuroLaneConfig(Provider: "anthropic", Model: "claude-opus-4", Effort: "high", Complete: true)),
            ChangedSinceStart: true);
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro()), bundlePath: @"C:\Users\me\AgentBundles\me.ouro", agentSettings: () => settings);

        await viewModel.RefreshAsync();

        Assert.Equal("claude-opus-4 · high effort", viewModel.EffectiveLanes!.Outward!.ModelAndEffort);
        Assert.Null(viewModel.EffectiveLanes.Inner);
        Assert.Equal(OuroLaneSource.AgentFileChangedSinceStart, viewModel.LaneSource);
        Assert.Equal(@"C:\Users\me\AgentBundles\me.ouro", viewModel.BundlePath);
    }

    [Fact]
    public async Task Decodes_live_daemon_envelope_shapes()
    {
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro(new()
        {
            ["/v1/conversations"] = """{"conversations":[{"id":"c1","title":"c1","preview":"hi","unread":false,"messages":[]}]}""",
            ["/v1/obligations"] = """{"outward":[{"id":"o1","title":"Follow up","status":"pending"}],"inner":[{"id":"o2","title":"Consolidate","status":"open"}],"total":2}""",
            ["/v1/senses"] = """{"paused":false,"senses":[{"id":"teams","name":"teams","status":"configured","paused":false,"enabled":true,"connected":false,"health":null}]}""",
            ["/v1/approvals"] = """{"approvals":[{"id":"cp-1","checkpoint_id":"cp-1","title":"Approve send","digest":"abc","summary":"Run send"}]}""",
        })));

        await viewModel.RefreshAsync();

        Assert.Equal("ok", viewModel.Health!.Status);
        Assert.Equal("ready", viewModel.Status!.Status);
        Assert.Single(viewModel.Conversations);
        Assert.Equal(2, viewModel.Obligations.Count);
        Assert.Single(viewModel.Senses);
        var approval = Assert.Single(viewModel.Approvals);
        Assert.Equal("Run send", approval.Summary);
        Assert.Equal("cp-1", viewModel.SelectedApproval!.Id);
    }

    [Fact]
    public async Task One_failing_list_does_not_hide_the_rest()
    {
        var ouro = new FakeOuro(handle: (request, _, _) => request.RequestUri!.AbsolutePath == "/v1/obligations"
            ? Task.FromResult<HttpResponseMessage?>(JsonResponse("""{"ok":false,"error":{"code":"arc_store_error","message":"database is locked"}}""", HttpStatusCode.InternalServerError))
            : Task.FromResult<HttpResponseMessage?>(null));
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));

        await viewModel.RefreshAsync();

        Assert.False(viewModel.IsOffline);
        Assert.Equal("ready", viewModel.Status!.Status);
        Assert.Equal("Ouro is running, but the companion couldn't load obligations (Database is locked.).", viewModel.Error);
    }

    // Senses

    [Fact]
    public async Task Sense_badges_show_each_senses_health_and_imessage_rejected_webhooks()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/status"] = """{"status":"ready","diagnostics":{"error":1,"warning":1,"info":1}}""",
            ["/v1/senses"] = """
                {"paused":false,"senses":[
                  {"id":"imessage","name":"imessage","status":"running","paused":false,"enabled":true,"connected":true,"health":{"status":"running","detail":null}},
                  {"id":"voice","name":"voice","status":"needs_config","paused":false,"enabled":true,"connected":true,"health":{"status":"needs_config","detail":"no live media actuator: calls are refused, and speech and call control return unavailable"}},
                  {"id":"mail","name":"mail","status":"error","paused":false,"enabled":true,"connected":true,"health":{"status":"error","detail":"IMAP login failed"}},
                  {"id":"teams","name":"teams","status":"configured","paused":false,"enabled":true,"connected":false,"health":null},
                  {"id":"cli","name":"cli","status":"connected","paused":true,"enabled":true,"connected":true,"health":null},
                  {"id":"telegram","name":"telegram","status":"disabled","paused":false,"enabled":false,"connected":false,"health":null}
                ]}
                """,
            ["/v1/actions/doctor"] = """
                {"ok":true,"action":"doctor","data":{
                  "ok":false,
                  "checks":[{"check":"imessage_sense_health","ok":false}],
                  "diagnostics":[
                    {"severity":"info","code":"legacy_lane_alias","message":"agent.json uses humanFacing","actor":"agent-runnable","repair":"Rename it to outward"},
                    {"severity":"warning","code":"imessage_webhook_rejected","message":"BlueBubbles webhooks were turned away 3 times","actor":"human-required","repair":"Check the webhook password in BlueBubbles"},
                    {"severity":"error","code":"lane_missing","message":"The inner lane has no provider and model","actor":"human-choice","repair":"Run `ouro use --lane inner`"}
                  ],
                  "imessage_health":{"url":"http://127.0.0.1:1234","reachable":true,"ok":false,"consecutive_send_failures":2,"last_error":"timed out","rejected_webhooks":3,
                    "last_webhook_rejection":{"status":401,"path":"/webhook","reason":"wrong password","at_ms":1765000000000}}
                }}
                """,
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));

        await viewModel.RefreshAsync();

        Assert.Equal(["Running", "Needs setup", "Error", "Not connected", "Paused", "Off"], viewModel.Senses.Select(sense => sense.Condition.Label));
        Assert.Equal("no live media actuator: calls are refused, and speech and call control return unavailable", viewModel.Senses[1].ConditionDetail);
        Assert.Equal("IMAP login failed", viewModel.Senses[2].ConditionDetail);
        Assert.Equal("Turned on in agent.json, but its sense isn't connected to Ouro.", viewModel.Senses[3].ConditionDetail);
        Assert.Null(viewModel.Senses[0].ConditionDetail);
        Assert.Equal(3, viewModel.SensesNeedingAttention);
        var imessage = viewModel.IMessageHealth!;
        Assert.False(imessage.Ok);
        Assert.Equal(3, imessage.RejectedWebhooks);
        Assert.Equal("wrong password", imessage.LastWebhookRejection!.Reason);
        Assert.Equal(401, imessage.LastWebhookRejection.Status);
        Assert.Equal(DateTimeOffset.FromUnixTimeMilliseconds(1_765_000_000_000), imessage.LastWebhookRejection.At);
        Assert.Equal(2, imessage.ConsecutiveSendFailures);
        Assert.Equal("timed out", imessage.LastError);
        // Errors first, then warnings; info stays out of the way.
        Assert.Equal(["lane_missing", "imessage_webhook_rejected"], viewModel.DoctorFindings.Select(finding => finding.Code));
        Assert.Equal(["Your call", "Needs you"], viewModel.DoctorFindings.Select(finding => finding.ActorLabel));
        Assert.Equal("Run `ouro use --lane inner`", viewModel.DoctorFindings[0].Repair);
        Assert.Equal("{}", ouro.Requests.Single(request => request.Path == "/v1/actions/doctor").Body);
    }

    [Fact]
    public async Task Sense_pause_uses_the_shared_action_and_updates_state_after_success()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/senses"] = """{"paused":false,"senses":[{"id":"mail","name":"Mail","status":"running","paused":false,"enabled":true,"connected":true}]}""",
            ["/v1/actions/set_sense_paused"] = """{"ok":true,"action":"set_sense_paused"}""",
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));
        await viewModel.RefreshAsync();
        var sense = viewModel.Senses.Single();

        await viewModel.SetSensePausedAsync(sense, true);

        Assert.True(viewModel.Senses.Single().Paused);
        Assert.Equal(OuroSenseConditionKind.Paused, viewModel.Senses.Single().Condition.Kind);
        Assert.Equal("/v1/actions/set_sense_paused", ouro.Requests[^1].Path);
        Assert.Equal("""{"senseId":"mail","paused":true}""", ouro.Requests[^1].Body);

        await viewModel.SetSensePausedAsync(viewModel.Senses.Single(), false);

        Assert.False(viewModel.Senses.Single().Paused);
        Assert.Equal("""{"senseId":"mail","paused":false}""", ouro.Requests[^1].Body);
    }

    // Approvals

    [Fact]
    public async Task Approval_digest_rejects_a_stale_decision_before_the_wire_call()
    {
        var ouro = new FakeOuro(new() { ["/v1/approvals"] = """{"approvals":[{"id":"approval-1","checkpoint_id":"approval-1","title":"Review","digest":"new"}]}""" });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));
        await viewModel.RefreshAsync();
        var approval = Assert.Single(viewModel.Approvals);

        var error = await Assert.ThrowsAsync<InvalidOperationException>(() => viewModel.DecideApprovalAsync(approval, "old", "approve", confirmed: true));

        Assert.Equal("This checkpoint changed after you reviewed it. Review the new version before deciding.", error.Message);
        Assert.Equal(error.Message, Assert.Throws<InvalidOperationException>(() => OuroActionGuard.EnsureDigest(approval, "old")).Message);
        Assert.DoesNotContain(ouro.Requests, request => request.Path == "/v1/approvals/approval-1/decide");
        await Assert.ThrowsAsync<InvalidOperationException>(() => viewModel.DecideApprovalAsync(approval, "new", "approve", confirmed: false));
        await Assert.ThrowsAsync<ArgumentOutOfRangeException>(() => viewModel.DecideApprovalAsync(approval, "new", "maybe", confirmed: true));
    }

    [Fact]
    public async Task One_tap_approval_decides_with_the_reviewed_digest_and_shows_the_result_in_the_thread()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/conversations"] = """{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}""",
            ["/v1/approvals"] = """{"approvals":[{"id":"cp-1","checkpoint_id":"cp-1","title":"Send the email to Sam","summary":"send_mail to sam@example.com","tool":"send_mail","session_id":"c1","digest":"d1","expires_at_ms":4102444800000,"min_approver_trust":"family","arguments":{"to":"sam@example.com"}}]}""",
            ["/v1/approvals/cp-1/decide"] = """{"status":"completed","text":"Sent it to Sam."}""",
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));
        await viewModel.RefreshAsync();
        var approval = Assert.Single(viewModel.Approvals);
        Assert.Equal(["cp-1"], viewModel.ApprovalsForConversation("c1").Select(item => item.Id));
        Assert.Equal("family", approval.MinApproverTrust);
        Assert.NotNull(approval.ExpiresAt);

        await viewModel.DecideAsync(approval, "approve");

        var request = ouro.Requests[^1];
        Assert.Equal("/v1/approvals/cp-1/decide", request.Path);
        Assert.Equal("""{"decision":"approve","digest":"d1"}""", request.Body);
        Assert.Null(viewModel.Error);
        Assert.Empty(viewModel.Approvals);
        Assert.False(viewModel.IsDeciding("cp-1"));
        Assert.Equal(["You approved `send_mail`.", "Sent it to Sam."], viewModel.MessagesForConversation("c1").Select(message => message.Text));

        // The same decision's event lands after the HTTP reply: nothing doubles.
        viewModel.ApplyEvent(Event("approval_decided", """{"checkpoint_id":"cp-1","approved":true,"result":{"status":"completed","text":"Sent it to Sam."}}"""));
        Assert.Equal(2, viewModel.MessagesForConversation("c1").Count);
    }

    [Fact]
    public async Task A_decision_made_elsewhere_lands_in_the_thread_once()
    {
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro(new()
        {
            ["/v1/conversations"] = """{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}""",
            ["/v1/approvals"] = """{"approvals":[{"id":"cp-1","checkpoint_id":"cp-1","title":"Delete it","tool":"delete_file","session_id":"c1","digest":"d1"}]}""",
        })));
        await viewModel.RefreshAsync();

        var effect = viewModel.ApplyEvent(Event("approval_decided", """{"checkpoint_id":"cp-1","approved":false,"result":{"status":"completed","text":"I left it alone."}}"""));
        viewModel.ApplyEvent(Event("approval_decided", """{"checkpoint_id":"cp-1","approved":false,"result":{"status":"completed","text":"I left it alone."}}"""));

        Assert.True(effect.RefreshApprovals);
        Assert.Empty(viewModel.Approvals);
        Assert.Null(viewModel.SelectedApprovalId);
        Assert.Equal(["Denied `delete_file`.", "I left it alone."], viewModel.MessagesForConversation("c1").Select(message => message.Text));
    }

    [Fact]
    public async Task Expired_approvals_drop_out_and_cannot_be_decided()
    {
        var past = DateTimeOffset.UtcNow.AddMinutes(-1).ToUnixTimeMilliseconds();
        var soon = DateTimeOffset.UtcNow.AddSeconds(2).ToUnixTimeMilliseconds();
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro(new()
        {
            ["/v1/approvals"] = $$"""{"approvals":[{"id":"old","title":"Old","digest":"a","expires_at_ms":{{past}}},{"id":"soon","title":"Soon","digest":"b","expires_at_ms":{{soon}}}]}""",
        })));
        await viewModel.RefreshAsync();

        Assert.Equal(["soon"], viewModel.Approvals.Select(item => item.Id));
        Assert.Equal("soon", viewModel.SelectedApprovalId);
        var approval = viewModel.Approvals.Single();

        viewModel.PruneExpiredApprovals(DateTimeOffset.UtcNow.AddSeconds(10));

        Assert.Empty(viewModel.Approvals);
        Assert.Null(viewModel.SelectedApprovalId);
        await Assert.ThrowsAsync<InvalidOperationException>(() => viewModel.DecideApprovalAsync(approval, "b", "approve", confirmed: true));
    }

    // Conversations

    [Fact]
    public async Task Send_shows_your_message_then_ouros_reply_once_even_when_its_event_arrives_too()
    {
        var ouro = new FakeOuro(new() { ["/v1/conversations"] = """{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}""" }, (request, body, _) =>
        {
            if (request.RequestUri!.AbsolutePath != "/v1/conversations/c1/messages") return Task.FromResult<HttpResponseMessage?>(null);
            var key = JsonDocument.Parse(body!).RootElement.GetProperty("inbound_key").GetString();
            return Task.FromResult<HttpResponseMessage?>(JsonResponse($$"""{"status":"completed","text":"Hi Ari","id":"{{key}}","session":"c1","role":"assistant"}"""));
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));
        await viewModel.RefreshAsync();

        var result = await viewModel.SendMessageAsync("c1", "Hello", confirmed: true);

        var sentKey = JsonBody(ouro.Requests[^1]).GetProperty("inbound_key").GetString()!;
        Assert.StartsWith("companion:", sentKey);
        Assert.Equal(sentKey, result.Id);
        Assert.Equal(["user", "assistant"], viewModel.MessagesForConversation("c1").Select(message => message.Role));
        Assert.Equal(["Hello", "Hi Ari"], viewModel.MessagesForConversation("c1").Select(message => message.Text));
        Assert.False(viewModel.IsConversationStreaming("c1"));

        viewModel.ApplyEvent(Event("turn_completed", $$"""{"id":"{{result.Id}}","session":"c1","role":"assistant","status":"completed","text":"Hi Ari"}"""));
        Assert.Equal(2, viewModel.MessagesForConversation("c1").Count);
        await Assert.ThrowsAsync<InvalidOperationException>(() => viewModel.SendMessageAsync("c1", "Hello", confirmed: false));
    }

    [Fact]
    public async Task A_turn_that_does_not_finish_says_why_in_the_thread()
    {
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro(new()
        {
            ["/v1/conversations"] = """{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}""",
            ["/v1/conversations/c1/messages"] = """{"status":"loop_broken","text":"the same tool call repeated 3 times"}""",
        })));
        await viewModel.RefreshAsync();

        await viewModel.SendMessageAsync("c1", "Hello", confirmed: true);

        var thread = viewModel.MessagesForConversation("c1");
        Assert.Equal(["user", "system"], thread.Select(message => message.Role));
        Assert.Equal("Ouro stopped this turn: the same tool call repeated 3 times", thread[^1].Text);
    }

    [Fact]
    public async Task A_refused_message_stays_in_the_thread_with_ouros_reason()
    {
        var ouro = new FakeOuro(new() { ["/v1/conversations"] = """{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}""" }, (request, _, _) =>
            Task.FromResult(request.RequestUri!.AbsolutePath == "/v1/conversations/c1/messages"
                ? JsonResponse("""{"ok":false,"error":{"code":"lane_incomplete","message":"lane `outward` has no provider and model; run `ouro use` for that lane"}}""", HttpStatusCode.Conflict)
                : null));
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));
        await viewModel.RefreshAsync();
        viewModel.SelectedConversationId = "c1";

        await Assert.ThrowsAsync<OuroDaemonException>(() => viewModel.SendMessageAsync("c1", "Hello", confirmed: true));
        await viewModel.SendAsync("Again");

        var thread = viewModel.MessagesForConversation("c1");
        Assert.Equal("Hello", thread[0].Text);
        Assert.Equal("Ouro didn't take this message: Lane `outward` has no provider and model; run `ouro use` for that lane.", thread[1].Text);
        Assert.Equal(["user", "system", "user", "system"], thread.Select(message => message.Role));
        Assert.False(viewModel.IsConversationStreaming("c1"));
        Assert.False(viewModel.CanStopWaiting("c1"));
    }

    [Fact]
    public async Task Stop_waiting_cancels_the_request_and_says_ouro_may_still_reply()
    {
        var ouro = new FakeOuro(new() { ["/v1/conversations"] = """{"conversations":[{"id":"c1","title":"Ari","messages":[]}]}""" }, async (request, _, cancellationToken) =>
        {
            if (request.RequestUri!.AbsolutePath != "/v1/conversations/c1/messages") return null;
            await Task.Delay(TimeSpan.FromSeconds(30), cancellationToken);
            return JsonResponse("""{"status":"completed","text":"late"}""");
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));
        await viewModel.RefreshAsync();
        viewModel.SelectedConversationId = "c1";

        var sending = viewModel.SendAsync("Hello");
        Assert.True(viewModel.CanStopWaiting("c1"));
        Assert.True(viewModel.IsConversationStreaming("c1"));
        await WaitUntil(() => ouro.Requests.Any(request => request.Path == "/v1/conversations/c1/messages"));

        viewModel.StopWaiting("c1");
        await sending.WaitAsync(TimeSpan.FromSeconds(10));

        var thread = viewModel.MessagesForConversation("c1");
        Assert.Equal(["user", "system"], thread.Select(message => message.Role));
        Assert.Equal("Hello", thread[0].Text);
        Assert.Equal(StoppedWaiting, thread[^1].Text);
        Assert.False(viewModel.CanStopWaiting("c1"));
        Assert.False(viewModel.IsConversationStreaming("c1"));
    }

    [Fact]
    public async Task Start_conversation_opens_a_local_thread_until_ouro_lists_it()
    {
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro()));
        await viewModel.RefreshAsync();
        Assert.Null(viewModel.SelectedConversationId);

        viewModel.StartConversation();

        Assert.Equal("companion", viewModel.SelectedConversationId);
        Assert.Equal("Companion", viewModel.Conversations[0].Title);
        await viewModel.RefreshAsync();
        // A refresh keeps the conversation the person just started.
        Assert.Equal(["companion"], viewModel.Conversations.Select(conversation => conversation.Id));
    }

    [Fact]
    public async Task Conversations_list_most_recent_first_and_hide_tool_only_messages()
    {
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro(new()
        {
            ["/v1/conversations"] = """
                {"conversations":[
                  {"id":"undated","title":"Undated","messages":[]},
                  {"id":"older","title":"Older","updated_at_ms":1000,"messages":[]},
                  {"id":"newer","title":"Newer","updated_at_ms":2000,"messages":[
                    {"id":"m1","role":"assistant","text":""},
                    {"id":"m2","role":"assistant","text":"Done."}
                  ]}
                ]}
                """,
        })));

        await viewModel.RefreshAsync();

        Assert.Equal(["newer", "older", "undated"], viewModel.Conversations.Select(conversation => conversation.Id));
        Assert.Equal(["m2"], viewModel.MessagesForConversation("newer").Select(message => message.Id));
        Assert.Equal("newer", viewModel.SelectedConversationId);
        viewModel.SelectedConversationId = "unknown";
        Assert.Equal("newer", viewModel.SelectedConversationId);
    }

    [Fact]
    public async Task Events_update_the_thread_and_mark_other_conversations_unread()
    {
        const string tinyPngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2ZkAAAAASUVORK5CYII=";
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro(new()
        {
            ["/v1/conversations"] = $$"""
                {
                  "conversations":[
                    {
                      "id":"c1",
                      "title":"Primary",
                      "messages":[
                        {
                          "id":"m1",
                          "role":"assistant",
                          "text":"Here is the screenshot.",
                          "content":[{"type":"media","handle":"img-1","mime_type":"image/png","alt_text":"Home view","data_url":"data:image/png;base64,{{tinyPngBase64}}"}]
                        }
                      ]
                    },
                    {"id":"c2","title":"Background","messages":[]}
                  ]
                }
                """,
        })));
        await viewModel.RefreshAsync();

        var existing = Assert.Single(viewModel.MessagesForConversation("c1"));
        var attachment = Assert.Single(existing.Attachments!);
        Assert.True(attachment.IsImage);
        Assert.Equal("Home view", attachment.DisplayLabel);
        Assert.True(attachment.TryDecodeImageBytes(out var bytes));
        Assert.NotEmpty(bytes);

        Assert.False(viewModel.ApplyEvent(Event("hello", """{"agent":"companion","paused":false}""")).RefreshStatus);
        Assert.Equal("live", viewModel.EventStreamStatus);

        viewModel.ApplyEvent(Event("turn_started", """{"session":"c1","lane":"outward"}"""));
        Assert.True(viewModel.IsConversationStreaming("c1"));
        // A turn another sense started can't be stopped from here.
        Assert.False(viewModel.CanStopWaiting("c1"));
        Assert.Equal("stream-c1", viewModel.MessagesForConversation("c1")[^1].Id);
        Assert.True(viewModel.MessagesForConversation("c1")[^1].IsStreaming);

        // When Ouro streams text, it fills in the reply as it's written.
        viewModel.ApplyEvent(Event("turn_delta", """{"session":"c1","delta":"Hello "}"""));
        viewModel.ApplyEvent(Event("turn_delta", """{"session":"c1","delta":"world!"}"""));
        Assert.Equal("Hello world!", viewModel.MessagesForConversation("c1")[^1].Text);

        var completed = viewModel.ApplyEvent(Event("turn_completed", """{"id":"done-1","session":"c1","role":"assistant","status":"completed","text":"Hello world!"}"""));
        Assert.True(completed.RefreshStatus);
        Assert.False(viewModel.IsConversationStreaming("c1"));
        Assert.Equal(["m1", "done-1"], viewModel.MessagesForConversation("c1").Select(message => message.Id));

        viewModel.ApplyEvent(Event("turn_completed", """{"id":"bg-1","session":"c2","role":"assistant","status":"completed","text":"Ping"}"""));
        Assert.True(viewModel.Conversations.Single(conversation => conversation.Id == "c2").Unread);
        viewModel.SelectedConversationId = "c2";
        Assert.False(viewModel.Conversations.Single(conversation => conversation.Id == "c2").Unread);

        viewModel.ApplyEvent(Event("turn_started", """{"session":"c2"}"""));
        var effect = viewModel.ApplyEvent(Event("approval_required", """{"session":"c2","status":"awaiting_approval","text":""}"""));
        Assert.False(viewModel.IsConversationStreaming("c2"));
        Assert.True(effect.RefreshApprovals);
        Assert.Equal("Ouro is waiting for your approval before it continues.", viewModel.MessagesForConversation("c2")[^1].Text);

        viewModel.ApplyEvent(Event("pause_changed", """{"senseId":"nope","paused":true}"""));
        viewModel.ApplyEvent(Event("turn_started", """{"session":"c1"}"""));
        viewModel.ApplyEvent(Event("shutdown", "{}"));
        Assert.True(viewModel.IsOffline);
        Assert.Equal("reconnecting", viewModel.EventStreamStatus);
        Assert.False(viewModel.IsConversationStreaming("c1"));
    }

    [Fact]
    public void Only_actions_that_change_something_trigger_a_refresh()
    {
        var viewModel = new OuroCompanionViewModel(CreateClient(new FakeOuro()));

        // doctor and search publish action_executed too; refreshing on them would run doctor again, forever.
        foreach (var action in new[] { "doctor", "search", "status", "get_status", "inspect_obligations" })
            Assert.False(viewModel.ApplyEvent(Event("action_executed", $$"""{"action":"{{action}}","state":"done"}""")).RefreshStatus);
        Assert.True(viewModel.ApplyEvent(Event("action_executed", """{"action":"set_sense_paused"}""")).RefreshStatus);
        Assert.True(viewModel.ApplyEvent(Event("pause_changed", """{"paused":true}""")).RefreshStatus);
        Assert.False(viewModel.ApplyEvent(Event("something_new", "{}")).RefreshStatus);
    }

    // Search

    [Fact]
    public async Task Search_posts_to_the_search_action_and_reports_errors()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/actions/search"] = """
                {
                  "ok":true,
                  "action":"search",
                  "data":{
                    "query":"launch",
                    "truncated":true,
                    "matches":[
                      {"source":"desk/diary/2026-12-09.md","line":12,"snippet":"Launch checklist reviewed"},
                      {"source":"desk/notes/roadmap.md","line":3,"snippet":"Notes for launch"},
                      {"source":"arc/obligations/obl-1","id":"obl-1","kind":"obligations","snippet":"Follow up on launch"},
                      {"source":"arc/episodes/ep-1","id":"ep-1","kind":"episodes","snippet":"Launch dry run"}
                    ]
                  }
                }
                """,
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));

        await viewModel.SearchAsync("launch");

        Assert.Equal(["POST /v1/actions/search"], ouro.Requests.Select(request => $"{request.Method} {request.Path}"));
        Assert.Equal("launch", JsonBody(ouro.Requests[0]).GetProperty("query").GetString());
        Assert.Null(viewModel.SearchError);
        Assert.True(viewModel.SearchTruncated);
        Assert.Equal(4, viewModel.SearchMatches.Count);
        Assert.Equal("diary", viewModel.SearchMatches[0].Category);
        Assert.Equal(12, viewModel.SearchMatches[0].Line);
        Assert.Equal("notes", viewModel.SearchMatches[1].Category);
        Assert.Equal("obligations", viewModel.SearchMatches[2].Category);
        Assert.Equal("episodes", viewModel.SearchMatches[3].Category);

        var refusing = new FakeOuro(handle: (_, _, _) => Task.FromResult<HttpResponseMessage?>(
            JsonResponse("""{"ok":false,"error":{"code":"invalid_action_input","message":"query must not be empty"}}""", HttpStatusCode.BadRequest)));
        var errorViewModel = new OuroCompanionViewModel(CreateClient(refusing));
        await errorViewModel.SearchAsync("launch");

        Assert.Equal(["/v1/actions/search"], refusing.Requests.Select(request => request.Path));
        Assert.Equal("Query must not be empty.", errorViewModel.SearchError);
        Assert.Empty(errorViewModel.SearchMatches);

        await viewModel.SearchAsync("   ");
        Assert.Empty(viewModel.SearchMatches);
        Assert.False(viewModel.SearchTruncated);
        Assert.Null(viewModel.SearchError);
    }

    [Fact]
    public async Task Debounced_search_cancels_overlapping_keystrokes_without_disposal_errors()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/actions/search"] = """{"data":{"query":"final","matches":[{"source":"desk/diary/today.md","line":1,"snippet":"final match"}],"truncated":false}}""",
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));

        var first = viewModel.SearchDebouncedAsync("f", delayMilliseconds: 80);
        var second = viewModel.SearchDebouncedAsync("fi", delayMilliseconds: 80);
        var third = viewModel.SearchDebouncedAsync("final", delayMilliseconds: 20);
        var results = await Task.WhenAll(first, second, third);

        Assert.Equal([false, false, true], results);
        Assert.Equal(["final"], ouro.Requests.Select(request => JsonBody(request).GetProperty("query").GetString()));
        Assert.Single(viewModel.SearchMatches);
        Assert.Equal("final", viewModel.SearchQuery);
        Assert.False(viewModel.IsSearching);
    }

    [Fact]
    public void Markdown_formatter_preserves_structure_for_readable_winui_bubbles()
    {
        var input = """
            ## Daily Summary
            - Check **MCP** server `github`
            - Read [docs](https://ouroboros.bot)
            ```
            ouro status
            ```
            """;

        var formatted = OuroMarkdownFormatter.ToReadableText(input);

        Assert.Contains("DAILY SUMMARY", formatted);
        Assert.Contains("• Check MCP server github", formatted);
        Assert.Contains("• Read docs (https://ouroboros.bot)", formatted);
        Assert.Contains("    ouro status", formatted);
        Assert.DoesNotContain("```", formatted);
    }

    // Import v1 history

    [Fact]
    public async Task Bundle_migration_requires_the_person_and_a_destination()
    {
        var ouro = new FakeOuro();
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro));

        var empty = await Assert.ThrowsAsync<OuroDaemonException>(() => viewModel.MigrateBundleAsync(" ", OuroActor.Person));
        Assert.Contains("Choose a destination", empty.Message);
        var agent = await Assert.ThrowsAsync<InvalidOperationException>(() => viewModel.MigrateBundleAsync(@"C:\new\location", OuroActor.Agent));
        Assert.Contains("only be started by the person", agent.Message);
        Assert.Empty(ouro.Requests);
    }

    [Fact]
    public async Task Bundle_migration_shows_ouros_summary()
    {
        var ouro = new FakeOuro(new()
        {
            ["/v1/actions/migrate_bundle"] = """{"ok":true,"action":"migrate_bundle","result":"Imported 12 new record(s); 1 quarantined.","outcome":{"summary":"Imported v1 arc records."}}""",
        });
        const string bundle = @"C:\Users\me\AgentBundles\me.ouro";
        var viewModel = new OuroCompanionViewModel(CreateClient(ouro), bundlePath: bundle);

        await viewModel.MigrateBundleAsync(bundle, OuroActor.Person);

        Assert.Equal("/v1/actions/migrate_bundle", ouro.Requests[0].Path);
        Assert.Equal(bundle, JsonBody(ouro.Requests[0]).GetProperty("destination").GetString());
        Assert.Equal("Imported 12 new record(s); 1 quarantined.", viewModel.MigrationSummary);
    }

    // Helpers

    private static OuroDaemonClient CreateClient(HttpMessageHandler handler, int port = 4318, string token = "token") =>
        new(new HttpClient(handler) { Timeout = Timeout.InfiniteTimeSpan }, new Uri($"http://127.0.0.1:{port}"), token);

    private static HttpResponseMessage JsonResponse(string json, HttpStatusCode status = HttpStatusCode.OK) =>
        new(status) { Content = new StringContent(json, Encoding.UTF8, "application/json") };

    private static Task<HttpResponseMessage?> Respond(HttpRequestMessage request, string path, string json) =>
        Task.FromResult(request.RequestUri!.AbsolutePath == path ? JsonResponse(json) : null);

    private static JsonElement Json(string json) => JsonDocument.Parse(json).RootElement;

    private static JsonElement JsonBody(Recorded request) => Json(request.Body!);

    private static OuroEvent Event(string type, string data) => new(type, Json(data));

    private static async Task WaitUntil(Func<bool> condition, int timeoutSeconds = 10)
    {
        var deadline = DateTime.UtcNow.AddSeconds(timeoutSeconds);
        while (DateTime.UtcNow < deadline)
        {
            if (condition()) return;
            await Task.Delay(20);
        }
        Assert.Fail($"The condition didn't hold within {timeoutSeconds} seconds.");
    }

    private sealed record Recorded(HttpMethod Method, string Path, string? Authorization, string? Body);

    /// <summary>
    /// Answers like a live Ouro: <paramref name="handle"/> first, then the routes a refresh reads, then Ouro's 404 envelope.
    /// </summary>
    private sealed class FakeOuro(
        Dictionary<string, string>? overrides = null,
        Func<HttpRequestMessage, string?, CancellationToken, Task<HttpResponseMessage?>>? handle = null) : HttpMessageHandler
    {
        private readonly Dictionary<string, string> routes = LiveRoutes(overrides);
        private readonly List<Recorded> requests = [];

        public IReadOnlyList<Recorded> Requests
        {
            get
            {
                lock (requests) return [.. requests];
            }
        }

        protected override async Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
        {
            var body = request.Content is null ? null : await request.Content.ReadAsStringAsync(cancellationToken);
            lock (requests) requests.Add(new Recorded(request.Method, request.RequestUri!.AbsolutePath, request.Headers.Authorization?.ToString(), body));
            if (handle is not null && await handle(request, body, cancellationToken) is { } handled) return handled;
            return routes.TryGetValue(request.RequestUri.AbsolutePath, out var json)
                ? JsonResponse(json)
                : JsonResponse("""{"ok":false,"error":{"code":"not_found","message":"no route"}}""", HttpStatusCode.NotFound);
        }

        /// <summary>The live daemon's answers to the companion's refresh, as <c>ouro-daemon</c>'s Control API shapes them.</summary>
        private static Dictionary<string, string> LiveRoutes(Dictionary<string, string>? overrides)
        {
            var routes = new Dictionary<string, string>(StringComparer.Ordinal)
            {
                ["/v1/health"] = """{"ok":true,"status":"ok","engine":{"name":"ouroboros-v2","version":"2.0.0"},"agent":"companion","pid":42,"uptime_ms":3600000,"paused":false}""",
                ["/v1/status"] = """{"status":"ready","message":"Agent `companion` is ready.","agent":"companion","ready":true,"paused":false}""",
                ["/v1/conversations"] = """{"conversations":[]}""",
                ["/v1/obligations"] = """{"outward":[],"inner":[],"total":0}""",
                ["/v1/senses"] = """{"paused":false,"senses":[]}""",
                ["/v1/approvals"] = """{"approvals":[]}""",
            };
            foreach (var (path, json) in overrides ?? []) routes[path] = json;
            return routes;
        }
    }

    private sealed class TemporaryDirectory : IDisposable
    {
        public string Path { get; } = Directory.CreateDirectory(System.IO.Path.Combine(System.IO.Path.GetTempPath(), $"ouro-companion-{Guid.NewGuid():N}")).FullName;

        public void Dispose()
        {
            try
            {
                Directory.Delete(Path, recursive: true);
            }
            catch (IOException)
            {
                // A leftover temp folder isn't worth failing a test over.
            }
        }
    }
}
