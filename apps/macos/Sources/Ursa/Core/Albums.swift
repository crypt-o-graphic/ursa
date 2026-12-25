import Foundation
import UrsaFFI

// Albums and other people's share links, as the core describes them in JSON
// (`ursa_client::albums`, `ursa_client::links`).

enum AlbumRole: String, Codable { case owner, contributor, viewer }

struct AlbumPerson: Codable, Hashable, Identifiable {
    var account: String
    var name = ""
    var role: AlbumRole
    var id: String { account }
}

struct Album: Codable, Hashable, Identifiable {
    var id: String
    var name: String
    var createdMs: Int64
    var role: AlbumRole
    /// The owner's name; empty: this account's own.
    var owner: String
    var shared: Bool
    var members: [AlbumPerson]
    var count: Int
    var cover: String?

    var mine: Bool { owner.isEmpty }
    var canAdd: Bool { role != .viewer }
    var details: String {
        var parts = ["\(count.formatted()) item\(count == 1 ? "" : "s")"]
        if !mine {
            parts.append("from \(owner)")
        } else if shared {
            parts.append("shared with \(members.count)")
        }
        return parts.joined(separator: " · ")
    }
}

struct AlbumFile: Codable, Identifiable {
    var key: String
    /// Its id in this library; nil: someone else added it.
    var fileId: String?
    /// Who added it; empty: this account.
    var by: String
    var addedMs: Int64
    var name: String
    var size: UInt64
    var mime: String
    var createdMs: Int64
    var modifiedMs: Int64
    var width: UInt32?
    var height: UInt32?
    var hasThumb: Bool
    /// Whether the library has it, as far as is known without comparing contents.
    var have: Bool
    var id: String { key }
}

struct AlbumContents: Codable {
    var album: Album
    var files: [AlbumFile]
    /// People whose part could not be read now.
    var missing: [String]
}

struct AlbumInvite: Codable, Identifiable {
    var id: String
    var name: String
    var owner: String
    var role: AlbumRole
}

struct AlbumSync: Codable {
    var invites: [AlbumInvite]
    var requests: [AlbumRequest]
    var asked: [AlbumAsk]
    var joined: [String]
    /// Whether someone may be let in, or this account may, at any time.
    var expecting: Bool
    var ended: [String]
    var problems: [String]
}

/// Someone with an invite link, waiting to be let in to one of this account's albums.
struct AlbumRequest: Codable, Identifiable {
    var album: String
    var albumName: String
    var account: String
    var name: String
    var role: AlbumRole
    var askedMs: Int64
    var id: String { "\(album)|\(account)" }
}

/// An album this account asked to be let in to.
struct AlbumAsk: Codable, Identifiable {
    var id: String
    var name: String
    var owner: String
    var askedMs: Int64
}

/// An invite link to one of this account's albums.
struct AlbumLink: Codable, Identifiable {
    var id: String
    var album: String
    var link: String
    var role: AlbumRole
    var createdMs: Int64
    var expiresMs: Int64
    var uses: UInt32?
    var joined: UInt32
    var approve: Bool
    var open: Bool

    var details: String {
        var parts = [role == .contributor ? "Can add" : "Can look"]
        parts.append(uses.map { "\(joined) of \($0) joined" } ?? "\(joined) joined")
        if !approve { parts.append("no approval") }
        let ends = Date(timeIntervalSince1970: Double(expiresMs) / 1000).formatted(date: .abbreviated, time: .shortened)
        parts.append(open ? "until \(ends)" : "closed")
        return parts.joined(separator: " · ")
    }
}

/// What an invite link says, before using it.
struct InvitePeek: Codable {
    enum Status: String, Codable { case open, expired, yours, joined, asked }
    var id: String
    var name: String
    var owner: String
    var role: AlbumRole
    var expiresMs: Int64
    var status: Status

    static func isInvite(_ s: String) -> Bool {
        s.trimmingCharacters(in: .whitespacesAndNewlines).hasPrefix("ursa-album:")
    }
}

