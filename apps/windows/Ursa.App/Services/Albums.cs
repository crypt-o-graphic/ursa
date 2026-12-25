using System.Text.Json;
using Microsoft.UI.Xaml.Media.Imaging;

namespace Ursa.App.Services;

/// <summary>
/// Albums, this account's and those friends share with it, and other people's share links
/// opened here. The host does the work (<c>ursa_client::albums</c>, <c>ursa_client::links</c>);
/// this turns its answers into records and shows transfers in the app's one bar.
/// </summary>
public sealed class Albums(HostClient host, Library library)
{
    private readonly SemaphoreSlim thumbGate = new(4, 4);
    private bool watching;

    /// <summary>Raised when a check nobody asked for is done, on the thread that began it.</summary>
    public event Action<AlbumSync>? Synced;

    // -------------------------------------------------------------------------------------
    // Albums

    public async Task<List<Album>> ListAsync()
    {
        var r = await host.CallAsync("albums");
        return [.. r.GetProperty("albums").EnumerateArray().Select(Album.FromJson)];
    }

    /// <summary>Brings shared albums up to date with what others changed.</summary>
    public async Task<AlbumSync> SyncAsync()
    {
        var r = await host.CallAsync("sync_albums");
        if (r.GetProperty("expecting").GetBoolean()) Expect();
        return new AlbumSync(
            [.. r.GetProperty("invites").EnumerateArray().Select(AlbumInvite.FromJson)],
            [.. r.GetProperty("requests").EnumerateArray().Select(AlbumRequest.FromJson)],
            [.. r.GetProperty("asked").EnumerateArray().Select(AlbumAsk.FromJson)],
            Js.Strings(r, "ended"), Js.Strings(r, "problems"));
    }

    /// <summary>A check nobody asked for: what fails goes unsaid.</summary>
    public async Task SyncQuietlyAsync()
    {
        try { Synced?.Invoke(await SyncAsync()); }
        catch { if (watchedOnce) Expect(); }
    }

    private bool watchedOnce;

    /// <summary>
    /// Checks again in a minute, and so on for as long as there is something to expect, so
    /// whoever has an invite link is let in while Ursa is just open.
    /// </summary>
    private async void Expect()
    {
        if (watching) return;
        watching = watchedOnce = true;
        await Task.Delay(TimeSpan.FromMinutes(1));
        watching = false;
        if (library.IsReady && library.HasAccount) await SyncQuietlyAsync();
    }

    // -------------------------------------------------------------------------------------
    // Invite links, for people who aren't friends

    public async Task<List<AlbumLink>> LinksAsync(string id) =>
        [.. (await host.CallAsync("album_links", new { album_id = id })).GetProperty("links").EnumerateArray().Select(AlbumLink.FromJson)];

    /// <param name="uses">How many people it lets in; null: any number until it expires.</param>
    /// <param name="approve">Whether each person waits for a yes.</param>
    public async Task<AlbumLink> CreateLinkAsync(string id, string role, int days, int? uses, bool approve)
    {
        var r = await host.CallAsync("create_album_link", new { album_id = id, role, expires_in_ms = days * 86_400_000L, uses, approve });
        Expect();
        return AlbumLink.FromJson(r);
    }

    /// <summary>Who is in the album stays in.</summary>
    public Task StopLinkAsync(string link) => host.CallAsync("stop_album_link", new { link_id = link });

    public Task AnswerAsync(AlbumRequest r, bool accept) =>
        host.CallAsync("answer_album_request", new { album_id = r.AlbumId, account = r.Account, accept });

    public static bool IsInvite(string link) => link.Trim().StartsWith("ursa-album:", StringComparison.Ordinal);

    /// <summary>What an invite link is to, without using it.</summary>
    public async Task<InvitePeek> PeekAsync(string link) => InvitePeek.FromJson(await host.CallAsync("peek_album_link", new { link }));

    /// <summary>Asks to be let in; the album shows up once its owner's app has done so.</summary>
    public async Task<InvitePeek> AskAsync(string link)
    {
        var peek = InvitePeek.FromJson(await host.CallAsync("ask_for_album", new { link }));
        Expect();
        return peek;
    }

    public Task CancelAskAsync(string id) => host.CallAsync("cancel_album_ask", new { album_id = id });

    public async Task<AlbumContents> OpenAsync(string id)
    {
        var r = await host.CallAsync("album", new { album_id = id });
        return new AlbumContents(Album.FromJson(r.GetProperty("album")),
            [.. r.GetProperty("files").EnumerateArray().Select(AlbumFile.FromJson)], Js.Strings(r, "missing"));
    }

