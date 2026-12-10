using System.Net;
using System.Text;
using System.Text.Json;
using OuroCompanion.Core;
using Xunit;

namespace OuroCompanion.Core.Tests;

public sealed class ClientAndStateTests
{
    [Fact]
    public async Task Client_uses_bearer_auth_routes_and_message_wire_body()
    {
        var handler = new RecordingHandler(_ => JsonResponse("""{"id":"m-1","role":"person","text":"Hello"}"""));
        var client = CreateClient(handler);

        var message = await client.SendMessageAsync("chat/one", "Hello");

        Assert.Equal("m-1", message.Id);
        Assert.Equal(HttpMethod.Post, handler.Request!.Method);
        Assert.Equal("/v1/conversations/chat%2Fone/messages", handler.Request.RequestUri!.AbsolutePath);
        Assert.Equal("Bearer", handler.Request.Headers.Authorization!.Scheme);
        Assert.Equal("secret", handler.Request.Headers.Authorization.Parameter);
        Assert.Equal("""{"text":"Hello"}""", handler.Body);
    }

    [Fact]
    public async Task Approval_posts_decision_and_reviewed_digest()
    {
        var handler = new RecordingHandler(_ => JsonResponse("""{"id":"a1","title":"Review","digest":"d1"}"""));
        var client = CreateClient(handler);

        await client.DecideApprovalAsync("a1", new OuroApprovalDecision("approve", "d1"));

        Assert.Equal("/v1/approvals/a1/decide", handler.Request!.RequestUri!.AbsolutePath);
        Assert.Equal("""{"decision":"approve","digest":"d1"}""", handler.Body);
    }

    [Fact]
    public async Task Client_rejects_non_loopback_and_empty_credentials()
    {
        Assert.Throws<ArgumentException>(() => new OuroDaemonClient(new HttpClient(), new Uri("http://example.com:4318"), "token"));
        Assert.Throws<ArgumentException>(() => new OuroDaemonClient(new HttpClient(), new Uri("http://127.0.0.1:4318"), " "));
    }

    [Fact]
    public void Digest_guard_rejects_stale_checkpoint()
    {
        var approval = new OuroApproval("a1", "Review", "new-digest");

        var error = Assert.Throws<InvalidOperationException>(() => OuroActionGuard.EnsureDigest(approval, "old-digest"));

        Assert.Contains("Refresh approvals", error.Message);
    }

    [Fact]
    public void Consent_guard_requires_human_confirmation_and_person_only_initiation()
    {
        var consequential = OuroActions.All["decide_checkpoint"];
        var personOnly = OuroActions.All["migrate_bundle"];

        Assert.Throws<InvalidOperationException>(() => OuroActionGuard.EnsureAllowed(consequential, OuroActor.Person));
        OuroActionGuard.EnsureAllowed(consequential, OuroActor.Person, confirmed: true);
        Assert.Throws<InvalidOperationException>(() => OuroActionGuard.EnsureAllowed(personOnly, OuroActor.Agent));
        OuroActionGuard.EnsureAllowed(personOnly, OuroActor.Person);
    }

