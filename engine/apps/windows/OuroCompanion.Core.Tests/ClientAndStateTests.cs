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