    /// <summary>Makes an album of library files; returns its id.</summary>
    public async Task<string> CreateAsync(string name, IReadOnlyList<string> files) =>
        (await host.CallAsync("create_album", new { name, file_ids = files })).GetProperty("album_id").GetString() ?? "";

    public Task RenameAsync(string id, string name) => host.CallAsync("rename_album", new { album_id = id, name });
    public Task DeleteAsync(string id) => host.CallAsync("delete_album", new { album_id = id });
    public Task AddAsync(string id, IReadOnlyList<string> files) => host.CallAsync("add_to_album", new { album_id = id, file_ids = files });
    public Task RemoveAsync(string id, IReadOnlyList<string> files) => host.CallAsync("remove_from_album", new { album_id = id, file_ids = files });
    public Task SetCoverAsync(string id, string file) => host.CallAsync("set_album_cover", new { album_id = id, file_id = file });
    public Task JoinAsync(string id) => host.CallAsync("join_album", new { album_id = id });

    /// <summary>Leaves someone's album, or turns an offer of one down.</summary>
    public Task LeaveAsync(string id) => host.CallAsync("leave_album", new { album_id = id });

    /// <summary>
    /// Replaces who is in an album; roles are "contributor" or "viewer". Someone let in since
    /// <paramref name="seen"/> was shown stays in.
    /// </summary>
    public async Task SetMembersAsync(string id, IReadOnlyList<(string Account, string Role)> people, IReadOnlyList<AlbumPerson> seen)
    {
        var now = (await ListAsync()).FirstOrDefault(a => a.Id == id)?.Members ?? [];
        var since = now.Where(m => seen.All(s => s.Account != m.Account)).Select(m => (m.Account, m.Role));
        await host.CallAsync("set_album_members", new { album_id = id, members = people.Concat(since).Select(p => new { account = p.Item1, role = p.Item2 }).ToArray() });
    }

    /// <summary>Saves files of an album into <paramref name="dir"/>, never over what is there.</summary>
    public Task<List<string>> DownloadAsync(string id, IReadOnlyList<AlbumFile> files, string dir) =>
        library.TransferAsync(files.Sum(f => f.Item.Size), async p =>
            Js.Strings(await host.CallAsync("download_album", new { album_id = id, keys = files.Select(f => f.Key).ToArray(), out_dir = dir }, p), "paths"));

    /// <summary>
    /// Copies other people's files from an album into the library, but for those it has. Returns
    /// what that did, in words.
    /// </summary>
    public async Task<string> ImportAsync(string id, IReadOnlyList<AlbumFile> files)
    {
        var done = await library.TransferAsync(files.Sum(f => f.Item.Size), async p =>
            await host.CallAsync("import_album", new { album_id = id, keys = files.Select(f => f.Key).ToArray() }, p));
        await library.RefreshAsync();
        return ImportedText(done);
    }

    private static string ImportedText(JsonElement done)
    {
        int added = done.GetProperty("items").GetArrayLength(), already = done.GetProperty("already").GetInt32();
        string had = $"{already:N0} {(already == 1 ? "was" : "were")} already in your library";
        if (added == 0) return already == 0 ? "Nothing to add." : $"Nothing new: {had}.";
        return $"Added {added:N0} file{(added == 1 ? "" : "s")} to your library." + (already == 0 ? "" : $" {had}.");
    }

    /// <summary>A file of an album in the view cache, fetched once.</summary>
    public async Task<string> OriginalAsync(string id, AlbumFile file)
    {
        string dir = Path.Combine(LocalStore.ViewCache, "album-" + file.Key.Replace('/', '-'));
        if (Directory.Exists(dir) && Directory.GetFiles(dir) is [var have, ..]) return have;
        // Fetched beside it first, so a download cut short is never taken for the file.
        string part = dir + "-part-" + Guid.NewGuid().ToString("N");
        Directory.CreateDirectory(part);
        try
        {
            string got = (await DownloadAsync(id, [file], part)).FirstOrDefault() ?? throw new HostException("the file is gone");
            Directory.CreateDirectory(dir);
            string path = Path.Combine(dir, Path.GetFileName(got));
            File.Move(got, path, overwrite: true);
            return path;
        }
        finally
        {
            try { Directory.Delete(part, recursive: true); } catch { }
        }
    }

    /// <summary>Loads thumbnails, a few at a time; call on the UI thread.</summary>
    public Task LoadThumbnailsAsync(string id, IEnumerable<AlbumFile> files) =>
        Task.WhenAll(files.Where(f => f.Item.HasThumb).Select(async f =>
        {
            if (await ThumbAsync("album_thumb", new { album_id = id, key = f.Key }) is { } image) f.Item.Thumbnail = image;
        }));

