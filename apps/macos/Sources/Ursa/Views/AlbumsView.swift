import SwiftUI

/// Albums: this account's, and those others share with it. Double-click one to look inside.
struct AlbumsView: View {
    @Environment(AppModel.self) private var model
    @State private var opened: String?
    @State private var loading = false
    @State private var naming = false
    @State private var openingLink = false

    private let columns = [GridItem(.adaptive(minimum: 170, maximum: 240), spacing: 18)]

    var body: some View {
        Group {
            if let id = opened, let album = model.albums.first(where: { $0.id == id }) {
                AlbumView(album: album) { opened = nil }
            } else {
                list
            }
        }
        .sheet(isPresented: $naming) {
            AlbumNameSheet(title: "New Album", action: "Create", name: "") { name in
                opened = try await model.createAlbum(name, files: [])
            }
        }
        .sheet(isPresented: $openingLink) { OpenLinkSheet() }
        .task { await load() }
    }

    private var list: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                ForEach(model.albumRequests) { RequestCard(request: $0) }
                ForEach(model.invites) { InviteCard(invite: $0) }
                ForEach(model.albumAsks) { AskCard(ask: $0) }
                section("My Albums", model.albums.filter(\.mine))
                section("Shared With Me", model.albums.filter { !$0.mine })
            }
            .padding(16)
            // A scroll view is as wide as what it holds, and with no albums that is nothing: the
            // overlay below would be squeezed into it.
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .overlay {
            if model.albums.isEmpty && model.invites.isEmpty && model.albumRequests.isEmpty && model.albumAsks.isEmpty {
                if loading {
                    ProgressView()
                } else {
                    EmptyState(symbol: "rectangle.stack", title: "No albums yet",
                               message: "An album gathers files without moving them, and can be shared with friends, or anyone you send an invite link: they see it in their Ursa, and can add to it if you let them.",
                               action: "New Album…") { naming = true }
                }
            }
        }
        .toolbar {
            Button("New Album…", systemImage: "plus") { naming = true }
                .disabled(!model.connected).help("Make an album")
            Button("Open Link…", systemImage: "link.badge.plus") { openingLink = true }
                .disabled(!model.connected).help("Open a share link or album invite someone sent you")
            Button("Refresh", systemImage: "arrow.clockwise", action: refresh)
                .help("Check what others changed (⌘R)")
        }
        .focusedSceneValue(\.pageActions, PageActions(refresh: refresh))
    }

    @ViewBuilder
    private func section(_ title: String, _ albums: [Album]) -> some View {
        if !albums.isEmpty {
            VStack(alignment: .leading, spacing: 10) {
                Text(title).font(.headline)
                LazyVGrid(columns: columns, alignment: .leading, spacing: 18) {
                    ForEach(albums) { a in
                        Button { opened = a.id } label: { AlbumCard(album: a) }.buttonStyle(.plain)
                    }
                }
            }
        }
    }

    private func load() async {
        loading = true
        defer { loading = false }
        await model.attempt { try await model.refreshAlbums() }
    }

    private func refresh() { Task { await load() } }
}

struct AlbumCard: View {
    @Environment(AppModel.self) private var model
    var album: Album
    @State private var image: NSImage?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Color.clear
                .aspectRatio(1, contentMode: .fit)
                .overlay {
                    ZStack {
                        Rectangle().fill(.quaternary)
                        if let image {
                            Image(nsImage: image).resizable().aspectRatio(contentMode: .fill)
                        } else {
                            Image(systemName: "rectangle.stack").font(.largeTitle).foregroundStyle(.secondary)
                        }
                    }
                }
                .clipShape(RoundedRectangle(cornerRadius: 10))
                .overlay(alignment: .bottomTrailing) {
                    if album.shared {
                        Image(systemName: "person.2.fill").font(.caption).foregroundStyle(.white)
                            .padding(6).background(.black.opacity(0.5), in: Circle()).padding(6)
                    }
                }
            Text(album.name).fontWeight(.medium).lineLimit(1)
            Text(album.details).font(.caption).foregroundStyle(.secondary).lineLimit(1)
        }
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .task(id: album.cover) {
            image = nil
            guard let key = album.cover else { return }
            image = await Thumbs.shared.image(Borrowed.album(id: album.id, key: key).fileId, model: model)
        }
    }
}