/// What copying someone's files into the library did, in words.
func importedText(added: Int, already: Int) -> String {
    let had = "\(already.formatted()) \(already == 1 ? "was" : "were") already in your library"
    if added == 0 { return already == 0 ? "Nothing to add." : "Nothing new: \(had)." }
    let new = "Added \(added.formatted()) file\(added == 1 ? "" : "s") to your library"
    return already == 0 ? "\(new)." : "\(new). \(had)."
}

/// A link someone else made, open.
struct OpenedLink: Codable, Identifiable {
    struct File: Codable, Identifiable {
        var index: UInt32
        var dir: String
        var name: String
        var size: UInt64
        var mime: String
        var createdMs: Int64
        var modifiedMs: Int64
        var width: UInt32?
        var height: UInt32?
        var hasThumb: Bool
        var have: Bool
        var id: UInt32 { index }
    }
    var linkId: String
    var name: String
    var bytes: UInt64
    var endsMs: Int64
    var files: [File]
    var id: String { linkId }
}

func decodeCore<T: Decodable>(_ json: String, as type: T.Type = T.self) throws -> T {
    let d = JSONDecoder()
    d.keyDecodingStrategy = .convertFromSnakeCase
    return try d.decode(T.self, from: Data(json.utf8))
}

/// Someone else's file, as the thumbnail, tile and viewer code of the library takes it: a
/// `LibraryFile` whose id says where it comes from instead of naming a file of the library.
enum Borrowed: Equatable {
    case album(id: String, key: String)
    case link(id: String, index: UInt32)

    var fileId: String {
        switch self {
        case let .album(id, key): "album|\(id)|\(key)"
        case let .link(id, index): "link|\(id)|\(index)"
        }
    }

    init?(_ fileId: String) {
        let p = fileId.split(separator: "|", maxSplits: 2).map(String.init)
        guard p.count == 3 else { return nil }
        if p[0] == "album" {
            self = .album(id: p[1], key: p[2])
        } else if p[0] == "link", let i = UInt32(p[2]) {
            self = .link(id: p[1], index: i)
        } else {
            return nil
        }
    }
}

extension LibraryFile {
    /// Someone else's, looked at through an album or a link.
    var isBorrowed: Bool { Borrowed(fileId) != nil }

    init(_ f: AlbumFile, in album: String) {
        self.init(fileId: f.fileId ?? Borrowed.album(id: album, key: f.key).fileId,
                  name: f.name, size: f.size, mime: f.mime, createdMs: f.createdMs, modifiedMs: f.modifiedMs,
                  addedMs: f.addedMs, width: f.width, height: f.height, hasThumb: f.hasThumb, dir: nil, path: "")
    }

    init(_ f: OpenedLink.File, in link: String) {
        self.init(fileId: Borrowed.link(id: link, index: f.index).fileId,
                  name: f.name, size: f.size, mime: f.mime, createdMs: f.createdMs, modifiedMs: f.modifiedMs,
                  addedMs: f.createdMs, width: f.width, height: f.height, hasThumb: f.hasThumb, dir: nil, path: f.dir)
    }
}

extension AppModel {
    /// The albums as this Mac knows them, then what others changed since.
    /// `quiet`: nobody asked, so what could not be brought up to date goes unsaid.
    func refreshAlbums(quiet: Bool = false) async throws {
        albums = try decodeCore(try await core.albumsJson())
        let sync: AlbumSync = try decodeCore(try await core.syncAlbumsJson())
        invites = sync.invites
        albumRequests = sync.requests
        albumAsks = sync.asked
        albums = try decodeCore(try await core.albumsJson())
        albumsVersion += 1
        if !sync.ended.isEmpty {
            error = "\(sync.ended.map { "“\($0)”" }.joined(separator: ", ")) \(sync.ended.count == 1 ? "is" : "are") no longer shared with you."
        } else if let p = sync.problems.first, !quiet {
            error = "A shared album isn't up to date: \(p)"
        }
        if sync.expecting { expectAlbums() }
    }

