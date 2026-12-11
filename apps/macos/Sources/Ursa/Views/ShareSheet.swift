import SwiftUI

/// What a share link is made of: chosen files, and folders with everything in them.
struct ShareTarget: Identifiable {
    var files: [String]
    var folders: [String]
    /// What the sheet calls it: "“Trip.jpg”" or "3 items".
    var title: String

    var id: String { (folders.map { "d:" + $0 } + files.map { "f:" + $0 }).joined(separator: ",") }

    init(files: [String], folders: [String], names: [String]) {
        self.files = files
        self.folders = folders
        title = names.count == 1 ? "“\(names[0])”" : "\(names.count) items"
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
            ShareResult(link: link) { dismiss() }
        } else if hasGateway == false {
            noGateway
        } else if hasGateway == nil {
            HStack {
                Spacer()
                ProgressView().controlSize(.small)
                Spacer()
            }
            .frame(height: 80)
            cancelRow
        } else {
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
        }
        .formStyle(.grouped)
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

    private var passphraseRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            SecureField("Passphrase", text: $passphrase, prompt: Text("Optional"))
            Text("Send the passphrase separately from the link.").font(.caption).foregroundStyle(.secondary)
        }
    }

    private var footer: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let problem { problemLabel(problem) }
            HStack {
                Spacer()
                if working { ProgressView().controlSize(.small) }
                Button("Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Create Link", action: create)
                    .keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
                    .disabled(working)
            }
        }
    }

    private var cancelRow: some View {
        HStack {
            Spacer()
            Button("Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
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
                link = try await model.share(files: target.files, folders: target.folders, name: name,
                                             expiresIn: .seconds(expiry.rawValue * 86_400),
                                             uses: uses, passphrase: passphrase)
            } catch {
                problem = describe(error)
            }
        }
    }
}

/// The link just made: to copy, or to hand to the system's share menu.
struct ShareResult: View {
    var link: ShareLinkInfo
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