/// An album someone wants to share with this account.
struct InviteCard: View {
    @Environment(AppModel.self) private var model
    var invite: AlbumInvite
    @State private var working = false

    var body: some View {
        Card {
            HStack(spacing: 12) {
                Image(systemName: "person.2.badge.plus").font(.title2).foregroundStyle(Color.accentColor)
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(invite.owner) shared “\(invite.name)” with you").fontWeight(.medium)
                    Text(invite.role == .contributor ? "You can look, and add your own files." : "You can look and save files.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Not Now") { act { try await model.leaveAlbum(invite.id) } }
                Button("Join") { act { try await model.joinAlbum(invite.id) } }.buttonStyle(.borderedProminent)
            }
            .disabled(working)
        }
    }

    private func act(_ run: @escaping () async throws -> Void) {
        working = true
        Task {
            await model.attempt(run)
            working = false
        }
    }
}

/// Someone with an invite link who wants in to one of this account's albums.
struct RequestCard: View {
    @Environment(AppModel.self) private var model
    var request: AlbumRequest
    @State private var working = false

    var body: some View {
        Card {
            HStack(spacing: 12) {
                Image(systemName: "person.crop.circle.badge.questionmark").font(.title2).foregroundStyle(Color.accentColor)
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(request.name) asks to join “\(request.albumName)”").fontWeight(.medium)
                    Text("With your invite link: they could look\(request.role == .contributor ? ", and add their own files" : " and save files"). They chose that name themselves. Account \(request.account.prefix(10))…")
                        .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
                Spacer()
                Button("Decline") { act(false) }
                Button("Let In") { act(true) }.buttonStyle(.borderedProminent)
            }
            .disabled(working)
        }
    }

    private func act(_ accept: Bool) {
        working = true
        Task {
            await model.attempt { try await model.answer(request, accept: accept) }
            working = false
        }
    }
}

/// An album this account asked to be let in to.
struct AskCard: View {
    @Environment(AppModel.self) private var model
    var ask: AlbumAsk

    var body: some View {
        Card {
            HStack(spacing: 12) {
                Image(systemName: "hourglass").font(.title2).foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Waiting to join “\(ask.name)”").fontWeight(.medium)
                    Text("\(ask.owner)'s Ursa has to be open to let you in. It shows up here by itself.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Stop Waiting") { Task { await model.attempt { try await model.cancelAsk(ask.id) } } }
            }
        }
    }
}

/// Inside an album: everyone's files, newest first.
struct AlbumView: View {
    @Environment(AppModel.self) private var model
    var album: Album
    var back: () -> Void

    @State private var contents: AlbumContents?
    @State private var selection: Set<String> = []
    @State private var viewing: LibraryFile?
    @State private var renaming = false
    @State private var people = false
    @State private var confirmDelete = false
    @State private var confirmLeave = false
    @State private var sharing: ShareTarget?
    @State private var copying = false
    /// What the last copy into the library did.
    @State private var copied: String?

    /// The others' files the library is not known to have.
    private var fresh: [AlbumFile] { files.filter { !$0.have } }
    private var files: [AlbumFile] { contents?.files ?? [] }
    private var picked: [AlbumFile] { files.filter { selection.contains($0.key) } }