    public Task LoadCoversAsync(IEnumerable<Album> albums) =>
        Task.WhenAll(albums.Where(a => a.CoverKey is not null).Select(async a =>
        {
            if (await ThumbAsync("album_thumb", new { album_id = a.Id, key = a.CoverKey }) is { } image) a.Front.Thumbnail = image;
        }));

    private async Task<BitmapImage?> ThumbAsync(string cmd, object args)
    {
        await thumbGate.WaitAsync();
        try
        {
            string path = (await host.CallAsync(cmd, args)).GetProperty("path").GetString()!;
            return new BitmapImage(new Uri(path)) { DecodePixelHeight = 360 };
        }
        catch { return null; /* the glyph stays */ }
        finally { thumbGate.Release(); }
    }

    // -------------------------------------------------------------------------------------
    // Someone else's share link

    /// <summary>Opens a link, spending one of its opens; null when it wants a passphrase.</summary>
    public async Task<OpenedLink?> OpenLinkAsync(string url, string? passphrase)
    {
        var r = await host.CallAsync("open_link", new { url = url.Trim(), passphrase });
        return r.GetProperty("status").GetString() == "needs_passphrase" ? null : OpenedLink.FromJson(r);
    }

    public async Task CloseLinkAsync(string id)
    {
        try { await host.CallAsync("close_link", new { link_id = id }); } catch { }
    }

    public Task<List<string>> DownloadLinkAsync(OpenedLink link, IReadOnlyList<LinkFile> files, string dir) =>
        library.TransferAsync(files.Sum(f => f.Size), async p =>
            Js.Strings(await host.CallAsync("download_link", new { link_id = link.Id, files = files.Select(f => f.Index).ToArray(), out_dir = dir }, p), "paths"));

    public async Task<string> ImportLinkAsync(OpenedLink link, IReadOnlyList<LinkFile> files)
    {
        var done = await library.TransferAsync(files.Sum(f => f.Size), async p =>
            await host.CallAsync("import_link", new { link_id = link.Id, files = files.Select(f => f.Index).ToArray() }, p));
        await library.RefreshAsync();
        return ImportedText(done);
    }
}

/// <summary>Reading the host's optional fields.</summary>
internal static class Js
{
    public static string? Text(JsonElement e, string name) =>
        e.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() : null;

    public static List<string> Strings(JsonElement e, string name) =>
        e.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.Array ? [.. v.EnumerateArray().Select(s => s.GetString() ?? "")] : [];
}

/// <param name="Role">"owner", "contributor" or "viewer".</param>
public sealed record AlbumPerson(string Account, string Name, string Role);

public sealed record AlbumInvite(string Id, string Name, string Owner, string Role)
{
    public static AlbumInvite FromJson(JsonElement e) => new(
        e.GetProperty("id").GetString() ?? "", Js.Text(e, "name") ?? "", Js.Text(e, "owner") ?? "", Js.Text(e, "role") ?? "viewer");
}

/// <summary>Someone with an invite link, waiting to be let in to one of this account's albums.</summary>
public sealed record AlbumRequest(string AlbumId, string AlbumName, string Account, string Name, string Role)
{
    public static AlbumRequest FromJson(JsonElement e) => new(
        e.GetProperty("album").GetString() ?? "", Js.Text(e, "album_name") ?? "", e.GetProperty("account").GetString() ?? "",
        Js.Text(e, "name") ?? "", Js.Text(e, "role") ?? "viewer");
}

/// <summary>An album this account asked to be let in to.</summary>
public sealed record AlbumAsk(string Id, string Name, string Owner)
{
    public static AlbumAsk FromJson(JsonElement e) => new(e.GetProperty("id").GetString() ?? "", Js.Text(e, "name") ?? "", Js.Text(e, "owner") ?? "");
}

/// <summary>An invite link to one of this account's albums.</summary>
public sealed record AlbumLink(string Id, string Link, string Role, long ExpiresMs, int? Uses, int Joined, bool Approve, bool Open)
{
    public static AlbumLink FromJson(JsonElement e) => new(
        e.GetProperty("id").GetString() ?? "", e.GetProperty("link").GetString() ?? "", Js.Text(e, "role") ?? "viewer",
        e.GetProperty("expires_ms").GetInt64(),
        e.TryGetProperty("uses", out var u) && u.ValueKind == JsonValueKind.Number ? u.GetInt32() : null,
        e.GetProperty("joined").GetInt32(), e.GetProperty("approve").GetBoolean(), e.GetProperty("open").GetBoolean());