    [Fact]
    public async Task ViewModel_updates_only_after_sense_action_succeeds()
    {
        var handler = new RecordingHandler(request => request.RequestUri!.AbsolutePath switch
        {
            "/v1/health" => JsonResponse("""{"status":"ok"}"""),
            "/v1/status" => JsonResponse("""{"status":"ready"}"""),
            "/v1/conversations" => JsonResponse("[]"),
            "/v1/obligations" => JsonResponse("[]"),
            "/v1/senses" => JsonResponse("""[{"id":"mail","name":"Mail","status":"healthy","paused":false}]"""),
            "/v1/approvals" => JsonResponse("[]"),
            _ => JsonResponse("""{"result":{}}"""),
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(handler));
        await viewModel.RefreshAsync();
        var sense = viewModel.Senses.Single();

        await viewModel.SetSensePausedAsync(sense, true);

        Assert.True(viewModel.Senses.Single().Paused);
        Assert.Equal("/v1/actions/set_sense_paused", handler.Request!.RequestUri!.AbsolutePath);
        Assert.Equal("""{"senseId":"mail","paused":true}""", handler.Body);

        await viewModel.SetSensePausedAsync(viewModel.Senses.Single(), false);

        Assert.False(viewModel.Senses.Single().Paused);
        Assert.Equal("""{"senseId":"mail","paused":false}""", handler.Body);
    }

    [Fact]
    public async Task ViewModel_selects_a_valid_conversation_and_ignores_unknown_ids()
    {
        var handler = new RecordingHandler(request => request.RequestUri!.AbsolutePath switch
        {
            "/v1/health" => JsonResponse("""{"status":"ok"}"""),
            "/v1/status" => JsonResponse("""{"status":"ready"}"""),
            "/v1/conversations" => JsonResponse("""[{"id":"chat-1","title":"One"},{"id":"chat-2","title":"Two"}]"""),
            "/v1/obligations" => JsonResponse("[]"),
            "/v1/senses" => JsonResponse("[]"),
            "/v1/approvals" => JsonResponse("[]"),
            _ => JsonResponse("[]"),
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(handler));

        await viewModel.RefreshAsync();
        Assert.Equal("chat-1", viewModel.SelectedConversationId);

        viewModel.SelectedConversationId = "chat-2";
        Assert.Equal("chat-2", viewModel.SelectedConversationId);

        viewModel.SelectedConversationId = "unknown";
        Assert.Equal("chat-2", viewModel.SelectedConversationId);
    }

    [Fact]
    public void Composed_result_reads_ouro_tree_and_rejects_unknown_action()
    {
        var valid = JsonDocument.Parse("""{"structuredContent":{"ouro":{"version":"1.0","catalogId":"ouro-companion","tree":{"id":"root","component":"Text","props":{"text":"Hello"},"children":[{"id":"button","component":"ActionButton","props":{"action":"get_status"},"children":[]}]}}}}""").RootElement;
        var invalid = JsonDocument.Parse("""{"structuredContent":{"ouro":{"version":"1.0","catalogId":"ouro-companion","tree":{"id":"root","component":"ActionButton","props":{"action":"unlisted"},"children":[]}}}}""").RootElement;

        Assert.Equal("ouro-companion", new OuroComposedResult(valid).ReadOuroSurface()!.CatalogId);
        Assert.Throws<InvalidDataException>(() => new OuroComposedResult(invalid).ReadOuroSurface());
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

    [Fact]
    public async Task ViewModel_decides_only_the_current_reviewed_checkpoint_digest()
    {
        var handler = new RecordingHandler(request => request.RequestUri!.AbsolutePath switch
        {
            "/v1/health" => JsonResponse("""{"status":"ok"}"""),
            "/v1/status" => JsonResponse("""{"status":"ready"}"""),
            "/v1/conversations" => JsonResponse("[]"),
            "/v1/obligations" => JsonResponse("[]"),
            "/v1/senses" => JsonResponse("[]"),
            "/v1/approvals" => JsonResponse("""[{"id":"a1","title":"Review","digest":"current-digest"}]"""),
            "/v1/approvals/a1/decide" => JsonResponse("""{"accepted":true}"""),
            _ => JsonResponse("[]"),
        });
        var client = CreateClient(handler);
        var viewModel = new OuroCompanionViewModel(client);
        await viewModel.RefreshAsync();
        var approval = Assert.Single(viewModel.Approvals);

        await Assert.ThrowsAsync<InvalidOperationException>(() =>
            viewModel.DecideApprovalAsync(approval, "stale-digest", "approve", confirmed: true));
        Assert.Equal("/v1/approvals", handler.Request!.RequestUri!.AbsolutePath);

        await viewModel.DecideApprovalAsync(approval, "current-digest", "approve", confirmed: true);

        Assert.Equal("/v1/approvals/a1/decide", handler.Request!.RequestUri!.AbsolutePath);
        Assert.Equal("""{"decision":"approve","digest":"current-digest"}""", handler.Body);
        Assert.Empty(viewModel.Approvals);
    }

    [Fact]
    public async Task Client_decodes_live_daemon_envelope_responses()
    {
        var handler = new RecordingHandler(request => request.RequestUri!.AbsolutePath switch
        {
            "/v1/health" => JsonResponse("""{"ok":true,"status":"ok","agent":"companion","paused":false}"""),
            "/v1/status" => JsonResponse("""{"status":"ready","message":"Agent companion is ready","ready":true}"""),
            "/v1/conversations" => JsonResponse("""{"conversations":[{"id":"c1","title":"c1","preview":"hi","unread":false,"messages":[]}]}"""),
            "/v1/obligations" => JsonResponse("""{"outward":[{"id":"o1","title":"Follow up","status":"pending"}],"inner":[{"id":"o2","title":"Consolidate","status":"open"}],"total":2}"""),
            "/v1/senses" => JsonResponse("""{"paused":false,"senses":[{"id":"teams","name":"teams","status":"configured","paused":false}]}"""),
            "/v1/approvals" => JsonResponse("""{"approvals":[{"id":"cp-1","checkpoint_id":"cp-1","title":"Approve send","digest":"d1","summary":"Run send"}]}"""),
            _ => JsonResponse("""{}"""),
        });
        var viewModel = new OuroCompanionViewModel(CreateClient(handler));

        await viewModel.RefreshAsync();

        Assert.Equal("ok", viewModel.Health!.Status);
        Assert.Equal("ready", viewModel.Status!.Status);
        Assert.Single(viewModel.Conversations);
        Assert.Equal(2, viewModel.Obligations.Count);
        Assert.Single(viewModel.Senses);
        Assert.Single(viewModel.Approvals);
    }

    [Fact]
    public async Task Refresh_decodes_v2_alpha5_status_and_handles_missing_bundle_gracefully()
    {
        var handler = new RecordingHandler(request => request.RequestUri!.AbsolutePath switch
        {
            "/v1/health" => JsonResponse("""{"ok":true,"status":"ok","agent":"companion"}"""),
            "/v1/status" => JsonResponse("""
                {
                  "status":"ready",
                  "message":"Agent `companion` is ready (0 pending approval(s), 0 running job(s)).",
                  "engine":{"name":"ouroboros-v2","version":"2.0.0-alpha.5"},
                  "agent":"companion",
                  "ready":true,
                  "paused":false,
                  "lanes_complete":{"outward":true,"inner":true},
                  "skills_count":4,
                  "plugins_count":1,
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
                """),
            "/v1/bundle" => new HttpResponseMessage(HttpStatusCode.NotFound) { Content = new StringContent("""{"ok":false,"error":{"code":"not_found"}}""", Encoding.UTF8, "application/json") },
            "/v1/conversations" => JsonResponse("""{"conversations":[]}"""),
            "/v1/obligations" => JsonResponse("""{"outward":[{"id":"o1","title":"Reply to Ari","status":"open"}],"inner":[{"id":"o2","title":"Consolidate diary","status":"pending"}],"total":2}"""),
            "/v1/senses" => JsonResponse("""{"paused":false,"senses":[]}"""),
            "/v1/approvals" => JsonResponse("""{"approvals":[]}"""),
            _ => JsonResponse("""{}"""),
        });

        var viewModel = new OuroCompanionViewModel(CreateClient(handler));
        await viewModel.RefreshAsync();

        Assert.Null(viewModel.Error);
        Assert.True(viewModel.BundleUnavailable);
        Assert.Equal("2.0.0-alpha.5", viewModel.EngineVersion);
        Assert.Equal(4, viewModel.SkillsCount);
        Assert.Equal(2, viewModel.McpServers!.Configured);
        Assert.Equal(1, viewModel.McpServers.Connected);
        Assert.Equal(1, viewModel.McpServers.Failed);
        Assert.Equal(2, viewModel.McpServers.Servers!.Count);
        Assert.Equal(12, viewModel.McpServers.Servers[0].ToolsCount);
        Assert.Single(viewModel.McpServers.Diagnostics!);
        Assert.Equal(2, viewModel.ObligationsCount);
        Assert.Equal("outward", viewModel.Obligations[0].Lane);
        Assert.Equal("inner", viewModel.Obligations[1].Lane);
        Assert.Equal(3, viewModel.HabitsCount);
        Assert.Equal(2, viewModel.ScheduledTasksCount);
        Assert.Equal(5, viewModel.EpisodesCount);
        Assert.Equal(2, viewModel.CaresCount);
        Assert.Empty(viewModel.Habits);
    }

    [Fact]
    public async Task Refresh_decodes_v2_alpha6_bundle_lanes_skills_and_continuity_items()
    {
        var handler = new RecordingHandler(request => request.RequestUri!.AbsolutePath switch
        {
            "/v1/health" => JsonResponse("""{"status":"ok"}"""),
            "/v1/status" => JsonResponse("""{"status":"ready","engine":{"name":"ouroboros-v2","version":"2.0.0-alpha.6"},"skills_count":2}"""),
            "/v1/bundle" => JsonResponse("""
                {
                  "agent":"companion",
                  "engine_marker":"v2",
                  "lanes":{
                    "outward":{"provider":"anthropic","model":"claude-sonnet-4","effort":"medium","thinking":true,"complete":true},
                    "inner":{"provider":"anthropic","model":"claude-haiku-4","effort":"low","thinking":false,"complete":true}
                  },
                  "skills":["skill-management",{"name":"calendar","description":"Manage calendar events"}],
                  "plugins":[{"name":"core","version":"1.2.0","skills":["calendar"],"mcp_servers":["github"]}],
                  "habits":[{"id":"h1","title":"Morning briefing","cadence":"daily","status":"active","last_run":"2026-12-10T08:00:00Z"},"Evening check-in"],
                  "scheduled_tasks":[{"id":"st1","title":"Send weekly summary","schedule":"0 9 * * 1","status":"scheduled"}]
                }
                """),
            "/v1/conversations" => JsonResponse("""{"conversations":[]}"""),
            "/v1/obligations" => JsonResponse("""
                {
                  "outward":[{"id":"o1","title":"Draft memo","status":"open"}],
                  "inner":[],
                  "episodes":[{"id":"ep1","title":"Shipped alpha.5","summary":"Completed release verification"}],
                  "cares":[{"id":"c1","title":"Ari's launch prep","status":"active"}]
                }
                """),
            "/v1/senses" => JsonResponse("""{"senses":[]}"""),
            "/v1/approvals" => JsonResponse("""{"approvals":[]}"""),
            _ => JsonResponse("""{}"""),
        });

        var viewModel = new OuroCompanionViewModel(CreateClient(handler));
        await viewModel.RefreshAsync();

        Assert.False(viewModel.BundleUnavailable);
        Assert.Equal("claude-sonnet-4", viewModel.EffectiveLanes!.Outward!.Model);
        Assert.Equal("medium", viewModel.EffectiveLanes.Outward.Effort);
        Assert.Equal("claude-haiku-4", viewModel.EffectiveLanes.Inner!.Model);
        Assert.Equal(2, viewModel.Skills.Count);
        Assert.Equal("skill-management", viewModel.Skills[0].Name);
        Assert.Equal("Manage calendar events", viewModel.Skills[1].Description);
        Assert.Single(viewModel.Plugins);
        Assert.Equal(2, viewModel.Habits.Count);
        Assert.Equal("daily", viewModel.Habits[0].Schedule);
        Assert.Equal("Evening check-in", viewModel.Habits[1].Title);
        Assert.Single(viewModel.ScheduledTasks);
        Assert.Equal("0 9 * * 1", viewModel.ScheduledTasks[0].Schedule);
        Assert.Single(viewModel.Episodes);
        Assert.Single(viewModel.Cares);
    }

    [Fact]
    public async Task Search_uses_v1_search_and_falls_back_to_action_on_404_only()
    {
        var requests = new List<string>();
        var fallbackHandler = new RecordingHandler(request =>
        {
            requests.Add($"{request.Method} {request.RequestUri!.PathAndQuery}");
            return request.RequestUri.AbsolutePath switch
            {
                "/v1/search" => new HttpResponseMessage(HttpStatusCode.NotFound) { Content = new StringContent("""{"ok":false}""", Encoding.UTF8, "application/json") },
                "/v1/actions/search" => JsonResponse("""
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
                    """),
                _ => JsonResponse("""{}"""),
            };
        });

        var viewModel = new OuroCompanionViewModel(CreateClient(fallbackHandler));
        await viewModel.SearchAsync("launch");

        Assert.Equal(["GET /v1/search?q=launch", "POST /v1/actions/search"], requests);
        Assert.Null(viewModel.SearchError);
        Assert.True(viewModel.SearchTruncated);
        Assert.Equal(4, viewModel.SearchMatches.Count);
        Assert.Equal("diary", viewModel.SearchMatches[0].Category);
        Assert.Equal(12, viewModel.SearchMatches[0].Line);
        Assert.Equal("notes", viewModel.SearchMatches[1].Category);
        Assert.Equal("obligations", viewModel.SearchMatches[2].Category);
        Assert.Equal("episodes", viewModel.SearchMatches[3].Category);

        // Non-404 errors must NOT fall back to /v1/actions/search
        var errorRequests = new List<string>();
        var errorHandler = new RecordingHandler(request =>
        {
            errorRequests.Add(request.RequestUri!.AbsolutePath);
            return new HttpResponseMessage(HttpStatusCode.InternalServerError) { Content = new StringContent("boom", Encoding.UTF8, "text/plain") };
        });
        var errorVm = new OuroCompanionViewModel(CreateClient(errorHandler));
        await errorVm.SearchAsync("launch");

        Assert.Equal(["/v1/search"], errorRequests);
        Assert.NotNull(errorVm.SearchError);
        Assert.Empty(errorVm.SearchMatches);

        // Empty query clears results cleanly
        await viewModel.SearchAsync("   ");
        Assert.Empty(viewModel.SearchMatches);
        Assert.False(viewModel.SearchTruncated);
        Assert.Null(viewModel.SearchError);
    }

    [Fact]
    public async Task Streaming_events_update_in_place_reconcile_completion_and_handle_attachments()
    {
        const string tinyPngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2ZkAAAAASUVORK5CYII=";
        var handler = new RecordingHandler(request => request.RequestUri!.AbsolutePath switch
        {
            "/v1/health" => JsonResponse("""{"status":"ok"}"""),
            "/v1/status" => JsonResponse("""{"status":"ready"}"""),
            "/v1/bundle" => new HttpResponseMessage(HttpStatusCode.NotFound),
            "/v1/conversations" => JsonResponse($$"""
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
                """),
            "/v1/obligations" => JsonResponse("""{"outward":[],"inner":[]}"""),
            "/v1/senses" => JsonResponse("""{"senses":[]}"""),
            "/v1/approvals" => JsonResponse("""{"approvals":[]}"""),
            _ => JsonResponse("""{}"""),
        });

        var viewModel = new OuroCompanionViewModel(CreateClient(handler));
        await viewModel.RefreshAsync();

        var existingMsg = Assert.Single(viewModel.MessagesForConversation("c1"));
        var att = Assert.Single(existingMsg.Attachments!);
        Assert.True(att.IsImage);
        Assert.Equal("Home view", att.DisplayLabel);
        Assert.True(att.TryDecodeImageBytes(out var bytes));
        Assert.True(bytes.Length > 0);

        // Streaming turn updates in place with a stable message ID
        viewModel.ApplyEvent(new OuroEvent("turn_started", JsonDocument.Parse("""{"session":"c1"}""").RootElement));
        Assert.True(viewModel.IsConversationStreaming("c1"));
        var streamStart = viewModel.MessagesForConversation("c1").Last();
        Assert.True(streamStart.IsStreaming);
        Assert.Equal("stream-c1", streamStart.Id);

        viewModel.ApplyEvent(new OuroEvent("turn_delta", JsonDocument.Parse("""{"session":"c1","delta":"Hello "}""").RootElement));
        viewModel.ApplyEvent(new OuroEvent("turn_delta", JsonDocument.Parse("""{"session":"c1","delta":"world!"}""").RootElement));
        var streamMid = viewModel.MessagesForConversation("c1").Last();
        Assert.Equal("stream-c1", streamMid.Id);
        Assert.Equal("Hello world!", streamMid.Text);
        Assert.Equal(2, viewModel.MessagesForConversation("c1").Count);

        // Completion finalizes cleanly without duplicating
        viewModel.ApplyEvent(new OuroEvent("turn_completed", JsonDocument.Parse("""{"id":"done-1","session":"c1","role":"assistant","text":"Hello world!"}""").RootElement));
        Assert.False(viewModel.IsConversationStreaming("c1"));
        Assert.Equal(2, viewModel.MessagesForConversation("c1").Count);
        Assert.Equal("done-1", viewModel.MessagesForConversation("c1").Last().Id);

        // Background conversation completion sets unread; selecting it clears unread
        viewModel.ApplyEvent(new OuroEvent("turn_completed", JsonDocument.Parse("""{"id":"bg-1","session":"c2","role":"assistant","text":"Ping"}""").RootElement));
        Assert.True(viewModel.Conversations.Single(c => c.Id == "c2").Unread);
        viewModel.SelectedConversationId = "c2";
        Assert.False(viewModel.Conversations.Single(c => c.Id == "c2").Unread);

        // Approval required clears any active stream and signals approval refresh
        viewModel.ApplyEvent(new OuroEvent("turn_started", JsonDocument.Parse("""{"session":"c2"}""").RootElement));
        var effect = viewModel.ApplyEvent(new OuroEvent("approval_required", JsonDocument.Parse("""{"session":"c2"}""").RootElement));
        Assert.False(viewModel.IsConversationStreaming("c2"));
        Assert.True(effect.RefreshApprovals);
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

    [Fact]
    public async Task Debounced_search_cancels_overlapping_keystrokes_without_disposal_errors()
    {
        var calls = new List<string>();
        var handler = new RecordingHandler(request =>
        {
            calls.Add(request.RequestUri!.Query);
            return JsonResponse("""{"query":"final","matches":[{"source":"desk/diary/today.md","line":1,"snippet":"final match"}],"truncated":false}""");
        });

        var viewModel = new OuroCompanionViewModel(CreateClient(handler));
        var first = viewModel.SearchDebouncedAsync("f", delayMilliseconds: 80);
        var second = viewModel.SearchDebouncedAsync("fi", delayMilliseconds: 80);
        var third = viewModel.SearchDebouncedAsync("final", delayMilliseconds: 20);

        var results = await Task.WhenAll(first, second, third);

        Assert.False(results[0]);
        Assert.False(results[1]);
        Assert.True(results[2]);
        Assert.Equal(["?q=final"], calls);
        Assert.Single(viewModel.SearchMatches);
        Assert.Equal("final", viewModel.SearchQuery);
        Assert.False(viewModel.IsSearching);
    }

    private static OuroDaemonClient CreateClient(HttpMessageHandler handler) =>
        new(new HttpClient(handler), new Uri("http://127.0.0.1:4318"), "secret");

    private static HttpResponseMessage JsonResponse(string json) =>
        new(HttpStatusCode.OK) { Content = new StringContent(json, Encoding.UTF8, "application/json") };

    private sealed class RecordingHandler(Func<HttpRequestMessage, HttpResponseMessage> respond) : HttpMessageHandler
    {
        public HttpRequestMessage? Request { get; private set; }
        public string? Body { get; private set; }

        protected override async Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
        {
            Request = request;
            Body = request.Content is null ? null : await request.Content.ReadAsStringAsync(cancellationToken);
            return respond(request);
        }
    }
}
