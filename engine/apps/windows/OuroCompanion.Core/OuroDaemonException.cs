namespace OuroCompanion.Core;

public enum OuroDaemonErrorKind
{
    /// <summary>The companion was given something it can't use, such as an address that isn't on this PC.</summary>
    InvalidConfiguration,
    /// <summary>Ouro answered in a shape the companion doesn't understand.</summary>
    InvalidResponse,
    /// <summary>Nothing answered at Ouro's address: it stopped, or it restarted on a new address.</summary>
    Unreachable,
    /// <summary>Ouro took the request but didn't answer within the companion's wait.</summary>
    TimedOut,
    /// <summary>Ouro answered with its error envelope, <c>{"ok":false,"error":{"code":…,"message":…}}</c>.</summary>
    Daemon,
}

/// <summary>Why a request to Ouro failed, in words a person can act on.</summary>
public sealed class OuroDaemonException : Exception
{
    private OuroDaemonException(OuroDaemonErrorKind kind, string message, int statusCode = 0, string? code = null, string? address = null, Exception? inner = null)
        : base(message, inner)
    {
        Kind = kind;
        StatusCode = statusCode;
        Code = code;
        Address = address;
    }

    public OuroDaemonErrorKind Kind { get; }

    /// <summary>The HTTP status Ouro answered with, for <see cref="OuroDaemonErrorKind.Daemon"/>; otherwise 0.</summary>
    public int StatusCode { get; }

    /// <summary>Ouro's error code (<c>bundle_not_ready</c>, <c>not_found</c>, …) when it sent one.</summary>
    public string? Code { get; }

    /// <summary>Ouro's <c>host:port</c>, for errors about reaching it.</summary>
    public string? Address { get; }

    /// <summary>True when Ouro may have restarted with a new address or token, so the companion should look for it again.</summary>
    public bool SuggestsRediscovery =>
        Kind == OuroDaemonErrorKind.Unreachable || (Kind == OuroDaemonErrorKind.Daemon && StatusCode == 401);

    public static OuroDaemonException InvalidConfiguration(string reason) =>
        new(OuroDaemonErrorKind.InvalidConfiguration, reason);

    public static OuroDaemonException InvalidResponse(string reason, Exception? inner = null) =>
        new(OuroDaemonErrorKind.InvalidResponse, reason, inner: inner);

    public static OuroDaemonException Unreachable(string address, Exception? inner = null) =>
        new(OuroDaemonErrorKind.Unreachable, $"Ouro isn't answering at {address}. Start it with `ouro-v2 up`; the companion reconnects when it's back.", address: address, inner: inner);

    public static OuroDaemonException TimedOut(string address, Exception? inner = null) =>
        new(OuroDaemonErrorKind.TimedOut, $"Ouro at {address} didn't answer in time. It may still be working on this, and anything it finishes appears here.", address: address, inner: inner);

    public static OuroDaemonException Daemon(int statusCode, string? code, string message) =>
        new(OuroDaemonErrorKind.Daemon, Describe(statusCode, code, message), statusCode, code);

    /// <summary>
    /// Ouro's own messages already name their next step ("run `ouro-v2 auth --provider …`"), so they pass through as one
    /// sentence rather than gaining a second, generic hint.
    /// </summary>
    public static string Describe(int statusCode, string? code, string message)
    {
        var said = message.Trim();
        var capitalized = said.Length == 0 ? "" : char.ToUpperInvariant(said[0]) + said[1..];
        var sentence = capitalized.Length == 0 || capitalized.EndsWith('.') ? capitalized : capitalized + ".";
        return (statusCode, code) switch
        {
            (401, _) => "Ouro didn't accept the companion's access token. Ouro makes a new token each time it starts; reconnect to pick up the current one.",
            (_, "bundle_not_ready") => $"{sentence} The Overview lists each problem and its fix.".Trim(),
            (404, "unknown_action" or "unknown_view" or "not_found") =>
                $"This version of Ouro doesn't offer that. {sentence} Update Ouro, then try again.".Replace("  ", " "),
            (503, "sense_host_unavailable") => "Ouro has no senses connected right now, so it can't send through one.",
            _ => sentence.Length == 0 ? $"Ouro answered with HTTP {statusCode}." : sentence,
        };
    }
}