    var body: some View {
        ZStack {
            grid
            if let item = viewing {
                Viewer(item: item, items: files.map { LibraryFile($0, in: album.id) }.filter(\.isMedia),
                       open: { viewing = $0 }, close: { viewing = nil },
                       download: { item in download(files.filter { LibraryFile($0, in: album.id).fileId == item.fileId }) },
                       delete: nil)
            }
        }
        .navigationTitle(album.name)
        .navigationSubtitle(selection.isEmpty ? album.details : "\(selection.count) selected · \(album.details)")
        .toolbar { toolbar }
        .focusedSceneValue(\.pageActions, PageActions(refresh: refresh))
        .task(id: model.albumsVersion) { await load() }
        .sheet(isPresented: $renaming) {
            AlbumNameSheet(title: "Rename Album", action: "Rename", name: album.name) { try await model.renameAlbum(album.id, $0) }
        }
        .sheet(isPresented: $people) { AlbumPeopleSheet(album: album) }
        .sheet(item: $sharing) { ShareSheet(target: $0) }
        .confirmationDialog("Delete “\(album.name)”?", isPresented: $confirmDelete) {
            Button("Delete Album", role: .destructive) {
                Task { await model.attempt { try await model.deleteAlbum(album.id) } }
                back()
            }
        } message: {
            Text(album.shared ? "It goes for everyone in it. Your files stay in your library." : "Its files stay in your library.")
        }
        .confirmationDialog("Leave “\(album.name)”?", isPresented: $confirmLeave) {
            Button("Leave Album", role: .destructive) {
                Task { await model.attempt { try await model.leaveAlbum(album.id) } }
                back()
            }
        } message: {
            Text("What you added goes from the album and stays in your library.")
        }
    }

