using System.Text.Json;

namespace Ursa.App.Services;

/// <summary>
/// Share links: files and folders someone without Ursa opens in a browser, through a share
/// gateway. The host does the work (<c>shares</c>, <c>share</c>, <c>stop_share</c>,
/// <c>share_gateway</c>, <c>set_share_gateway</c>); this turns its answers into records.
/// </summary>
public sealed class Shares(HostClient host)
{
    /// <summary>The longest a link may last: the host refuses more.</summary>
    public const long MaxExpiresMs = 30L * 24 * 3600 * 1000;

    /// <summary>The account's links, newest first, from every device.</summary>
    public async Task<List<ShareLink>> ListAsync()
    {
        var r = await host.CallAsync("shares");
        return [.. r.GetProperty("shares").EnumerateArray().Select(ShareLink.FromJson)];
    }

    /// <summary>
    /// Makes a link to <paramref name="files"/> and <paramref name="folders"/> (by id).
    /// <paramref name="albums"/> bring this account's own files in each.
    /// <paramref name="name"/> empty: named from what it holds. <paramref name="uses"/> null:
    /// opens until it expires. <paramref name="passphrase"/> null: none.
    /// <paramref name="direct"/>: an Ursa app that opens it may download from the nodes themselves.
    /// </summary>
    public async Task<ShareLink> CreateAsync(IReadOnlyList<string> files, IReadOnlyList<string> folders, string name,
        long expiresInMs, int? uses, string? passphrase, bool direct = true, IReadOnlyList<string>? albums = null)
    {
        var r = await host.CallAsync("share", new
        {
            files,
            folders,
            name,
            expires_in_ms = Math.Clamp(expiresInMs, 1, MaxExpiresMs),
            uses,
            passphrase,
            gateway_only = !direct,
            albums = albums ?? [],
        });
        return ShareLink.FromJson(r.GetProperty("share"));
    }

    /// <summary>Stops a link: the gateway stops serving it, and the nodes refuse it.</summary>
    public async Task<ShareStopReport> StopAsync(string id) => ShareStopReport.FromJson(await host.CallAsync("stop_share", new { id }));

    /// <summary>The gateway new links are made with; null when none is set up.</summary>
    public async Task<string?> GatewayAsync()
    {
        var r = await host.CallAsync("share_gateway");
        return r.TryGetProperty("url", out var u) && u.ValueKind == JsonValueKind.String ? u.GetString() : null;
    }

    /// <summary>Sets the gateway new links are made with; null goes back to the built-in one.
    /// Fails if <paramref name="url"/> doesn't answer as a gateway.</summary>
    public async Task SetGatewayAsync(string? url) => await host.CallAsync("set_share_gateway", new { url });
}

/// <summary>A share link as the host lists it (<c>ursa_client::ShareLink</c>).</summary>
public sealed record ShareLink(string Id, string Url, string Name, long CreatedMs, long ExpiresMs, int? Uses,
    bool Passphrase, int Files, long Bytes, string MadeOn, bool Expired, bool Direct)
{
    public static ShareLink FromJson(JsonElement e) => new(
        e.GetProperty("id").GetString() ?? "",
        e.GetProperty("url").GetString() ?? "",
        e.TryGetProperty("name", out var n) && n.ValueKind == JsonValueKind.String ? n.GetString() ?? "" : "",
        e.GetProperty("created_ms").GetInt64(),
        e.GetProperty("expires_ms").GetInt64(),
        e.TryGetProperty("uses", out var u) && u.ValueKind == JsonValueKind.Number ? u.GetInt32() : null,
        e.TryGetProperty("passphrase", out var p) && p.ValueKind == JsonValueKind.True,
        e.TryGetProperty("files", out var f) && f.ValueKind == JsonValueKind.Number ? f.GetInt32() : 0,
        e.TryGetProperty("bytes", out var b) && b.ValueKind == JsonValueKind.Number ? b.GetInt64() : 0,
        e.TryGetProperty("made_on", out var m) && m.ValueKind == JsonValueKind.String ? m.GetString() ?? "" : "",
        e.TryGetProperty("expired", out var x) && x.ValueKind == JsonValueKind.True,
        e.TryGetProperty("direct", out var d) && d.ValueKind == JsonValueKind.True);

    /// <summary>Expired by the host's word, or since it was listed.</summary>
    public bool IsExpired => Expired || ExpiresMs <= DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();

    public string Title => string.IsNullOrEmpty(Name) ? "Shared link" : Name;
    public string Detail => $"{Files:N0} file{(Files == 1 ? "" : "s")} · {GalleryItem.FormatBytes(Bytes)}";
    public string ExpiryText => IsExpired ? "Expired" : "Expires " + Relative(ExpiresMs);
    public string UsesText => Uses is { } n ? $"Opens {n:N0} time{(n == 1 ? "" : "s")}" : "No open limit";
    public string MadeOnText => string.IsNullOrEmpty(MadeOn) ? "" : $"Made on {MadeOn}";
    public string CreatedText => DateTimeOffset.FromUnixTimeMilliseconds(CreatedMs).ToLocalTime().ToString("d MMM yyyy, HH:mm");
    /// <summary>Everything under the title, on one line.</summary>
    public string Summary => string.Join(" · ", new[] { Detail, ExpiryText, UsesText, Direct ? "Direct downloads" : "", MadeOnText }.Where(s => s.Length > 0));
    public bool HasPassphrase => Passphrase;
    public bool CanCopy => !IsExpired;

    /// <summary>"in 3 days", "in 5 hours", "in 12 minutes", "in under a minute".</summary>
    public static string Relative(long ms)
    {
        var left = TimeSpan.FromMilliseconds(ms - DateTimeOffset.UtcNow.ToUnixTimeMilliseconds());
        static string N(int n, string unit) => $"in {n} {unit}{(n == 1 ? "" : "s")}";
        if (left.TotalDays >= 1) return N((int)Math.Round(left.TotalDays), "day");
        if (left.TotalHours >= 1) return N((int)Math.Round(left.TotalHours), "hour");
        if (left.TotalMinutes >= 1) return N((int)Math.Round(left.TotalMinutes), "minute");
        return "in under a minute";
    }
}

/// <summary>What stopping a link reached (<c>ursa_client::StopReport</c>).</summary>
/// <param name="Gateway">The gateway stopped serving it (at once).</param>
/// <param name="HomeNodes">Home nodes that recorded the stop: the rest refuse within a minute.</param>
/// <param name="Nodes">Other nodes told directly (they refuse at once).</param>
public sealed record ShareStopReport(bool Gateway, int HomeNodes, int Nodes)
{
    public static ShareStopReport FromJson(JsonElement e) => new(
        e.TryGetProperty("gateway", out var g) && g.ValueKind == JsonValueKind.True,
        e.TryGetProperty("home_nodes", out var h) && h.ValueKind == JsonValueKind.Number ? h.GetInt32() : 0,
        e.TryGetProperty("nodes", out var n) && n.ValueKind == JsonValueKind.Number ? n.GetInt32() : 0);
}
