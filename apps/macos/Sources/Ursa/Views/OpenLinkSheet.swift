import SwiftUI

/// Opens a link someone sent. A share link: see what is in it, then save it to this Mac or copy
/// it into the library. An album invite: see what it is to, then ask to join.
struct OpenLinkSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    @State private var url = ""
    @State private var passphrase = ""
    @State private var asksPassphrase = false
    @State private var link: OpenedLink?
    @State private var invite: InvitePeek?
    @State private var chosen: Set<UInt32> = []
    @State private var working: String?
    @State private var problem: String?
    @State private var done: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(link.map { "“\($0.name)”" } ?? invite.map { "“\($0.name)”" } ?? "Open a Link").font(.title2.bold())
            if let link { contents(link) } else if let invite { about(invite) } else { ask }
            if let problem {
                Label(problem, systemImage: "exclamationmark.triangle.fill").foregroundStyle(.orange)
                    .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
            if let done { Label(done, systemImage: "checkmark.circle.fill").foregroundStyle(.green) }
            footer
        }
        .padding(22)
        .frame(width: 520)
        .onAppear {
            // What was just copied is most likely the link.
            if let s = NSPasteboard.general.string(forType: .string), (s.hasPrefix("https://") && s.contains("/#")) || InvitePeek.isInvite(s) { url = s }
        }
        .onDisappear { if let link { Task { await model.closeLink(link.linkId) } } }
    }

    private var ask: some View {
        VStack(alignment: .leading, spacing: 10) {
            TextField("Link", text: $url, prompt: Text("https://…/#… or ursa-album:…")).onSubmit(open)
            if asksPassphrase {
                TextField("Passphrase", text: $passphrase, prompt: Text("From whoever sent the link")).onSubmit(open)
            }
            Hint("A share link, or an invite to an album. Opening a share link counts as one open. Files come straight from the sender's nodes when the link allows it, and through its gateway otherwise.")
        }
        .disabled(working != nil)
    }

    private func about(_ p: InvitePeek) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("\(p.owner) invites you to this album. You can look\(p.role == .contributor ? ", and add your own files" : " and save files").")
                .fixedSize(horizontal: false, vertical: true)
            switch p.status {
            case .open:
                Hint("Joining tells \(p.owner) your name, account and nodes, and later the others in the album too. You don't become friends, and get no space on each other's nodes.")
            case .asked: Hint("You asked to join. The album shows up under Albums once \(p.owner)'s Ursa has let you in.")
            case .expired: Hint("This invite has expired. Ask \(p.owner) for a new one.")
            case .yours: Hint("This is your own album.")
            case .joined: Hint("You are already in it.")
            }
        }
    }

    private func contents(_ link: OpenedLink) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Hint("\(link.files.count) file\(link.files.count == 1 ? "" : "s") · \(sizeText(link.bytes))")
            List(link.files) { f in
                Toggle(isOn: Binding(get: { chosen.contains(f.index) },
                                     set: { if $0 { chosen.insert(f.index) } else { chosen.remove(f.index) } })) {
                    HStack(spacing: 10) {
                        Thumbnail(item: LibraryFile(f, in: link.linkId)).frame(width: 36, height: 36)
                            .clipShape(RoundedRectangle(cornerRadius: 4))
                        VStack(alignment: .leading, spacing: 1) {
                            Text(f.name).lineLimit(1)
                            Text((f.dir.isEmpty ? "" : "\(f.dir) · ") + sizeText(f.size) + (f.have ? " · in your library" : ""))
                                .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                        }
                    }
                }
            }
            .frame(height: 280)
        }
        .disabled(working != nil)
    }

    private var footer: some View {
        HStack {
            if let working {
                ProgressView().controlSize(.small)
                Text(working).font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
            Button(done == nil && invite.map { $0.status == .open } ?? true ? "Cancel" : "Done", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
            if let link {
                let files = link.files.filter { chosen.contains($0.index) }
                Button("Save to This Mac…") { save(link, files) }.disabled(working != nil || files.isEmpty)
                Button(files.count == link.files.count ? "Add All to Library" : "Add to Library") { copy(link, files) }
                    .buttonStyle(.borderedProminent).disabled(working != nil || files.isEmpty)
            } else if let invite {
                if invite.status == .open {
                    Button("Ask to Join", action: join).keyboardShortcut(.defaultAction).disabled(working != nil)
                }
            } else {
                Button("Open", action: open).keyboardShortcut(.defaultAction)
                    .disabled(working != nil || url.trimmingCharacters(in: .whitespaces).isEmpty)
            }
        }
    }

    private func run(_ what: String, _ action: @escaping () async throws -> Void) {
        guard working == nil else { return }
        working = what
        problem = nil
        done = nil
        Task {
            defer { working = nil }
            do { try await action() } catch { problem = describe(error) }
        }
    }

    private func open() {
        run("Opening…") {
            if InvitePeek.isInvite(url) {
                invite = try await model.peekInvite(url)
                return
            }
            switch try await model.openLink(url, passphrase: passphrase.isEmpty ? nil : passphrase) {
            case .needsPassphrase: asksPassphrase = true
            case .open(let l):
                link = l
                chosen = Set(l.files.map(\.index))
            }
        }
    }

    private func join() {
        run("Asking…") { invite = try await model.askForAlbum(url) }
    }

    private func save(_ link: OpenedLink, _ files: [OpenedLink.File]) {
        guard let dir = Panels.chooseFolder(prompt: "Save Here") else { return }
        run("Downloading…") {
            let n = try await model.downloadLink(link, files: files, into: dir).count
            done = "Saved \(n) file\(n == 1 ? "" : "s") to \(dir.lastPathComponent)."
        }
    }

    private func copy(_ link: OpenedLink, _ files: [OpenedLink.File]) {
        run("Adding to your library…") {
            done = try await model.importLink(link, files: files, dir: nil)
        }
    }
}