    /// Checks again in a minute, and so on for as long as there is something to expect, so
    /// whoever has an invite link is let in while Ursa is just open.
    func expectAlbums() {
        guard albumWatch == nil else { return }
        albumWatch = Task { [weak self] in
            try? await Task.sleep(for: .seconds(60))
            guard let self, !Task.isCancelled else { return }
            albumWatch = nil
            guard hasAccount else { return }
            do { try await refreshAlbums(quiet: true) } catch { expectAlbums() }
        }
    }

    private func reloadAlbums() async {
        if let a: [Album] = try? decodeCore(try await core.albumsJson()) { albums = a }
        albumsVersion += 1
    }

    func album(_ id: String) async throws -> AlbumContents {
        let c: AlbumContents = try decodeCore(try await core.albumJson(albumId: id))
        if let i = albums.firstIndex(where: { $0.id == id }) { albums[i] = c.album }
        return c
    }

    func createAlbum(_ name: String, files: [String]) async throws -> String {
        let id = try await core.createAlbum(name: name, fileIds: files)
        await reloadAlbums()
        return id
    }

    /// Runs a change to albums, then shows them as they are, whether it worked or not.
    private func changeAlbums(_ change: () async throws -> Void) async throws {
        do {
            try await change()
        } catch {
            await reloadAlbums()
            throw error
        }
        await reloadAlbums()
    }

    func renameAlbum(_ id: String, _ name: String) async throws {
        try await changeAlbums { try await core.renameAlbum(albumId: id, name: name) }
    }

    func deleteAlbum(_ id: String) async throws {
        try await changeAlbums { try await core.deleteAlbum(albumId: id) }
    }

    func addToAlbum(_ id: String, files: [String]) async throws {
        try await changeAlbums { try await core.addToAlbum(albumId: id, fileIds: files) }
    }

    func removeFromAlbum(_ id: String, files: [String]) async throws {
        try await changeAlbums { try await core.removeFromAlbum(albumId: id, fileIds: files) }
    }

    func setAlbumCover(_ id: String, file: String?) async throws {
        try await changeAlbums { try await core.setAlbumCover(albumId: id, fileId: file) }
    }

    /// Replaces who is in an album. Someone let in since `seen` was shown stays in.
    func setAlbumMembers(_ id: String, _ chosen: [AlbumPerson], seen: Set<String>) async throws {
        let now: [Album] = try decodeCore(try await core.albumsJson())
        let since = now.first { $0.id == id }?.members.filter { !seen.contains($0.account) } ?? []
        let people = chosen + since
        let json = String(decoding: try JSONEncoder().encode(people), as: UTF8.self)
        try await changeAlbums { try await core.setAlbumMembers(albumId: id, membersJson: json) }
    }

    func joinAlbum(_ id: String) async throws {
        try await changeAlbums { try await core.joinAlbum(albumId: id) }
        invites.removeAll { $0.id == id }
    }

    func leaveAlbum(_ id: String) async throws {
        try await changeAlbums { try await core.leaveAlbum(albumId: id) }
        invites.removeAll { $0.id == id }
    }

    func albumLinks(_ id: String) async throws -> [AlbumLink] {
        try decodeCore(try await core.albumLinksJson(albumId: id))
    }

    func createAlbumLink(_ id: String, role: AlbumRole, days: Int, uses: UInt32?, approve: Bool) async throws -> AlbumLink {
        defer { expectAlbums() }
        return try decodeCore(try await core.createAlbumLink(albumId: id, role: role.rawValue, expiresInMs: Int64(days) * 86_400_000,
                                                             uses: uses, approve: approve))
    }

    func stopAlbumLink(_ link: String) async throws { try await core.stopAlbumLink(linkId: link) }

    func answer(_ r: AlbumRequest, accept: Bool) async throws {
        try await changeAlbums { try await core.answerAlbumRequest(albumId: r.album, account: r.account, accept: accept) }
        albumRequests.removeAll { $0.id == r.id }
    }

    func peekInvite(_ link: String) async throws -> InvitePeek { try decodeCore(try await core.peekAlbumLinkJson(link: link)) }