    @ViewBuilder
    private var grid: some View {
        if contents == nil {
            ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if files.isEmpty {
            EmptyState(symbol: "photo.on.rectangle.angled", title: "Nothing in it yet",
                       message: album.canAdd ? "Select files in Photos or Files and choose Add to Album." : "Files \(album.owner) adds show here.")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            VStack(spacing: 0) {
                if let copied {
                    HStack {
                        Label(copied, systemImage: "checkmark.circle.fill").foregroundStyle(.green)
                        Button("Dismiss", systemImage: "xmark") { self.copied = nil }.labelStyle(.iconOnly).buttonStyle(.plain)
                            .foregroundStyle(.secondary)
                    }
                    .font(.callout).padding(8)
                }
                if let missing = contents?.missing, !missing.isEmpty {
                    Label("Couldn't reach \(missing.formatted()): what they added isn't shown.", systemImage: "wifi.exclamationmark")
                        .font(.callout).foregroundStyle(.secondary).padding(8)
                }
                ScrollView {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 150, maximum: 220), spacing: 4)], spacing: 4) {
                        ForEach(files) { tile($0) }
                    }
                    .padding(12)
                    .background { Color.clear.contentShape(Rectangle()).onTapGesture { selection = [] } }
                }
            }
        }
    }

    private func tile(_ f: AlbumFile) -> some View {
        let item = LibraryFile(f, in: album.id)
        let selected = selection.contains(f.key)
        return Color.clear.aspectRatio(1, contentMode: .fit)
            .overlay { Thumbnail(item: item) }
            .clipped()
            .overlay(alignment: .bottomLeading) {
                HStack(spacing: 4) {
                    if item.isVideo { Image(systemName: "play.fill") }
                    if !item.isMedia { Text(f.name).lineLimit(1) } else if !f.by.isEmpty { Text(f.by).lineLimit(1) }
                }
                .font(.caption2).foregroundStyle(item.isMedia ? .white : .primary)
                .shadow(radius: item.isMedia ? 2 : 0).padding(6)
            }
            .overlay {
                if selected {
                    Rectangle().strokeBorder(Color.accentColor, lineWidth: 3).background(Color.accentColor.opacity(0.15))
                }
            }
            .contentShape(Rectangle())
            .onTapGesture(count: 2) { if item.isMedia { viewing = item } }
            .simultaneousGesture(TapGesture().onEnded {
                if NSEvent.modifierFlags.contains(.command) {
                    selection.formSymmetricDifference([f.key])
                } else {
                    selection = [f.key]
                }
            })
            .contextMenu {
                let targets = selected ? picked : [f]
                if item.isMedia { Button("Open") { viewing = item } }
                Button("Download…") { download(targets) }
                if targets.contains(where: { $0.fileId == nil }) { Button("Add to My Library") { copy(targets) }.disabled(copying) }
                if album.mine, let id = f.fileId {
                    Button("Use as Cover") { act { try await model.setAlbumCover(album.id, file: id) } }
                }
                if targets.contains(where: { $0.fileId != nil }) {
                    Divider()
                    Button("Remove from Album") { remove(targets) }
                }
            }
            .help(f.by.isEmpty ? f.name : "\(f.name), added by \(f.by)")
    }

    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        ToolbarItem(placement: .navigation) {
            Button("Albums", systemImage: "chevron.left", action: back).help("Back to albums")
        }
        ToolbarItemGroup {
            if album.mine {
                Button("People…", systemImage: "person.2") { people = true }
                    .disabled(!model.connected).help("Share this album with friends, or by invite link")
            }
            Button("Download…", systemImage: "square.and.arrow.down") { download(picked.isEmpty ? files : picked) }
                .disabled(files.isEmpty || !model.connected).help("Save the selected files, or all of them")
            if files.contains(where: { $0.fileId == nil }) {
                Button(copyTitle, systemImage: "photo.badge.plus") { copy(picked.isEmpty ? fresh : picked) }
                    .labelStyle(.titleAndIcon)
                    .disabled(!model.connected || copying || (picked.isEmpty ? fresh.isEmpty : !picked.contains { $0.fileId == nil }))
                    .help("Keep the others' files in your library. Those you already have are skipped.")
            }
            Menu("More", systemImage: "ellipsis.circle") {
                if album.mine {
                    Button("Rename…") { renaming = true }
                    Button("Share Link…") {
                        sharing = ShareTarget(album: album)
                        RunLoopKick.soon()
                    }
                    .disabled(!files.contains { $0.fileId != nil })
                    Divider()
                    Button("Delete Album…", role: .destructive) { confirmDelete = true }
                } else {
                    Button("Leave Album…", role: .destructive) { confirmLeave = true }
                }
            }
            Button("Refresh", systemImage: "arrow.clockwise", action: refresh).help("Check what others changed (⌘R)")
        }
    }

    // ---------------------------------------------------------------------------------------

    private func load() async {
        await model.attempt { contents = try await model.album(album.id) }
        // Not left on a spinner when it could not be read.
        if contents == nil { contents = AlbumContents(album: album, files: [], missing: []) }
        selection.formIntersection(files.map(\.key))
    }

    private func act(_ run: @escaping () async throws -> Void) {
        Task { await model.attempt(run) }
    }

    private func refresh() { act { try await model.refreshAlbums() } }

    private var copyTitle: String {
        if !picked.isEmpty { return "Add Selected to Library" }
        return fresh.isEmpty ? "All in Your Library" : "Add All to Library (\(fresh.count.formatted()))"
    }

    private func remove(_ targets: [AlbumFile]) {
        act { try await model.removeFromAlbum(album.id, files: targets.compactMap(\.fileId)) }
    }

    private func copy(_ targets: [AlbumFile]) {
        let theirs = targets.filter { $0.fileId == nil }
        guard !theirs.isEmpty else { return }
        copying = true
        copied = nil
        Task {
            await model.attempt { copied = try await model.importAlbum(album.id, files: theirs, dir: nil) }
            copying = false
        }
    }

    private func download(_ targets: [AlbumFile]) {
        guard !targets.isEmpty, let dir = Panels.chooseFolder() else { return }
        act { _ = try await model.downloadAlbum(album.id, files: targets, into: dir) }
    }
}

