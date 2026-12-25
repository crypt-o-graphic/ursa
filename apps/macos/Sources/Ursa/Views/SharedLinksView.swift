import SwiftUI

/// The account's share links, from every device: copy one again, or stop it.
struct SharedLinksView: View {
    @Environment(AppModel.self) private var model
    @State private var loading = false
    @State private var stopping: ShareLinkInfo?
    @State private var opening = false
    /// Said after a stop the gateway didn't hear.
    @State private var note: String?

    var body: some View {
        VStack(spacing: 0) {
            noteBanner
            list
        }
        .navigationSubtitle(summary)
        .sheet(isPresented: $opening) { OpenLinkSheet() }
        .toolbar {
            Button("Open Share Link…", systemImage: "link.badge.plus") { opening = true }
                .disabled(!model.connected)
                .help("Open a link someone sent you")
            Button("Refresh", systemImage: "arrow.clockwise", action: refresh)
                .help("Read the links again (⌘R)")
        }
        .focusedSceneValue(\.pageActions, PageActions(refresh: refresh))
        .task { await load() }
        .confirmationDialog(stopTitle, isPresented: Binding(get: { stopping != nil }, set: { if !$0 { stopping = nil } })) {
            Button("Stop Sharing", role: .destructive) { if let s = stopping { stop(s) } }
        } message: {
            Text("The link stops working. People who already downloaded the files keep them.")
        }
    }

    @ViewBuilder
    private var noteBanner: some View {
        if let note {
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: "info.circle.fill").foregroundStyle(.secondary)
                Text(note).frame(maxWidth: .infinity, alignment: .leading).fixedSize(horizontal: false, vertical: true)
                Button {
                    self.note = nil
                } label: {
                    Image(systemName: "xmark")
                }
                .buttonStyle(.borderless)
                .help("Dismiss")
            }
            .padding(10)
            .background(.background.secondary, in: RoundedRectangle(cornerRadius: 8))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(.separator.opacity(0.6)))
            .padding(.horizontal, 16).padding(.top, 8)
        }
    }

    private var list: some View {
        List(model.shares) { link in
            ShareRow(link: link, copy: { Pasteboard.copy(link.url) }, stop: { stopping = link })
                .contextMenu {
                    Button("Copy Link") { Pasteboard.copy(link.url) }
                    Divider()
                    Button("Stop Sharing…", role: .destructive) { stopping = link }
                }
        }
        .overlay { empty }
    }

    @ViewBuilder
    private var empty: some View {
        if model.shares.isEmpty {
            if loading {
                ProgressView()
            } else {
                EmptyState(symbol: "link", title: "No shared links",
                           message: "A link lets someone without Ursa open the files you choose in a browser, until it expires or you stop it. Select files in Photos or Files and choose Share Link…")
            }
        }
    }

    // ---------------------------------------------------------------------------------------

    private var summary: String {
        let n = model.shares.count
        guard n > 0 else { return "" }
        let live = model.shares.filter { !$0.expired }.count
        return "\(n) link\(n == 1 ? "" : "s") · \(live) active"
    }

    private var stopTitle: String {
        guard let s = stopping else { return "" }
        return "Stop sharing “\(s.name)”?"
    }

    private func load() async {
        loading = true
        defer { loading = false }
        await model.attempt { try await model.refreshShares() }
    }

    private func refresh() {
        Task { await load() }
    }

    private func stop(_ link: ShareLinkInfo) {
        Task {
            await model.attempt {
                let report = try await model.stopShare(link.id)
                note = report.gateway ? nil
                    : "The gateway couldn't be reached to stop “\(link.name)” at once. Your nodes will refuse it within a minute."
            }
        }
    }
}

/// One link: what it holds, how long it lasts, and its actions.
struct ShareRow: View {
    var link: ShareLinkInfo
    var copy: () -> Void
    var stop: () -> Void

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            Image(systemName: "link")
                .font(.title3)
                .foregroundStyle(link.expired ? Color.secondary : Color.accentColor)
                .frame(width: 24)
            details
            Spacer(minLength: 12)
            actions
        }
        .padding(.vertical, 4)
    }

    private var details: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(link.name).fontWeight(.medium).lineLimit(1)
                if link.passphrase {
                    Image(systemName: "lock.fill").font(.caption).foregroundStyle(.secondary)
                        .help("Opens with a passphrase")
                }
                if link.expired { Badge(text: "Expired", accent: false) }
            }
            Text(facts).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            Text("Made on \(link.madeOn)").font(.caption).foregroundStyle(.tertiary).lineLimit(1)
        }
    }

    private var actions: some View {
        HStack(spacing: 4) {
            Button("Copy Link", systemImage: "doc.on.doc", action: copy)
                .labelStyle(.iconOnly)
                .help("Copy Link")
                .disabled(link.expired)
            Button("Stop Sharing…", systemImage: "xmark.circle", action: stop)
                .labelStyle(.iconOnly)
                .help("Stop Sharing")
        }
        .buttonStyle(.borderless)
    }

    private var facts: String {
        var parts = [link.contents]
        if !link.expired {
            parts.append("Expires \(link.expires.formatted(.relative(presentation: .named)))")
        }
        if link.direct { parts.append("Direct downloads") }
        if let uses = link.uses { parts.append(uses == 1 ? "1 open" : "\(uses) opens") }
        return parts.joined(separator: " · ")
    }
}
