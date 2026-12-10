using System.Net;
using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Net.WebSockets;
using System.Runtime.CompilerServices;
using System.Text;
using System.Text.Json;

namespace OuroCompanion.Core;

public sealed class OuroDaemonClient
{
    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web);
    private readonly HttpClient http;
    private readonly Uri baseUri;
    private readonly string token;

    public OuroDaemonClient(HttpClient httpClient, Uri baseUri, string bearerToken)
    {
        if (!baseUri.IsAbsoluteUri || baseUri.Scheme != Uri.UriSchemeHttp ||
            !IPAddress.TryParse(baseUri.Host, out var address) || !IPAddress.IsLoopback(address))
            throw new ArgumentException("The daemon URL must be an absolute loopback HTTP URL. Use http://127.0.0.1:<port>.", nameof(baseUri));
        if (string.IsNullOrWhiteSpace(bearerToken))
            throw new ArgumentException("A bearer token is required. Configure the token from the local daemon's secure setup.", nameof(bearerToken));
        http = httpClient;
        this.baseUri = baseUri;
        token = bearerToken;
    }

    public Task<OuroHealth> GetHealthAsync(CancellationToken cancellationToken = default) =>
        GetAsync<OuroHealth>("v1/health", cancellationToken);

    public Task<OuroStatus> GetStatusAsync(CancellationToken cancellationToken = default) =>
        GetAsync<OuroStatus>("v1/status", cancellationToken);

    public async Task<OuroBundleInfo?> GetBundleAsync(CancellationToken cancellationToken = default)
    {
        try
        {
            var raw = await GetAsync<JsonElement>("v1/bundle", cancellationToken).ConfigureAwait(false);
            return ParseBundle(raw);
        }
        catch (HttpRequestException error) when (error.StatusCode == HttpStatusCode.NotFound)
        {
            return null;
        }
    }

    public async Task<IReadOnlyList<OuroConversation>> GetConversationsAsync(CancellationToken cancellationToken = default)
    {
        var raw = await GetAsync<JsonElement>("v1/conversations", cancellationToken).ConfigureAwait(false);
        var target = raw.ValueKind == JsonValueKind.Object && raw.TryGetProperty("conversations", out var inner)
            ? inner
            : raw;
        if (target.ValueKind != JsonValueKind.Array)
            throw new InvalidDataException("The daemon response for v1/conversations did not match the companion API contract. Check the daemon version and retry.");

        var conversations = new List<OuroConversation>();
        foreach (var item in target.EnumerateArray())
        {
            var id = ReadString(item, "id");
            if (string.IsNullOrWhiteSpace(id))
                throw new InvalidDataException("A conversation entry in v1/conversations was missing its id.");
            var title = ReadString(item, "title") ?? id;
            var preview = ReadString(item, "preview") ?? ReadString(item, "last_preview");
            var unread = ReadBool(item, "unread") ?? false;
            List<OuroMessage>? messages = null;
            if (item.TryGetProperty("messages", out var messagesElement) && messagesElement.ValueKind == JsonValueKind.Array)
            {
                messages = new List<OuroMessage>();
                var index = 0;
                foreach (var msgEl in messagesElement.EnumerateArray())
                {
                    messages.Add(ParseMessage(msgEl, fallbackId: $"{id}-m-{index}"));
                    index++;
                }
            }
            conversations.Add(new OuroConversation(id, title, preview, unread, messages));
        }
        return conversations;
    }

    public async Task<OuroMessage> SendMessageAsync(string conversationId, string text, CancellationToken cancellationToken = default)
    {
        if (string.IsNullOrWhiteSpace(text)) throw new ArgumentException("Message text cannot be empty.", nameof(text));
        var body = new { text };
        var raw = await SendAsync<JsonElement>(HttpMethod.Post, $"v1/conversations/{Segment(conversationId)}/messages", body, cancellationToken).ConfigureAwait(false);
        return ParseMessage(raw, fallbackId: $"{conversationId}-reply-{DateTimeOffset.UtcNow.ToUnixTimeMilliseconds()}");
    }

    public async Task<OuroContinuitySnapshot> GetContinuityAsync(CancellationToken cancellationToken = default)
    {
        var raw = await GetAsync<JsonElement>("v1/obligations", cancellationToken).ConfigureAwait(false);
        if (raw.ValueKind == JsonValueKind.Object)
        {
            var obligations = new List<OuroObligation>();
            if (raw.TryGetProperty("outward", out var outward) && outward.ValueKind == JsonValueKind.Array)
                obligations.AddRange(ParseObligations(outward, "outward"));
            if (raw.TryGetProperty("inner", out var inner) && inner.ValueKind == JsonValueKind.Array)
                obligations.AddRange(ParseObligations(inner, "inner"));
            if (obligations.Count == 0 && raw.TryGetProperty("obligations", out var flat) && flat.ValueKind == JsonValueKind.Array)
                obligations.AddRange(ParseObligations(flat, null));

            var habits = ReadContinuityList(raw, "habits", "habit");
            var scheduled = ReadContinuityList(raw, "scheduled_tasks", "scheduled_task");
            if (scheduled.Count == 0) scheduled = ReadContinuityList(raw, "scheduledTasks", "scheduled_task");
            var episodes = ReadContinuityList(raw, "episodes", "episode");
            var cares = ReadContinuityList(raw, "cares", "care");

            return new OuroContinuitySnapshot(obligations, habits, scheduled, episodes, cares);
        }
        if (raw.ValueKind == JsonValueKind.Array)
        {
            return new OuroContinuitySnapshot(ParseObligations(raw, null), [], [], [], []);
        }
        throw new InvalidDataException("The daemon returned an empty response for v1/obligations. Check the daemon version and retry.");
    }

    public async Task<IReadOnlyList<OuroObligation>> GetObligationsAsync(CancellationToken cancellationToken = default)
    {
        var snapshot = await GetContinuityAsync(cancellationToken).ConfigureAwait(false);
        return snapshot.Obligations;
    }

    public async Task<OuroSearchResponse> SearchAsync(string query, CancellationToken cancellationToken = default)
    {
        var trimmed = (query ?? "").Trim();
        if (trimmed.Length == 0)
            return new OuroSearchResponse("", [], false);

        JsonElement raw;
        try
        {
            raw = await GetAsync<JsonElement>($"v1/search?q={Uri.EscapeDataString(trimmed)}", cancellationToken).ConfigureAwait(false);
        }
        catch (HttpRequestException error) when (error.StatusCode == HttpStatusCode.NotFound)
        {
            raw = await SendAsync<JsonElement>(HttpMethod.Post, "v1/actions/search", new { query = trimmed }, cancellationToken).ConfigureAwait(false);
        }

        return ParseSearchResponse(raw, trimmed);
    }

    public async Task<IReadOnlyList<OuroSense>> GetSensesAsync(CancellationToken cancellationToken = default)
    {
        var raw = await GetAsync<JsonElement>("v1/senses", cancellationToken).ConfigureAwait(false);
        return UnwrapList<OuroSense>(raw, "senses", "v1/senses");
    }

    public async Task<IReadOnlyList<OuroApproval>> GetApprovalsAsync(CancellationToken cancellationToken = default)
    {
        var raw = await GetAsync<JsonElement>("v1/approvals", cancellationToken).ConfigureAwait(false);
        return UnwrapList<OuroApproval>(raw, "approvals", "v1/approvals");
    }

    private static IReadOnlyList<T> UnwrapList<T>(JsonElement raw, string propertyName, string path)
    {
        var target = raw.ValueKind == JsonValueKind.Object && raw.TryGetProperty(propertyName, out var inner)
            ? inner
            : raw;
        try
        {
            return target.Deserialize<IReadOnlyList<T>>(JsonOptions)
                ?? throw new InvalidDataException($"The daemon returned an empty response for {path}. Check the daemon version and retry.");
        }
        catch (JsonException error)
        {
            throw new InvalidDataException($"The daemon response for {path} did not match the companion API contract. Check the daemon version and retry.", error);
        }
    }

    private static OuroBundleInfo ParseBundle(JsonElement raw)
    {
        if (raw.ValueKind != JsonValueKind.Object)
            throw new InvalidDataException("The daemon response for v1/bundle did not match the companion API contract. Check the daemon version and retry.");
        var root = raw.TryGetProperty("data", out var data) && data.ValueKind == JsonValueKind.Object
            ? data
            : raw;

        OuroLanes? lanes = null;
        if (root.TryGetProperty("lanes", out var lanesEl) && lanesEl.ValueKind == JsonValueKind.Object)
            lanes = lanesEl.Deserialize<OuroLanes>(JsonOptions);

        var skills = new List<OuroSkillInfo>();
        if (root.TryGetProperty("skills", out var skillsEl) && skillsEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var item in skillsEl.EnumerateArray())
            {
                if (item.ValueKind == JsonValueKind.String && item.GetString() is { Length: > 0 } name)
                    skills.Add(new OuroSkillInfo(name));
                else if (item.ValueKind == JsonValueKind.Object && ReadString(item, "name") is { Length: > 0 } objName)
                    skills.Add(new OuroSkillInfo(objName, ReadString(item, "description")));
            }
        }

        var plugins = new List<OuroPluginInfo>();
        if (root.TryGetProperty("plugins", out var pluginsEl) && pluginsEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var item in pluginsEl.EnumerateArray())
            {
                if (item.ValueKind == JsonValueKind.String && item.GetString() is { Length: > 0 } pluginName)
                {
                    plugins.Add(new OuroPluginInfo(pluginName));
                }
                else if (item.ValueKind == JsonValueKind.Object && ReadString(item, "name") is { Length: > 0 } objName)
                {
                    plugins.Add(new OuroPluginInfo(
                        objName,
                        ReadString(item, "version"),
                        ReadStringArray(item, "skills"),
                        ReadStringArray(item, "mcp_servers") ?? ReadStringArray(item, "mcpServers")));
                }
            }
        }

        var habits = ReadContinuityList(root, "habits", "habit");
        var scheduled = ReadContinuityList(root, "scheduled_tasks", "scheduled_task");
        if (scheduled.Count == 0) scheduled = ReadContinuityList(root, "scheduledTasks", "scheduled_task");
        if (scheduled.Count == 0) scheduled = ReadContinuityList(root, "tasks", "scheduled_task");

        return new OuroBundleInfo(
            Agent: ReadString(root, "agent"),
            EngineMarker: ReadString(root, "engine_marker") ?? ReadString(root, "engineMarker"),
            Lanes: lanes,
            Skills: skills,
            Plugins: plugins,
            Habits: habits,
            ScheduledTasks: scheduled);
    }

    private static List<OuroObligation> ParseObligations(JsonElement array, string? defaultLane)
    {
        var items = new List<OuroObligation>();
        foreach (var item in array.EnumerateArray())
        {
            if (item.ValueKind != JsonValueKind.Object) continue;
            var id = ReadString(item, "id") ?? Guid.NewGuid().ToString("N");
            var title = ReadString(item, "title")
                ?? ReadString(item, "summary")
                ?? (item.TryGetProperty("body", out var body) && body.ValueKind == JsonValueKind.Object
                    ? ReadString(body, "title") ?? ReadString(body, "summary")
                    : null)
                ?? id;
            var status = ReadString(item, "status")
                ?? (item.TryGetProperty("body", out var bodyStatus) && bodyStatus.ValueKind == JsonValueKind.Object
                    ? ReadString(bodyStatus, "status")
                    : null);
            var dueAt = ReadDateTimeOffset(item, "dueAt")
                ?? ReadDateTimeOffset(item, "due_at")
                ?? (item.TryGetProperty("body", out var bodyDue) && bodyDue.ValueKind == JsonValueKind.Object
                    ? ReadDateTimeOffset(bodyDue, "dueAt") ?? ReadDateTimeOffset(bodyDue, "due_at")
                    : null);
            var lane = ReadString(item, "lane") ?? defaultLane;
            items.Add(new OuroObligation(id, title, status, dueAt, lane));
        }
        return items;
    }

    private static List<OuroContinuityItem> ReadContinuityList(JsonElement parent, string propertyName, string kind)
    {
        var items = new List<OuroContinuityItem>();
        if (parent.ValueKind != JsonValueKind.Object ||
            !parent.TryGetProperty(propertyName, out var arr) ||
            arr.ValueKind != JsonValueKind.Array)
            return items;

        var index = 0;
        foreach (var el in arr.EnumerateArray())
        {
            index++;
            if (el.ValueKind == JsonValueKind.String && el.GetString() is { Length: > 0 } str)
            {
                items.Add(new OuroContinuityItem($"{kind}-{index}", str, kind));
                continue;
            }
            if (el.ValueKind != JsonValueKind.Object) continue;
            var body = el.TryGetProperty("body", out var b) && b.ValueKind == JsonValueKind.Object ? b : el;
            var id = ReadString(el, "id") ?? ReadString(body, "id") ?? $"{kind}-{index}";
            var title = ReadString(el, "title") ?? ReadString(el, "name") ?? ReadString(el, "summary")
                ?? ReadString(body, "title") ?? ReadString(body, "name") ?? ReadString(body, "summary")
                ?? id;
            var status = ReadString(el, "status") ?? ReadString(body, "status");
            var schedule = ReadString(el, "cadence") ?? ReadString(el, "schedule") ?? ReadString(el, "cron")
                ?? ReadString(body, "cadence") ?? ReadString(body, "schedule") ?? ReadString(body, "cron");
            var lastRun = ReadString(el, "last_run") ?? ReadString(el, "lastRun") ?? ReadString(el, "next_run") ?? ReadString(el, "nextRun")
                ?? ReadString(body, "last_run") ?? ReadString(body, "lastRun") ?? ReadString(body, "next_run") ?? ReadString(body, "nextRun");
            var summary = ReadString(el, "summary") ?? ReadString(el, "description")
                ?? ReadString(body, "summary") ?? ReadString(body, "description");
            if (string.Equals(summary, title, StringComparison.Ordinal)) summary = null;
            var dueAt = ReadDateTimeOffset(el, "dueAt") ?? ReadDateTimeOffset(el, "due_at")
                ?? ReadDateTimeOffset(body, "dueAt") ?? ReadDateTimeOffset(body, "due_at");
            items.Add(new OuroContinuityItem(id, title, kind, status, schedule, lastRun, summary, dueAt));
        }
        return items;
    }

    internal static OuroMessage ParseMessage(JsonElement el, string fallbackId)
    {
        var id = ReadString(el, "id") ?? ReadString(el, "inbound_key") ?? fallbackId;
        var role = ReadString(el, "role") ?? "assistant";
        var text = ReadString(el, "text") ?? ReadString(el, "message") ?? "";
        var createdAt = ReadDateTimeOffset(el, "createdAt") ?? ReadDateTimeOffset(el, "created_at");
        var attachments = ParseAttachments(el, id);
        return new OuroMessage(id, role, text, createdAt, attachments.Count > 0 ? attachments : null);
    }

    internal static List<OuroMediaAttachment> ParseAttachments(JsonElement el, string messageId)
    {
        var list = new List<OuroMediaAttachment>();
        if (el.ValueKind != JsonValueKind.Object) return list;

        void ExtractFromArray(JsonElement arr, bool requireMediaType)
        {
            if (arr.ValueKind != JsonValueKind.Array) return;
            var idx = 0;
            foreach (var item in arr.EnumerateArray())
            {
                if (item.ValueKind != JsonValueKind.Object) continue;
                var type = ReadString(item, "type")?.ToLowerInvariant();
                if (requireMediaType && type is not ("media" or "image" or "image_url"))
                    continue;
                var mime = ReadString(item, "mime_type") ?? ReadString(item, "mimeType") ?? ReadString(item, "media_type") ?? "application/octet-stream";
                var handle = ReadString(item, "handle") ?? ReadString(item, "url") ?? ReadString(item, "id") ?? "";
                var dataUrl = ReadString(item, "data_url") ?? ReadString(item, "dataUrl");
                if (dataUrl is null && ReadString(item, "base64") is { Length: > 0 } b64)
                    dataUrl = $"data:{mime};base64,{b64}";
                if (dataUrl is null && handle.StartsWith("data:", StringComparison.OrdinalIgnoreCase))
                    dataUrl = handle;
                var alt = ReadString(item, "alt_text") ?? ReadString(item, "altText") ?? ReadString(item, "alt");
                var filename = ReadString(item, "filename") ?? ReadString(item, "name");
                var attId = ReadString(item, "id") ?? $"{messageId}-att-{idx}";
                list.Add(new OuroMediaAttachment(attId, handle, mime, alt, dataUrl, filename));
                idx++;
            }
        }

        if (el.TryGetProperty("attachments", out var attachments)) ExtractFromArray(attachments, requireMediaType: false);
        if (el.TryGetProperty("media", out var media)) ExtractFromArray(media, requireMediaType: false);
        if (el.TryGetProperty("content", out var content)) ExtractFromArray(content, requireMediaType: true);
        if (el.TryGetProperty("blocks", out var blocks) && blocks.ValueKind == JsonValueKind.Array) ExtractFromArray(blocks, requireMediaType: true);
        return list;
    }

    private static OuroSearchResponse ParseSearchResponse(JsonElement raw, string fallbackQuery)
    {
        var root = raw.ValueKind == JsonValueKind.Object && raw.TryGetProperty("data", out var data) && data.ValueKind == JsonValueKind.Object
            ? data
            : raw;

        var query = ReadString(root, "query") ?? fallbackQuery;
        var truncated = ReadBool(root, "truncated") ?? false;
        var matches = new List<OuroSearchMatch>();

        if (root.ValueKind == JsonValueKind.Object &&
            root.TryGetProperty("matches", out var matchesEl) &&
            matchesEl.ValueKind == JsonValueKind.Array)
        {
            var idx = 0;
            foreach (var item in matchesEl.EnumerateArray())
            {
                if (item.ValueKind != JsonValueKind.Object) continue;
                var source = ReadString(item, "source") ?? "memory";
                var kind = ReadString(item, "kind");
                var line = ReadInt(item, "line");
                var snippet = ReadString(item, "snippet") ?? ReadString(item, "text") ?? "";
                var id = ReadString(item, "id") ?? $"{source}:{line?.ToString() ?? idx.ToString()}";
                var category = OuroSearchCategory.From(source, kind);
                matches.Add(new OuroSearchMatch(id, source, category, snippet, line, kind));
                idx++;
            }
        }

        return new OuroSearchResponse(query, matches, truncated);
    }

    private static string? ReadString(JsonElement el, string name) =>
        el.ValueKind == JsonValueKind.Object && el.TryGetProperty(name, out var prop) && prop.ValueKind == JsonValueKind.String
            ? prop.GetString()
            : null;

    private static bool? ReadBool(JsonElement el, string name) =>
        el.ValueKind == JsonValueKind.Object && el.TryGetProperty(name, out var prop) && (prop.ValueKind == JsonValueKind.True || prop.ValueKind == JsonValueKind.False)
            ? prop.GetBoolean()
            : null;

    private static int? ReadInt(JsonElement el, string name) =>
        el.ValueKind == JsonValueKind.Object && el.TryGetProperty(name, out var prop) && prop.ValueKind == JsonValueKind.Number && prop.TryGetInt32(out var val)
            ? val
            : null;

    private static DateTimeOffset? ReadDateTimeOffset(JsonElement el, string name)
    {
        if (el.ValueKind != JsonValueKind.Object || !el.TryGetProperty(name, out var prop)) return null;
        if (prop.ValueKind == JsonValueKind.String && DateTimeOffset.TryParse(prop.GetString(), out var parsed))
            return parsed;
        return null;
    }

    private static IReadOnlyList<string>? ReadStringArray(JsonElement el, string name)
    {
        if (el.ValueKind != JsonValueKind.Object || !el.TryGetProperty(name, out var prop) || prop.ValueKind != JsonValueKind.Array)
            return null;
        var items = new List<string>();
        foreach (var item in prop.EnumerateArray())
        {
            if (item.ValueKind == JsonValueKind.String && item.GetString() is { Length: > 0 } s)
                items.Add(s);
        }
        return items;
    }

    public Task<JsonElement> DecideApprovalAsync(string approvalId, OuroApprovalDecision decision, CancellationToken cancellationToken = default) =>
        SendAsync<JsonElement>(HttpMethod.Post, $"v1/approvals/{Segment(approvalId)}/decide", decision, cancellationToken);

    public Task<JsonElement> InvokeActionAsync(string name, object input, CancellationToken cancellationToken = default) =>
        SendAsync<JsonElement>(HttpMethod.Post, $"v1/actions/{Segment(name)}", input, cancellationToken);

    public Task<JsonElement> GetComposedViewAsync(string view, CancellationToken cancellationToken = default) =>
        GetAsync<JsonElement>($"v1/composed-ui/{Segment(view)}", cancellationToken);

    public async IAsyncEnumerable<OuroEvent> ReadEventsAsync([EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        using var socket = new ClientWebSocket();
        socket.Options.SetRequestHeader("Authorization", $"Bearer {token}");
        await socket.ConnectAsync(ToWebSocketUri(), cancellationToken).ConfigureAwait(false);
        var buffer = new byte[8192];
        while (socket.State == WebSocketState.Open && !cancellationToken.IsCancellationRequested)
        {
            using var message = new MemoryStream();
            WebSocketReceiveResult result;
            do
            {
                result = await socket.ReceiveAsync(buffer, cancellationToken).ConfigureAwait(false);
                if (result.MessageType == WebSocketMessageType.Close) yield break;
                message.Write(buffer, 0, result.Count);
            } while (!result.EndOfMessage);
            var item = JsonSerializer.Deserialize<OuroEvent>(message.ToArray(), JsonOptions)
                ?? throw new InvalidDataException("The daemon sent an empty event. Check the daemon's event stream.");
            yield return item;
        }
    }

    private async Task<T> GetAsync<T>(string path, CancellationToken cancellationToken) =>
        await SendAsync<T>(HttpMethod.Get, path, null, cancellationToken).ConfigureAwait(false);

    private async Task<T> SendAsync<T>(HttpMethod method, string path, object? body, CancellationToken cancellationToken)
    {
        using var request = new HttpRequestMessage(method, new Uri(baseUri, path));
        request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", token);
        if (body is not null) request.Content = JsonContent.Create(body, options: JsonOptions);
        using var response = await http.SendAsync(request, cancellationToken).ConfigureAwait(false);
        var content = await response.Content.ReadAsStringAsync(cancellationToken).ConfigureAwait(false);
        if (!response.IsSuccessStatusCode)
            throw new HttpRequestException(
                $"Ouro daemon returned {(int)response.StatusCode} ({response.ReasonPhrase}): {content}. Check the daemon status and bearer token, then retry.",
                inner: null,
                statusCode: response.StatusCode);
        try
        {
            return JsonSerializer.Deserialize<T>(content, JsonOptions)
                ?? throw new InvalidDataException($"The daemon returned an empty response for {path}. Check the daemon version and retry.");
        }
        catch (JsonException error)
        {
            throw new InvalidDataException($"The daemon response for {path} did not match the companion API contract. Check the daemon version and retry.", error);
        }
    }

    private Uri ToWebSocketUri()
    {
        var builder = new UriBuilder(baseUri) { Scheme = "ws", Port = baseUri.Port, Path = "/v1/events" };
        return builder.Uri;
    }

    private static string Segment(string value)
    {
        if (string.IsNullOrWhiteSpace(value)) throw new ArgumentException("The route value cannot be empty.");
        return Uri.EscapeDataString(value);
    }
}