    public string Detail => string.Join(" · ", new[]
    {
        Role == "contributor" ? "Can add" : "Can look",
        Uses is { } n ? $"{Joined} of {n} joined" : $"{Joined} joined",
        Approve ? "" : "no approval",
        Open ? $"until {DateTimeOffset.FromUnixTimeMilliseconds(ExpiresMs).LocalDateTime:g}" : "closed",
    }.Where(p => p.Length > 0));
}

/// <summary>What an invite link says, before using it.</summary>
/// <param name="Status">"open", "expired", "yours", "joined" or "asked".</param>
public sealed record InvitePeek(string Name, string Owner, string Role, string Status)
{
    public static InvitePeek FromJson(JsonElement e) => new(
        Js.Text(e, "name") ?? "", Js.Text(e, "owner") ?? "", Js.Text(e, "role") ?? "viewer", Js.Text(e, "status") ?? "open");
}

public sealed record AlbumSync(List<AlbumInvite> Invites, List<AlbumRequest> Requests, List<AlbumAsk> Asked, List<string> Ended, List<string> Problems);

/// <param name="Missing">People whose part could not be read now.</param>
public sealed record AlbumContents(Album Album, List<AlbumFile> Files, List<string> Missing);

/// <summary>An album as a list shows it.</summary>
/// <param name="Owner">The owner's name; empty: this account's own.</param>
public sealed record Album(string Id, string Name, string Role, string Owner, bool Shared, List<AlbumPerson> Members, int Count, string? CoverKey)
{
    public static Album FromJson(JsonElement e) => new(
        e.GetProperty("id").GetString() ?? "",
        e.GetProperty("name").GetString() ?? "",
        Js.Text(e, "role") ?? "viewer",
        Js.Text(e, "owner") ?? "",
        e.GetProperty("shared").GetBoolean(),
        [.. e.GetProperty("members").EnumerateArray().Select(m => new AlbumPerson(m.GetProperty("account").GetString() ?? "", Js.Text(m, "name") ?? "", Js.Text(m, "role") ?? "viewer"))],
        e.GetProperty("count").GetInt32(),
        Js.Text(e, "cover"));

    /// <summary>Holds the front picture, which arrives after the album.</summary>
    public GalleryItem Front { get; } = new() { FileId = "", Name = "" };
    public bool Mine => Owner.Length == 0;
    public bool CanAdd => Role != "viewer";
    public string Detail => $"{Count:N0} item{(Count == 1 ? "" : "s")}" + (!Mine ? $" · from {Owner}" : Shared ? $" · shared with {Members.Count}" : "");
}

/// <param name="FileId">Its id in this library; null: someone else added it.</param>
/// <param name="By">Who added it; empty: this account.</param>
/// <param name="Have">Whether the library has it, as far as is known without comparing contents.</param>
public sealed record AlbumFile(string Key, string? FileId, string By, bool Have, GalleryItem Item)
{
    public string Tip => By.Length == 0 ? Item.Name : $"{Item.Name}, added by {By}";

    public static AlbumFile FromJson(JsonElement e)
    {
        string key = e.GetProperty("key").GetString()!;
        string? id = Js.Text(e, "file_id");
        return new AlbumFile(key, id, Js.Text(e, "by") ?? "", e.GetProperty("have").GetBoolean(), new GalleryItem
        {
            FileId = id ?? key,
            Name = e.GetProperty("name").GetString() ?? "untitled",
            Size = e.GetProperty("size").GetInt64(),
            Mime = Js.Text(e, "mime") ?? "application/octet-stream",
            CreatedMs = e.GetProperty("created_ms").GetInt64(),
            HasThumb = e.GetProperty("has_thumb").GetBoolean(),
        });
    }
}

public sealed record LinkFile(uint Index, string Dir, string Name, long Size, bool Have)
{
    public string Label => (Dir.Length == 0 ? Name : $"{Dir}/{Name}") + $" · {GalleryItem.FormatBytes(Size)}" + (Have ? " · in your library" : "");
}

public sealed record OpenedLink(string Id, string Name, long Bytes, List<LinkFile> Files)
{
    public static OpenedLink FromJson(JsonElement e) => new(
        e.GetProperty("link_id").GetString()!,
        Js.Text(e, "name") ?? "",
        e.GetProperty("bytes").GetInt64(),
        [.. e.GetProperty("files").EnumerateArray().Select(f => new LinkFile(
            f.GetProperty("index").GetUInt32(), Js.Text(f, "dir") ?? "", f.GetProperty("name").GetString() ?? "", f.GetProperty("size").GetInt64(),
            f.GetProperty("have").GetBoolean()))]);
}
