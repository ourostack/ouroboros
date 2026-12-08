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

    public async Task<IReadOnlyList<OuroConversation>> GetConversationsAsync(CancellationToken cancellationToken = default)
    {
        var raw = await GetAsync<JsonElement>("v1/conversations", cancellationToken).ConfigureAwait(false);
        return UnwrapList<OuroConversation>(raw, "conversations", "v1/conversations");
    }

    public Task<OuroMessage> SendMessageAsync(string conversationId, string text, CancellationToken cancellationToken = default)
    {
        if (string.IsNullOrWhiteSpace(text)) throw new ArgumentException("Message text cannot be empty.", nameof(text));
        var body = new { text };
        return SendAsync<OuroMessage>(HttpMethod.Post, $"v1/conversations/{Segment(conversationId)}/messages", body, cancellationToken);
    }

    public async Task<IReadOnlyList<OuroObligation>> GetObligationsAsync(CancellationToken cancellationToken = default)
    {
        var raw = await GetAsync<JsonElement>("v1/obligations", cancellationToken).ConfigureAwait(false);
        if (raw.ValueKind == JsonValueKind.Object)
        {
            var items = new List<OuroObligation>();
            if (raw.TryGetProperty("outward", out var outward) && outward.ValueKind == JsonValueKind.Array)
                items.AddRange(outward.Deserialize<List<OuroObligation>>(JsonOptions) ?? []);
            if (raw.TryGetProperty("inner", out var inner) && inner.ValueKind == JsonValueKind.Array)
                items.AddRange(inner.Deserialize<List<OuroObligation>>(JsonOptions) ?? []);
            return items;
        }
        return raw.Deserialize<IReadOnlyList<OuroObligation>>(JsonOptions)
            ?? throw new InvalidDataException("The daemon returned an empty response for v1/obligations. Check the daemon version and retry.");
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
            throw new HttpRequestException($"Ouro daemon returned {(int)response.StatusCode} ({response.ReasonPhrase}): {content}. Check the daemon status and bearer token, then retry.");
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