struct AlbumNameSheet: View {
    @Environment(\.dismiss) private var dismiss
    var title: String
    var action: String
    @State var name: String
    var run: (String) async throws -> Void
    @State private var working = false
    @State private var problem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(title).font(.title2.bold())
            TextField("Name", text: $name).onSubmit(go)
            if let problem { Label(problem, systemImage: "exclamationmark.triangle.fill").foregroundStyle(.orange) }
            HStack {
                if working { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                Button(action, action: go).keyboardShortcut(.defaultAction)
                    .disabled(working || name.trimmingCharacters(in: .whitespaces).isEmpty)
            }
        }
        .padding(22).frame(width: 380)
    }

    private func go() {
        guard !working, !name.trimmingCharacters(in: .whitespaces).isEmpty else { return }
        working = true
        problem = nil
        Task {
            defer { working = false }
            do { try await run(name); dismiss() } catch { problem = describe(error) }
        }
    }
}

/// Who is in an album, friend or not, and whether they may look or add; and its invite links.
struct AlbumPeopleSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    var album: Album
    @State private var roles: [String: AlbumRole] = [:]
    /// Who was in it when this opened: someone let in since must not be taken out by Save.
    @State private var seen: [AlbumPerson] = []
    @State private var links: [AlbumLink] = []
    @State private var making = false
    @State private var working = false
    @State private var problem: String?

    private struct Person: Identifiable {
        var id: String
        var name: String
    }

    private var people: [Person] {
        let friends = model.friends.map { Person(id: $0.accountId, name: $0.name.isEmpty ? String($0.accountId.prefix(8)) : $0.name) }
        let others = seen.filter { m in !friends.contains { $0.id == m.account } }
        return friends + others.map { Person(id: $0.account, name: "\($0.name.isEmpty ? String($0.account.prefix(8)) : $0.name) (by invite)") }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Share “\(album.name)”").font(.title2.bold())
            Form {
                Section("People") {
                    if people.isEmpty {
                        Hint("Nobody yet. Add a friend in Pool, or make an invite link for someone who isn't one.")
                    }
                    ForEach(people) { p in
                        Picker(p.name, selection: role(p.id)) {
                            Text("Not in it").tag(AlbumRole?.none)
                            Text("Can look").tag(AlbumRole?.some(.viewer))
                            Text("Can add").tag(AlbumRole?.some(.contributor))
                        }
                    }
                }
                Section("Invite Links") {
                    ForEach(links) { AlbumLinkRow(link: $0) { stop($0) } }
                    Button("New Invite Link…") { making = true }.disabled(!model.connected)
                }
            }
            .formStyle(.grouped)
            .frame(minHeight: 300)
            Hint("They see the original files, location included, and each other's names and nodes. Taking someone out stops them seeing the album; what they saved stays theirs.")
            if let problem {
                Label(problem, systemImage: "exclamationmark.triangle.fill").foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                if working { ProgressView().controlSize(.small) }
                Spacer()
                Button(people.isEmpty ? "Done" : "Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                if !people.isEmpty {
                    Button("Save", action: save).keyboardShortcut(.defaultAction).disabled(working)
                }
            }
        }
        .padding(22).frame(width: 500)
        .onAppear {
            seen = album.members
            roles = Dictionary(album.members.map { ($0.account, $0.role) }, uniquingKeysWith: { a, _ in a })
        }
        .task { await load() }
        .sheet(isPresented: $making) { NewAlbumLinkSheet(album: album) { links.insert($0, at: 0) } }
    }

    private func role(_ account: String) -> Binding<AlbumRole?> {
        Binding(get: { roles[account] }, set: { roles[account] = $0 })
    }

    private func load() async {
        do { links = try await model.albumLinks(album.id) } catch { problem = describe(error) }
    }

    private func stop(_ link: AlbumLink) {
        Task {
            do { try await model.stopAlbumLink(link.id) } catch { problem = describe(error) }
            await load()
        }
    }

    private func save() {
        working = true
        problem = nil
        Task {
            defer { working = false }
            do {
                try await model.setAlbumMembers(album.id, roles.map { AlbumPerson(account: $0.key, role: $0.value) },
                                                seen: Set(seen.map(\.account)))
                dismiss()
            } catch {
                problem = describe(error)
            }
        }
    }
}