    /// Asks to be let in; the album shows up once its owner's app has let this account in.
    func askForAlbum(_ link: String) async throws -> InvitePeek {
        let p: InvitePeek = try decodeCore(try await core.askForAlbum(link: link))
        // A link without approval may let this account in at once.
        Task { try? await refreshAlbums() }
        return p
    }

    func cancelAsk(_ id: String) async throws {
        try await core.cancelAlbumAsk(id: id)
        albumAsks.removeAll { $0.id == id }
    }

    /// Saves an album's files (by key) into `dir`; returns where each went.
    func downloadAlbum(_ id: String, files: [AlbumFile], into dir: URL) async throws -> [URL] {
        try await counted(files.reduce(0) { $0 + $1.size }) { listener in
            try await self.core.downloadAlbum(albumId: id, keys: files.map(\.key), outDir: dir.path, listener: listener)
        }.map { URL(fileURLWithPath: $0) }
    }

    /// Copies other people's files from an album into the library, in `dir` (nil: the top), but
    /// for those it already has. Returns what that did, in words.
    func importAlbum(_ id: String, files: [AlbumFile], dir: String?) async throws -> String {
        let done = try await counted(files.reduce(0) { $0 + $1.size }) { listener in
            try await self.core.importAlbum(albumId: id, keys: files.map(\.key), dir: dir, listener: listener)
        }
        try await refreshLibrary()
        // Its files now show as had.
        await reloadAlbums()
        return importedText(added: done.items.count, already: Int(done.already))
    }

    // -----------------------------------------------------------------------------------------
    // Someone else's share link

    enum LinkAnswer { case open(OpenedLink), needsPassphrase }

    func openLink(_ url: String, passphrase: String?) async throws -> LinkAnswer {
        struct Status: Decodable { var status: String }
        let json = try await core.openLink(url: url, passphrase: passphrase)
        if try decodeCore(json, as: Status.self).status == "needs_passphrase" { return .needsPassphrase }
        return .open(try decodeCore(json))
    }

    func closeLink(_ id: String) async { try? await core.closeLink(linkId: id) }

    func downloadLink(_ link: OpenedLink, files: [OpenedLink.File], into dir: URL) async throws -> [URL] {
        try await counted(files.reduce(0) { $0 + $1.size }) { listener in
            try await self.core.downloadLink(linkId: link.linkId, files: files.map(\.index), outDir: dir.path, listener: listener)
        }.map { URL(fileURLWithPath: $0) }
    }

    func importLink(_ link: OpenedLink, files: [OpenedLink.File], dir: String?) async throws -> String {
        let done = try await counted(files.reduce(0) { $0 + $1.size }) { listener in
            try await self.core.importLink(linkId: link.linkId, files: files.map(\.index), dir: dir, listener: listener)
        }
        try await refreshLibrary()
        return importedText(added: done.items.count, already: Int(done.already))
    }

    // -----------------------------------------------------------------------------------------

    /// A thumbnail's file on this Mac, whoever's it is.
    func thumbPath(_ fileId: String) async throws -> String {
        switch Borrowed(fileId) {
        case let .album(id, key): try await core.albumThumb(albumId: id, key: key)
        case let .link(id, index): try await core.linkThumb(linkId: id, file: index)
        case nil: try await core.thumb(fileId: fileId)
        }
    }

    /// Fetches someone else's file to `url`.
    func fetchBorrowed(_ from: Borrowed, size: UInt64, to url: URL) async throws {
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmp) }
        let got = try await counted(size) { listener in
            switch from {
            case let .album(id, key):
                try await self.core.downloadAlbum(albumId: id, keys: [key], outDir: tmp.path, listener: listener)
            case let .link(id, index):
                try await self.core.downloadLink(linkId: id, files: [index], outDir: tmp.path, listener: listener)
            }
        }
        guard let path = got.first else { throw CocoaError(.fileNoSuchFile) }
        try? FileManager.default.removeItem(at: url)
        try FileManager.default.moveItem(at: URL(fileURLWithPath: path), to: url)
    }
}
