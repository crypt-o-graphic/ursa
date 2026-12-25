import SwiftUI

/// What a share link is made of: chosen files, and folders with everything in them.
struct ShareTarget: Identifiable {
    var files: [String]
    var folders: [String]
    var albums: [String] = []
    /// What the sheet calls it: "“Trip.jpg”" or "3 items".
    var title: String
    /// What the link is called unless changed; empty: from what it holds.
    var name = ""

    var id: String { (albums.map { "a:" + $0 } + folders.map { "d:" + $0 } + files.map { "f:" + $0 }).joined(separator: ",") }

    init(files: [String], folders: [String], names: [String]) {
        self.files = files
        self.folders = folders
        title = names.count == 1 ? "“\(names[0])”" : "\(names.count) items"
    }

    /// An album: this account's own files in it.
    init(album: Album) {
        files = []
        folders = []
        albums = [album.id]
        title = "“\(album.name)”"
        name = album.name
    }
}

/// Makes a share link: name, expiry, a limit on opens and a passphrase, then the link to send.
struct ShareSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openSettings) private var openSettings
    var target: ShareTarget

    enum Expiry: Int, CaseIterable, Identifiable {
        case day = 1, week = 7, month = 30
        var id: Int { rawValue }
        var title: String { rawValue == 1 ? "1 day" : "\(rawValue) days" }
    }

    /// nil until the gateway was asked for; then whether there is one.
    @State private var hasGateway: Bool?
    @State private var name = ""
    @State private var expiry = Expiry.week
    @State private var limitOpens = false
    @State private var opens = 10
    @State private var passphrase = ""
    @State private var direct = true
    @State private var working = false
    @State private var problem: String?
    @State private var link: ShareLinkInfo?

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Share \(target.title)").font(.title2.bold())
            content
        }
        .padding(22)
        .frame(width: 480)
        .task { await loadGateway() }
    }

    @ViewBuilder
    private var content: some View {
        if let link {
            ShareResult(link: link, passphrase: passphrase) { dismiss() }
        } else if working {
            creating
        } else if hasGateway == false {
            noGateway
        } else {
            // Shown while the gateway is still being asked for too (Create waits for it): the
            // sheet takes its size from what it first shows, and a grouped form never grows it.
            form
            footer
        }
    }

    private var noGateway: some View {
        VStack(alignment: .leading, spacing: 14) {
            Hint("Sharing needs a gateway: the web server that opens links in a browser for people without Ursa. This build has none built in. Set one up in Settings.")
            if let problem { problemLabel(problem) }
            HStack {
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Open Settings") {
                    dismiss()
                    openSettings()
                }
                .keyboardShortcut(.defaultAction)
            }
        }
    }

    private var form: some View {
        Form {
            TextField("Name", text: $name, prompt: Text("Automatic"))
            Picker("Expires", selection: $expiry) {
                ForEach(Expiry.allCases) { e in Text(e.title).tag(e) }
            }
            opensRow
            passphraseRow
            directRow
        }
        .formStyle(.grouped)
        .frame(minHeight: 290)
        .disabled(working)
    }

    private var opensRow: some View {
        HStack {
            Toggle("Limit opens", isOn: $limitOpens)
            Spacer()
            Stepper(value: $opens, in: 1...100) {
                Text(opens == 1 ? "1 open" : "\(opens) opens").monospacedDigit()
            }
            .disabled(!limitOpens)
            .opacity(limitOpens ? 1 : 0.4)
        }
    }

    // A plain field, not a SecureField: password AutoFill fills secure fields, and a passphrase
    // nobody typed makes a link that opens for no one. It is meant to be read and sent anyway.
    private var passphraseRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            TextField("Passphrase", text: $passphrase, prompt: Text("None"))
                .autocorrectionDisabled()
                .textContentType(nil)
            Text(passphrase.isEmpty
                ? "Optional. With one, the link asks for it before showing anything."
                : "The link will ask for this. Send it separately from the link.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var directRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Direct downloads in Ursa", isOn: $direct)
            Text(direct
                ? "Faster for people who open it in Ursa. Their app sees your account id and your nodes' addresses."
                : "Everything goes through the gateway, which hides your account and nodes.")
                .font(.caption).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    /// While the link is made: what is happening, so the sheet never just sits there.
    private var creating: some View {
        VStack(spacing: 12) {
            ProgressView().controlSize(.large)
            Text("Creating the link…").font(.headline)
            Text("Encrypting the file list, telling your home nodes, and registering it with the gateway. This takes a few seconds.")
                .font(.callout).foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 28)
    }

    private var footer: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let problem { problemLabel(problem) }
            HStack {
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Create Link", action: create)
                    .keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
                    .disabled(working || hasGateway == nil)
            }
        }
    }

    private func problemLabel(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
            .textSelection(.enabled)
            .fixedSize(horizontal: false, vertical: true)
    }

    // ---------------------------------------------------------------------------------------

    private func loadGateway() async {
        do {
            hasGateway = try await model.shareGateway() != nil
        } catch {
            // Let the form show; making the link says what is wrong if it still is.
            hasGateway = true
            problem = describe(error)
        }
    }

    private func create() {
        working = true
        problem = nil
        let uses: UInt32? = limitOpens ? UInt32(opens) : nil
        Task {
            defer { working = false }
            do {
                link = try await model.share(files: target.files, folders: target.folders, albums: target.albums,
                                             name: name.isEmpty ? target.name : name,
                                             expiresIn: .seconds(expiry.rawValue * 86_400),
                                             uses: uses, passphrase: passphrase, direct: direct)
            } catch {
                problem = describe(error)
            }
        }
    }
}

/// The link just made: to copy, or to hand to the system's share menu.
struct ShareResult: View {
    var link: ShareLinkInfo
    /// What was typed for it, if anything: shown so it can be sent (it is kept nowhere else).
    var passphrase = ""
    var done: () -> Void
    @State private var copied = false

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Hint(summary)
            Text(link.url)
                .font(.system(.body, design: .monospaced))
                .textSelection(.enabled)
                .lineLimit(4)
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.background.secondary, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(.separator.opacity(0.6)))
            if link.passphrase {
                HStack(spacing: 8) {
                    Image(systemName: "lock.fill").foregroundStyle(.secondary)
                    if passphrase.isEmpty {
                        Text("It asks for a passphrase.")
                    } else {
                        Text("Passphrase:")
                        Text(passphrase).font(.system(.body, design: .monospaced)).textSelection(.enabled)
                        Button("Copy") { Pasteboard.copy(passphrase) }.controlSize(.small)
                    }
                }
                Hint("Send the passphrase separately from the link.")
            }
            buttons
        }
    }

    private var buttons: some View {
        HStack {
            Button(copied ? "Copied" : "Copy Link", systemImage: copied ? "checkmark" : "doc.on.doc") {
                Pasteboard.copy(link.url)
                copied = true
            }
            if let url = URL(string: link.url) {
                ShareLink(item: url) { Label("Share…", systemImage: "square.and.arrow.up") }
            }
            Spacer()
            Button("Done", action: done).keyboardShortcut(.defaultAction)
        }
    }

    private var summary: String {
        let expires = link.expires.formatted(date: .abbreviated, time: .shortened)
        let opens = link.uses.map { $0 == 1 ? " · 1 open" : " · \($0) opens" } ?? ""
        return "\(link.contents) · until \(expires)\(opens). Anyone with the link can open the files in a browser."
    }
}