struct AlbumLinkRow: View {
    var link: AlbumLink
    var stop: (AlbumLink) -> Void
    @State private var copied = false

    var body: some View {
        HStack {
            Text(link.details).font(.callout).foregroundStyle(link.open ? .primary : .secondary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
            if link.open {
                Button(copied ? "Copied" : "Copy") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(link.link, forType: .string)
                    copied = true
                }
            }
            Button(link.open ? "Stop" : "Remove", role: .destructive) { stop(link) }
                .help(link.open ? "Nobody else can join with it. Who is in stays in." : "Forget this link")
        }
    }
}

/// Makes an invite link: what those who join may do, how long it works, for how many, and
/// whether each waits for a yes.
struct NewAlbumLinkSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    var album: Album
    var made: (AlbumLink) -> Void
    @State private var role = AlbumRole.viewer
    @State private var days = 7
    @State private var uses: UInt32 = 0
    @State private var approve = true
    @State private var working = false
    @State private var problem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("New Invite Link").font(.title2.bold())
            Form {
                Picker("They can", selection: $role) {
                    Text("Look and save").tag(AlbumRole.viewer)
                    Text("Look and add").tag(AlbumRole.contributor)
                }
                Picker("Works for", selection: $days) {
                    Text("1 day").tag(1)
                    Text("7 days").tag(7)
                    Text("30 days").tag(30)
                }
                Picker("Lets in", selection: $uses) {
                    Text("Anyone, until it expires").tag(UInt32(0))
                    Text("1 person").tag(UInt32(1))
                    ForEach([5, 10, 25] as [UInt32], id: \.self) { Text("\($0) people").tag($0) }
                }
                Toggle("I approve each person", isOn: $approve)
            }
            .formStyle(.grouped).scrollDisabled(true).fixedSize(horizontal: false, vertical: true)
            Hint(approve
                ? "They need Ursa, but don't have to be your friend. You let each one in under Albums."
                : "Whoever has the link gets in, the next time your Ursa is open. They need Ursa, but don't have to be your friend.")
            if let problem {
                Label(problem, systemImage: "exclamationmark.triangle.fill").foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                if working { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Make and Copy Link", action: make).keyboardShortcut(.defaultAction).disabled(working)
            }
        }
        .padding(22).frame(width: 440)
    }

    private func make() {
        working = true
        problem = nil
        Task {
            defer { working = false }
            do {
                let link = try await model.createAlbumLink(album.id, role: role, days: days, uses: uses == 0 ? nil : uses, approve: approve)
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(link.link, forType: .string)
                made(link)
                dismiss()
            } catch {
                problem = describe(error)
            }
        }
    }
}

/// "Add to Album": the albums these files may go in, and a new one.
struct AddToAlbumMenu: View {
    @Environment(AppModel.self) private var model
    var files: [String]
    /// Asks for a new album's name, for these files.
    var newAlbum: ([String]) -> Void

    var body: some View {
        Menu("Add to Album", systemImage: "rectangle.stack.badge.plus") {
            Button("New Album…") { newAlbum(files) }
            Divider()
            ForEach(model.albums.filter(\.canAdd)) { a in
                Button(a.mine ? a.name : "\(a.name) (\(a.owner))") {
                    Task { await model.attempt { try await model.addToAlbum(a.id, files: files) } }
                }
            }
        }
    }
}

/// Files waiting for their new album's name.
struct NewAlbumFiles: Identifiable {
    var files: [String]
    var id: String { files.joined(separator: ",") }
}
