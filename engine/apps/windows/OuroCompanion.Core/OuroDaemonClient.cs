using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Net.WebSockets;
using System.Runtime.CompilerServices;
using System.Text.Json;

namespace OuroCompanion.Core;

/// <summary>
/// Talks to one running Ouro over its loopback Control API. Every failure surfaces as an <see cref="OuroDaemonException"/>
/// in words a person can act on; cancelling the caller's token surfaces as <see cref="OperationCanceledException"/>.
/// </summary>
public sealed class OuroDaemonClient
{
    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web);
    private readonly HttpClient http;
    private readonly string token;

    /// <summary>How long a read waits; Ouro's own client waits as long.</summary>
    public static TimeSpan ReadTimeout { get; } = TimeSpan.FromSeconds(30);

    /// <summary>How long a turn, decision or action waits: Ouro answers these only when the turn ends.</summary>
    public static TimeSpan TurnTimeout { get; } = TimeSpan.FromMinutes(5);

    /// <param name="httpClient">
    /// Shared client. Give it <see cref="Timeout.InfiniteTimeSpan"/>: each request sets its own wait, and a turn can take minutes.
    /// </param>
    public OuroDaemonClient(HttpClient httpClient, Uri baseUri, string bearerToken)
    {
        if (!IsLoopback(baseUri))
            throw new ArgumentException("Use Ouro's loopback address, such as http://127.0.0.1:52011. The companion never connects anywhere else.", nameof(baseUri));
        if (string.IsNullOrWhiteSpace(bearerToken))
            throw new ArgumentException("An access token is required. Ouro writes it to its bundle's state\\daemon.json when it starts.", nameof(bearerToken));
        http = httpClient;
        BaseUri = baseUri;
        token = bearerToken;
    }

    public Uri BaseUri { get; }

    /// <summary><c>host:port</c>, as people see it in errors.</summary>
    public string Address => $"{BaseUri.Host}:{BaseUri.Port}";

    /// <summary>True for <c>http://</c> on this PC's loopback with a port and nothing else.</summary>
    public static bool IsLoopback(Uri uri) =>
        uri.IsAbsoluteUri &&
        uri.Scheme == Uri.UriSchemeHttp &&
        !uri.IsDefaultPort &&
        uri.UserInfo.Length == 0 &&
        uri.AbsolutePath == "/" &&
        uri.Query.Length == 0 &&
        uri.Fragment.Length == 0 &&
        uri.Host.ToLowerInvariant() is "127.0.0.1" or "localhost" or "[::1]";

    /// <summary>Whether <paramref name="other"/> talks to the same running Ouro with the same token.</summary>
    public bool IsSameDaemon(OuroDaemonClient other) =>
        BaseUri == other.BaseUri && StringComparer.Ordinal.Equals(token, other.token);

    public async Task<OuroHealth> GetHealthAsync(CancellationToken cancellationToken = default)
    {
        var health = Decode<OuroHealth>(await GetRawAsync("v1/health", cancellationToken).ConfigureAwait(false), "v1/health");
        return health.Status is null ? throw ShapeError("v1/health") : health;
    }

    public async Task<OuroStatus> GetStatusAsync(CancellationToken cancellationToken = default)
    {
        var status = Decode<OuroStatus>(await GetRawAsync("v1/status", cancellationToken).ConfigureAwait(false), "v1/status");
        return status.Status is null ? throw ShapeError("v1/status") : status;
    }

    /// <summary>Conversations with something to read, most recent first, as Mail and Messages list them.</summary>
    public async Task<IReadOnlyList<OuroConversation>> GetConversationsAsync(CancellationToken cancellationToken = default)
    {
        using var document = Parse(await GetRawAsync("v1/conversations", cancellationToken).ConfigureAwait(false), "v1/conversations");
        var raw = document.RootElement;
        var target = OuroJson.Arr(raw, "conversations") ?? raw;
        if (target.ValueKind != JsonValueKind.Array)
            throw OuroDaemonException.InvalidResponse("Ouro's conversation list wasn't in the shape the companion expects. Update Ouro and the companion together.");

        var conversations = new List<OuroConversation>();
        foreach (var item in target.EnumerateArray())
        {
            if (OuroJson.Str(item, "id") is not { Length: > 0 } id)
                throw OuroDaemonException.InvalidResponse("A conversation in Ouro's list had no id. Update Ouro and the companion together.");
            List<OuroMessage>? messages = null;
            if (OuroJson.Arr(item, "messages") is { } messageValues)
            {
                // Tool calls and tool results carry no text; the person reads the words and the pictures.
                messages = messageValues.EnumerateArray()
                    .Select((message, index) => ParseMessage(message, $"{id}-m-{index}"))
                    .Where(message => message.HasContent)
                    .ToList();
            }
            conversations.Add(new OuroConversation(
                id,
                OuroJson.Str(item, "title") ?? id,
                OuroJson.Str(item, "preview") ?? OuroJson.Str(item, "last_preview"),
                OuroJson.Bool(item, "unread") ?? false,
                messages,
                OuroJson.FromUnixMs(OuroJson.Long(item, "updated_at_ms"))));
        }
        // OrderByDescending is stable, so conversations Ouro doesn't date keep its order, after the dated ones.
        return conversations
            .OrderByDescending(conversation => conversation.UpdatedAt.HasValue)
            .ThenByDescending(conversation => conversation.UpdatedAt)
            .ToList();
    }

    public async Task<OuroContinuitySnapshot> GetContinuityAsync(CancellationToken cancellationToken = default)
    {
        using var document = Parse(await GetRawAsync("v1/obligations", cancellationToken).ConfigureAwait(false), "v1/obligations");
        var raw = document.RootElement;
        if (raw.ValueKind == JsonValueKind.Object)
        {
            var obligations = new List<OuroObligation>();
            if (OuroJson.Arr(raw, "outward") is { } outward) obligations.AddRange(ParseObligations(outward, "outward"));
            if (OuroJson.Arr(raw, "inner") is { } inner) obligations.AddRange(ParseObligations(inner, "inner"));
            if (obligations.Count == 0 && OuroJson.Arr(raw, "obligations") is { } flat) obligations.AddRange(ParseObligations(flat, null));

            var scheduled = ReadContinuityList(raw, "scheduled_tasks", "scheduled_task");
            if (scheduled.Count == 0) scheduled = ReadContinuityList(raw, "scheduledTasks", "scheduled_task");
            return new OuroContinuitySnapshot(
                obligations,
                ReadContinuityList(raw, "habits", "habit"),
                scheduled,
                ReadContinuityList(raw, "episodes", "episode"),
                OuroJson.Obj(raw, "cares_page") is { } page
                    ? new OuroCaresPage(OuroJson.Str(page, "text"), OuroJson.Str(page, "error"))
                    : new OuroCaresPage());
        }
        if (raw.ValueKind == JsonValueKind.Array)
            return new OuroContinuitySnapshot(ParseObligations(raw, null), [], [], [], new OuroCaresPage());
        throw OuroDaemonException.InvalidResponse("Ouro's obligations weren't in the shape the companion expects. Update Ouro and the companion together.");
    }

    public async Task<IReadOnlyList<OuroObligation>> GetObligationsAsync(CancellationToken cancellationToken = default) =>
        (await GetContinuityAsync(cancellationToken).ConfigureAwait(false)).Obligations;

    /// <summary>Searches the diary, notes and arc records through the declared <c>search</c> action (<c>POST /v1/actions/search</c>).</summary>
    public async Task<OuroSearchResponse> SearchAsync(string query, CancellationToken cancellationToken = default)
    {
        var trimmed = (query ?? "").Trim();
        if (trimmed.Length == 0) return new OuroSearchResponse("", [], false);
        var content = await SendRawAsync(HttpMethod.Post, "v1/actions/search", new Dictionary<string, string> { ["query"] = trimmed }, ReadTimeout, cancellationToken).ConfigureAwait(false);
        using var document = Parse(content, "v1/actions/search");
        return ParseSearchResponse(document.RootElement, trimmed);
    }

    public async Task<IReadOnlyList<OuroSense>> GetSensesAsync(CancellationToken cancellationToken = default)
    {
        using var document = Parse(await GetRawAsync("v1/senses", cancellationToken).ConfigureAwait(false), "v1/senses");
        var raw = document.RootElement;
        var target = OuroJson.Arr(raw, "senses") ?? raw;
        if (target.ValueKind != JsonValueKind.Array) throw ShapeError("v1/senses");
        var senses = new List<OuroSense>();
        foreach (var item in target.EnumerateArray())
        {
            if (OuroJson.Str(item, "id") is not { Length: > 0 } id) throw ShapeError("v1/senses");
            OuroSenseHealth? health = null;
            if (OuroJson.Obj(item, "health") is { } healthObject)
                health = new OuroSenseHealth(OuroJson.Str(healthObject, "status") ?? "unknown", OuroJson.Str(healthObject, "detail"));
            senses.Add(new OuroSense(
                id,
                OuroJson.Str(item, "name") ?? id,
                OuroJson.Str(item, "status") ?? "unknown",
                OuroJson.Bool(item, "paused") ?? false,
                OuroJson.Bool(item, "enabled") ?? true,
                OuroJson.Bool(item, "connected") ?? false,
                health));
        }
        return senses;
    }

    public async Task<IReadOnlyList<OuroApproval>> GetApprovalsAsync(CancellationToken cancellationToken = default)
    {
        using var document = Parse(await GetRawAsync("v1/approvals", cancellationToken).ConfigureAwait(false), "v1/approvals");
        var raw = document.RootElement;
        var target = OuroJson.Arr(raw, "approvals") ?? raw;
        if (target.ValueKind != JsonValueKind.Array) throw ShapeError("v1/approvals");
        var approvals = new List<OuroApproval>();
        foreach (var item in target.EnumerateArray())
        {
            // A checkpoint can only be decided with its id and the digest the person reviewed.
            if (OuroJson.Str(item, "id") is not { Length: > 0 } id || OuroJson.Str(item, "digest") is not { Length: > 0 } digest)
                throw ShapeError("v1/approvals");
            var tool = OuroJson.Str(item, "tool");
            approvals.Add(new OuroApproval(
                id,
                OuroJson.Str(item, "title") ?? tool ?? id,
                digest,
                OuroJson.Str(item, "summary"),
                tool,
                OuroJson.Str(item, "session_id"),
                OuroJson.Long(item, "expires_at_ms"),
                OuroJson.Str(item, "checkpoint_id"),
                OuroJson.Str(item, "min_approver_trust")));
        }
        return approvals;
    }

    public async Task<JsonElement> GetComposedViewAsync(string view, CancellationToken cancellationToken = default)
    {
        var path = $"v1/composed-ui/{Segment(view)}";
        using var document = Parse(await GetRawAsync(path, cancellationToken).ConfigureAwait(false), path);
        return document.RootElement.Clone();
    }

    /// <summary>
    /// Runs one turn in the conversation and returns when Ouro finishes it. <paramref name="inboundKey"/> comes back as
    /// the reply's id, here and on the <c>turn_completed</c> event, so the two are one message.
    /// </summary>
    public async Task<OuroTurnResult> SendMessageAsync(string conversationId, string text, string inboundKey, CancellationToken cancellationToken = default)
    {
        if (string.IsNullOrWhiteSpace(text)) throw OuroDaemonException.InvalidConfiguration("Write a message before sending.");
        var path = $"v1/conversations/{Segment(conversationId)}/messages";
        var body = new Dictionary<string, string> { ["text"] = text, ["inbound_key"] = inboundKey };
        using var document = Parse(await SendRawAsync(HttpMethod.Post, path, body, TurnTimeout, cancellationToken).ConfigureAwait(false), path);
        return OuroTurnResult.Parse(document.RootElement);
    }

    /// <summary>Decides a checkpoint with the digest the person reviewed; Ouro resumes the turn and returns its result.</summary>
    public async Task<OuroTurnResult> DecideApprovalAsync(string approvalId, OuroApprovalDecision decision, CancellationToken cancellationToken = default)
    {
        var path = $"v1/approvals/{Segment(approvalId)}/decide";
        using var document = Parse(await SendRawAsync(HttpMethod.Post, path, decision, TurnTimeout, cancellationToken).ConfigureAwait(false), path);
        return OuroTurnResult.Parse(document.RootElement);
    }

    /// <summary>Runs Ouro's read-only <c>doctor</c> check, which carries the iMessage sense's own health when Ouro can reach it.</summary>
    public async Task<OuroDoctorReport> DoctorAsync(CancellationToken cancellationToken = default)
    {
        const string path = "v1/actions/doctor";
        using var document = Parse(await SendRawAsync(HttpMethod.Post, path, new Dictionary<string, string>(), ReadTimeout, cancellationToken).ConfigureAwait(false), path);
        var outer = document.RootElement;
        if (outer.ValueKind != JsonValueKind.Object)
            throw OuroDaemonException.InvalidResponse("Ouro's doctor report wasn't in the shape the companion expects. Update Ouro and the companion together.");
        var data = OuroJson.Obj(outer, "data") ?? outer;
        var imessage = OuroJson.Obj(data, "imessage_health") is { } health ? OuroIMessageHealth.Parse(health) : null;
        var diagnostics = new List<OuroDiagnostic>();
        if (OuroJson.Arr(data, "diagnostics") is { } items)
        {
            foreach (var item in items.EnumerateArray())
            {
                if (OuroDiagnostic.Parse(item) is { } diagnostic) diagnostics.Add(diagnostic);
            }
        }
        // OrderBy is stable: findings of one severity keep Ouro's order.
        var ordered = diagnostics.OrderBy(diagnostic => diagnostic.Severity switch
        {
            "error" => 0,
            "warning" => 1,
            "info" => 2,
            _ => 3,
        }).ToList();
        return new OuroDoctorReport(OuroJson.Bool(data, "ok") ?? false, imessage, ordered);
    }

    public async Task<JsonElement> InvokeActionAsync(string name, object input, CancellationToken cancellationToken = default)
    {
        var path = $"v1/actions/{Segment(name)}";
        using var document = Parse(await SendRawAsync(HttpMethod.Post, path, input, TurnTimeout, cancellationToken).ConfigureAwait(false), path);
        return document.RootElement.Clone();
    }

    /// <summary>Ouro's live events (<c>WS /v1/events</c>) until the caller cancels or Ouro closes the stream.</summary>
    public async IAsyncEnumerable<OuroEvent> ReadEventsAsync([EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        using var socket = new ClientWebSocket();
        socket.Options.SetRequestHeader("Authorization", $"Bearer {token}");
        try
        {
            await socket.ConnectAsync(new UriBuilder(BaseUri) { Scheme = "ws", Path = "/v1/events" }.Uri, cancellationToken).ConfigureAwait(false);
        }
        catch (Exception error) when (error is WebSocketException or HttpRequestException or IOException)
        {
            throw OuroDaemonException.Unreachable(Address, error);
        }
        var buffer = new byte[16 * 1024];
        while (socket.State == WebSocketState.Open && !cancellationToken.IsCancellationRequested)
        {
            var frame = await ReceiveFrameAsync(socket, buffer, cancellationToken).ConfigureAwait(false);
            if (frame is null) yield break;
            OuroEvent? item;
            try
            {
                item = JsonSerializer.Deserialize<OuroEvent>(frame, JsonOptions);
            }
            catch (JsonException error)
            {
                throw OuroDaemonException.InvalidResponse("Ouro sent an event the companion can't read. Update Ouro and the companion together.", error);
            }
            if (item?.Type is null)
                throw OuroDaemonException.InvalidResponse("Ouro sent an event the companion can't read. Update Ouro and the companion together.");
            yield return item;
        }
    }

    /// <summary>One whole event frame, or null when Ouro closed the stream.</summary>
    private async Task<byte[]?> ReceiveFrameAsync(ClientWebSocket socket, byte[] buffer, CancellationToken cancellationToken)
    {
        using var message = new MemoryStream();
        try
        {
            WebSocketReceiveResult result;
            do
            {
                result = await socket.ReceiveAsync(buffer, cancellationToken).ConfigureAwait(false);
                if (result.MessageType == WebSocketMessageType.Close) return null;
                message.Write(buffer, 0, result.Count);
            } while (!result.EndOfMessage);
        }
        catch (Exception error) when (error is WebSocketException or IOException)
        {
            throw OuroDaemonException.Unreachable(Address, error);
        }
        return message.ToArray();
    }

    internal static OuroMessage ParseMessage(JsonElement el, string fallbackId)
    {
        var id = OuroJson.Str(el, "id") ?? OuroJson.Str(el, "inbound_key") ?? fallbackId;
        var attachments = ParseAttachments(el, id);
        return new OuroMessage(
            id,
            OuroJson.Str(el, "role") ?? "assistant",
            OuroJson.Str(el, "text") ?? OuroJson.Str(el, "message") ?? "",
            OuroJson.Date(el, "createdAt") ?? OuroJson.Date(el, "created_at"),
            attachments.Count > 0 ? attachments : null);
    }

    internal static List<OuroMediaAttachment> ParseAttachments(JsonElement el, string messageId)
    {
        var list = new List<OuroMediaAttachment>();
        if (el.ValueKind != JsonValueKind.Object) return list;

        void ExtractFromArray(JsonElement? array, bool requireMediaType)
        {
            if (array is not { } items) return;
            var index = 0;
            foreach (var item in items.EnumerateArray())
            {
                if (item.ValueKind != JsonValueKind.Object) continue;
                var type = OuroJson.Str(item, "type")?.ToLowerInvariant();
                if (requireMediaType && type is not ("media" or "image" or "image_url")) continue;
                var mime = OuroJson.Str(item, "mime_type") ?? OuroJson.Str(item, "mimeType") ?? OuroJson.Str(item, "media_type") ?? "application/octet-stream";
                var handle = OuroJson.Str(item, "handle") ?? OuroJson.Str(item, "url") ?? OuroJson.Str(item, "id") ?? "";
                var dataUrl = OuroJson.Str(item, "data_url") ?? OuroJson.Str(item, "dataUrl");
                if (dataUrl is null && OuroJson.Str(item, "base64") is { Length: > 0 } base64) dataUrl = $"data:{mime};base64,{base64}";
                if (dataUrl is null && handle.StartsWith("data:", StringComparison.OrdinalIgnoreCase)) dataUrl = handle;
                list.Add(new OuroMediaAttachment(
                    OuroJson.Str(item, "id") ?? $"{messageId}-att-{index}",
                    handle,
                    mime,
                    OuroJson.Str(item, "alt_text") ?? OuroJson.Str(item, "altText") ?? OuroJson.Str(item, "alt"),
                    dataUrl,
                    OuroJson.Str(item, "filename") ?? OuroJson.Str(item, "name")));
                index++;
            }
        }

        ExtractFromArray(OuroJson.Arr(el, "attachments"), requireMediaType: false);
        ExtractFromArray(OuroJson.Arr(el, "media"), requireMediaType: false);
        ExtractFromArray(OuroJson.Arr(el, "content"), requireMediaType: true);
        ExtractFromArray(OuroJson.Arr(el, "blocks"), requireMediaType: true);
        return list;
    }

    private static List<OuroObligation> ParseObligations(JsonElement array, string? defaultLane)
    {
        var items = new List<OuroObligation>();
        var index = 0;
        foreach (var item in array.EnumerateArray())
        {
            index++;
            if (item.ValueKind != JsonValueKind.Object) continue;
            var body = OuroJson.Obj(item, "body");
            var id = OuroJson.Str(item, "id") ?? $"obligation-{defaultLane ?? "all"}-{index}";
            var title = OuroJson.Str(item, "title") ?? OuroJson.Str(item, "summary")
                ?? (body is { } b ? OuroJson.Str(b, "title") ?? OuroJson.Str(b, "summary") : null)
                ?? id;
            var status = OuroJson.Str(item, "status") ?? (body is { } s ? OuroJson.Str(s, "status") : null);
            var dueAt = OuroJson.Date(item, "dueAt") ?? OuroJson.Date(item, "due_at")
                ?? (body is { } d ? OuroJson.Date(d, "dueAt") ?? OuroJson.Date(d, "due_at") : null);
            items.Add(new OuroObligation(id, title, status, dueAt, OuroJson.Str(item, "lane") ?? defaultLane));
        }
        return items;
    }

    private static List<OuroContinuityItem> ReadContinuityList(JsonElement parent, string propertyName, string kind)
    {
        var items = new List<OuroContinuityItem>();
        if (OuroJson.Arr(parent, propertyName) is not { } array) return items;
        var index = 0;
        foreach (var el in array.EnumerateArray())
        {
            index++;
            if (el.ValueKind == JsonValueKind.String && el.GetString() is { Length: > 0 } text)
            {
                items.Add(new OuroContinuityItem($"{kind}-{index}", text, kind));
                continue;
            }
            if (el.ValueKind != JsonValueKind.Object) continue;
            var body = OuroJson.Obj(el, "body") ?? el;
            string? First(params string[] names)
            {
                foreach (var name in names)
                {
                    if (OuroJson.Str(el, name) is { } value) return value;
                }
                foreach (var name in names)
                {
                    if (OuroJson.Str(body, name) is { } value) return value;
                }
                return null;
            }
            var id = First("id") ?? $"{kind}-{index}";
            var title = First("title", "name", "summary") ?? id;
            var summary = First("summary", "description");
            if (string.Equals(summary, title, StringComparison.Ordinal)) summary = null;
            items.Add(new OuroContinuityItem(
                id,
                title,
                kind,
                First("status"),
                First("cadence", "schedule", "cron"),
                First("last_run", "lastRun", "next_run", "nextRun"),
                summary,
                OuroJson.Date(el, "dueAt") ?? OuroJson.Date(el, "due_at") ?? OuroJson.Date(body, "dueAt") ?? OuroJson.Date(body, "due_at")));
        }
        return items;
    }

    private static OuroSearchResponse ParseSearchResponse(JsonElement raw, string fallbackQuery)
    {
        var root = OuroJson.Obj(raw, "data") ?? raw;
        var matches = new List<OuroSearchMatch>();
        if (OuroJson.Arr(root, "matches") is { } items)
        {
            var index = 0;
            foreach (var item in items.EnumerateArray())
            {
                if (item.ValueKind != JsonValueKind.Object) continue;
                var source = OuroJson.Str(item, "source") ?? "memory";
                var kind = OuroJson.Str(item, "kind");
                var line = OuroJson.Int(item, "line");
                matches.Add(new OuroSearchMatch(
                    OuroJson.Str(item, "id") ?? $"{source}:{(line ?? index)}",
                    source,
                    OuroSearchCategory.From(source, kind),
                    OuroJson.Str(item, "snippet") ?? OuroJson.Str(item, "text") ?? "",
                    line,
                    kind));
                index++;
            }
        }
        return new OuroSearchResponse(OuroJson.Str(root, "query") ?? fallbackQuery, matches, OuroJson.Bool(root, "truncated") ?? false);
    }

    private Task<string> GetRawAsync(string path, CancellationToken cancellationToken) =>
        SendRawAsync(HttpMethod.Get, path, null, ReadTimeout, cancellationToken);

    private async Task<string> SendRawAsync(HttpMethod method, string path, object? body, TimeSpan timeout, CancellationToken cancellationToken)
    {
        using var request = new HttpRequestMessage(method, new Uri(BaseUri, path));
        request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", token);
        if (body is not null) request.Content = JsonContent.Create(body, body.GetType(), options: JsonOptions);
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        deadline.CancelAfter(timeout);
        try
        {
            using var response = await http.SendAsync(request, deadline.Token).ConfigureAwait(false);
            var content = await response.Content.ReadAsStringAsync(deadline.Token).ConfigureAwait(false);
            if (!response.IsSuccessStatusCode) throw DaemonError((int)response.StatusCode, response.ReasonPhrase, content);
            return content;
        }
        catch (OperationCanceledException error) when (!cancellationToken.IsCancellationRequested)
        {
            // The caller didn't cancel, so the wait ran out: the companion's own deadline or HttpClient.Timeout.
            throw OuroDaemonException.TimedOut(Address, error);
        }
        catch (Exception error) when (error is HttpRequestException or IOException)
        {
            throw OuroDaemonException.Unreachable(Address, error);
        }
    }

    /// <summary>Reads Ouro's error envelope, <c>{"ok":false,"error":{"code":…,"message":…}}</c>, so people see Ouro's words, not JSON.</summary>
    internal static OuroDaemonException DaemonError(int statusCode, string? reasonPhrase, string content)
    {
        try
        {
            using var document = JsonDocument.Parse(content);
            if (OuroJson.Obj(document.RootElement, "error") is { } error)
                return OuroDaemonException.Daemon(statusCode, OuroJson.Str(error, "code"), OuroJson.Str(error, "message") ?? "");
        }
        catch (JsonException)
        {
            // Not Ouro's envelope: a proxy or a crash answered. Use its words if they read as words.
        }
        var text = (content.Length > 300 ? content[..300] : content).Trim();
        var message = text.Length == 0 || text.StartsWith('{') || text.StartsWith('<') ? reasonPhrase ?? "" : text;
        return OuroDaemonException.Daemon(statusCode, null, message);
    }

    private static T Decode<T>(string content, string path)
    {
        try
        {
            return JsonSerializer.Deserialize<T>(content, JsonOptions) ?? throw ShapeError(path);
        }
        catch (Exception error) when (error is JsonException or NotSupportedException or InvalidOperationException)
        {
            throw OuroDaemonException.InvalidResponse(ShapeMessage(path), error);
        }
    }

    private static JsonDocument Parse(string content, string path)
    {
        try
        {
            return JsonDocument.Parse(content);
        }
        catch (JsonException error)
        {
            throw OuroDaemonException.InvalidResponse(ShapeMessage(path), error);
        }
    }

    private static OuroDaemonException ShapeError(string path) => OuroDaemonException.InvalidResponse(ShapeMessage(path));

    private static string ShapeMessage(string path) =>
        $"Ouro's answer for {path} wasn't in the shape the companion expects. Update Ouro and the companion together.";

    private static string Segment(string value)
    {
        if (string.IsNullOrWhiteSpace(value)) throw OuroDaemonException.InvalidConfiguration("A route identifier cannot be empty.");
        return Uri.EscapeDataString(value);
    }
}
