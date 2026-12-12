import SwiftUI

/// Opens a single note from anywhere inside a tab's NavigationStack.
struct OpenNoteAction {
    var destination: QuoteDestination = .timeline
    let open: (String, QuoteDestination) -> Void
    func callAsFunction(_ id: String) { open(id, destination) }
    func quoting(to destination: QuoteDestination) -> Self {
        Self(destination: destination, open: open)
    }
}

private struct OpenNoteKey: EnvironmentKey {
    static let defaultValue = OpenNoteAction { _, _ in }
}

extension EnvironmentValues {
    var openNote: OpenNoteAction {
        get { self[OpenNoteKey.self] }
        set { self[OpenNoteKey.self] = newValue }
    }
}

struct NoteRoute: Hashable { let id: String; var destination: QuoteDestination = .timeline }

/// Single note: its parent above, the note itself, replies below, and a reply box.
struct NoteView: View {
    let id: String
    @EnvironmentObject var model: AppModel
    @EnvironmentObject var settings: Settings
    @Environment(\.openProfile) private var openProfile
    @Environment(\.openNote) private var openNote
    @State private var note: FeedRow?
    @State private var parent: FeedRow?
    @State private var replies: [FeedRow] = []
    @State private var reactions: [ReactionCount] = []
    @State private var seenOn: [String] = []
    @State private var text = ""
    @State private var error: String?
    @StateObject private var tray = AttachmentTray()
    @FocusState private var focused: Bool
    @State private var showJSON = false
    @State private var waited = false

    var body: some View {
        VStack(spacing: 0) {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        if let p = parent {
                            Button { openNote(p.id) } label: { compact(p) }.buttonStyle(.plain)
                            Rectangle().fill(Color(.separator)).frame(width: 2, height: 14).padding(.leading, 34)
                        }
                        if let n = note {
                            if Self.isEventLike(n) {
                                // not a post: show it as an event (who, what, to whom)
                                eventCard(n).id("main")
                            } else {
                                main(n).id("main")
                            }
                        } else if waited {
                            VStack(spacing: 8) {
                                Image(systemName: "questionmark.bubble").font(.title2).foregroundStyle(.secondary)
                                Text("このイベントが見つかりません").font(.footnote).foregroundStyle(.secondary)
                            }
                            .frame(maxWidth: .infinity).padding(40)
                        } else {
                            HStack { Spacer(); ProgressView(); Spacer() }.padding(40)
                        }
                        Divider()
                        if !replies.isEmpty {
                            Text(L("返信 %@", replies.count)).font(.footnote.bold()).foregroundStyle(.secondary).padding(.horizontal, 16).padding(.top, 10)
                        }
                        ForEach(replies, id: \.id) { r in
                            Button { openNote(r.id) } label: { compact(r) }.buttonStyle(.plain)
                            Divider().padding(.leading, 60)
                        }
                    }
                }
                .onChange(of: parent?.id) { _, _ in proxy.scrollTo("main", anchor: .top) }
            }
            // reactions, Yo and profiles are not replied to
            if !(note.map(Self.isEventLike) ?? false) { composer }
        }
        .navigationTitle("投稿")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar(.hidden, for: .tabBar)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Menu {
                    if let n = note {
                        Button { UIPasteboard.general.string = n.content } label: { Label("本文をコピー", systemImage: "doc.on.doc") }
                    }
                    Button { UIPasteboard.general.string = "nostr:" + (Bech32.note(id) ?? id) } label: { Label("note ID をコピー", systemImage: "number") }
                    Button { showJSON = true } label: { Label("JSON を表示", systemImage: "curlybraces") }
                } label: { Image(systemName: "ellipsis.circle") }
            }
        }
        .sheet(isPresented: $showJSON) { NavigationStack { EventJSONView(id: id) } }
        .task { try? await Task.sleep(for: .seconds(10)); if note == nil { waited = true } }
        .onAppear {
            MemLog.shared.mark("note")
            model.engine.openThread(id: id)
            reload()
        }
        .onDisappear { model.engine.closeThread(id: id) }
        .onChange(of: model.tick) { _, _ in reload() }
    }

    private func reload() {
        let n = model.engine.note(id: id)
        if n != note { note = n }
        if let pid = model.engine.parentId(id: id) {
            let p = model.engine.note(id: pid)
            if p != parent { parent = p }
        }
        let r = model.engine.replies(id: id, limit: 300)
        if r != replies { replies = r }
        let rx = model.engine.noteReactions(id: id)
        if rx != reactions { reactions = rx }
        let so = model.engine.seenOn(id: id)
        if so != seenOn { seenOn = so }
    }

    /// The note itself, large.
    @ViewBuilder private func main(_ n: FeedRow) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                RemoteImage(url: n.picture, size: 44) {
                    Theme.color(for: n.pubkey).overlay(Text(String(n.author.prefix(1))).font(.system(size: 18, weight: .bold)).foregroundStyle(.white))
                }
                .clipShape(Circle())
                .onTapGesture { openProfile(n.pubkey) }
                VStack(alignment: .leading, spacing: 2) {
                    Text(n.author).font(.system(size: settings.bodySize, weight: .bold)).lineLimit(1)
                    if settings.showVia, let c = n.client { Text("via \(c)").font(.caption2).foregroundStyle(.tertiary) }
                }
            }
            RichContent(segments: n.segments, fontSize: settings.bodySize + 2, foreground: .primary, linkColor: Theme.accent)
            Text(fullDate(n.createdAt)).font(.footnote.monospacedDigit()).foregroundStyle(.secondary)
            SeenOn(relays: seenOn)
            ReactionRow(reactions: reactions, noteId: n.id, author: n.pubkey)
            HStack(spacing: 36) {
                Button { focused = true } label: { Label("返信", systemImage: "arrowshape.turn.up.left") }
                RepostButton(destination: openNote.destination, noteId: n.id, author: n.author, preview: n.content)
                ReactionButtons(noteId: n.id, author: n.pubkey, reacted: reactions.contains { $0.mine })
                if !n.mine && n.zappable { ZapButton(pubkey: n.pubkey, noteId: n.id, name: n.author) }
                ModerationMenu(pubkey: n.pubkey, name: n.author, noteId: n.id, text: n.content)
                ShareLink(item: "nostr:" + (Bech32.note(n.id) ?? n.id)) { Label("共有", systemImage: "square.and.arrow.up") }
            }
            .labelStyle(.iconOnly).font(.system(size: 18)).foregroundStyle(.secondary)
            .padding(.top, 2)
        }
        .padding(16)
    }

    /// A reaction / Yo / profile event, shown as an event rather than a post.
    @ViewBuilder private func eventCard(_ n: FeedRow) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                RemoteImage(url: n.picture, size: 44) {
                    Theme.color(for: n.pubkey).overlay(Text(String(n.author.prefix(1))).font(.system(size: 18, weight: .bold)).foregroundStyle(.white))
                }
                .clipShape(Circle())
                .onTapGesture { openProfile(n.pubkey) }
                VStack(alignment: .leading, spacing: 2) {
                    Text(n.author).font(.system(size: settings.bodySize, weight: .bold)).lineLimit(1)
                    Text(kindLabel(n)).font(.footnote).foregroundStyle(.secondary)
                }
            }
            HStack(spacing: 12) {
                if n.isYo {
                    Image("yo").resizable().frame(width: 64, height: 64)
                    Text("Yo!").font(.largeTitle.bold())
                } else if n.kind == 7 {
                    if let u = n.emojiUrl { RemoteImage(url: u, size: 48) { Text(n.content) } }
                    else { Text(n.content == "+" || n.content.isEmpty ? "❤️" : n.content).font(.system(size: 44)) }
                } else if n.kind == 0 {
                    Text("プロフィールの更新").font(.headline)
                } else if case let .song(id)? = n.segments.first {
                    SongCard(fixedID: id).id(id)
                } else if let a = model.engine.eventSummary(id: n.id) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(a.title).font(.headline)
                        if !a.summary.isEmpty { Text(a.summary).font(.subheadline).foregroundStyle(.secondary).lineLimit(6) }
                    }
                }
            }
            if let to = targetPerson(n) {
                Button { openProfile(to.0) } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "arrow.turn.down.right").foregroundStyle(.secondary)
                        Text("宛先：").foregroundStyle(.secondary)
                        Text(to.1).bold()
                    }
                    .font(.subheadline)
                }
                .buttonStyle(.plain)
            }
            if n.kind == 7, !n.isYo, let t = n.target {
                Button { openNote(t) } label: {
                    Label("リアクションした投稿を開く", systemImage: "arrow.up.forward.square").font(.subheadline)
                }
            }
            Text(fullDate(n.createdAt)).font(.footnote.monospacedDigit()).foregroundStyle(.secondary)
            SeenOn(relays: seenOn)
            if n.isYo, n.pubkey != model.engine.myPubkey() {
                YoButton(pubkey: n.pubkey, label: L("Yo! を返す"))
            }
            Button { showJSON = true } label: { Label("JSON を表示", systemImage: "curlybraces") }.font(.footnote)
        }
        .padding(16)
    }

    /// Not a text post: reactions, Yo, profiles, and anything that is not kind 1 / 42.
    static func isEventLike(_ n: FeedRow) -> Bool { n.isYo || !(n.kind == 1 || n.kind == 42 || n.kind == 30023) }

    private func kindLabel(_ n: FeedRow) -> String {
        if case .song? = n.segments.first { return L("曲（sfx-song）") }
        if n.isYo { return "Yo（kind 7 / nostr-yo）" }
        switch n.kind {
        case 7: return L("リアクション（kind 7）")
        case 0: return L("プロフィール（kind 0）")
        case 30078: return L("アプリのデータ（kind 30078）")
        case 30030: return L("絵文字セット（kind 30030）")
        default: return "kind \(n.kind)"
        }
    }

    /// The person a reaction / Yo is addressed to (from the p tag via the engine).
    private func targetPerson(_ n: FeedRow) -> (String, String)? {
        guard let pk = model.engine.eventRecipient(id: n.id) else { return nil }
        return (pk, model.engine.authorName(pubkey: pk))
    }

    /// Parent / replies, compact.
    @ViewBuilder private func compact(_ r: FeedRow) -> some View {
        HStack(alignment: .top, spacing: 10) {
            RemoteImage(url: r.picture, size: 36) {
                Theme.color(for: r.pubkey).overlay(Text(String(r.author.prefix(1))).font(.system(size: 14, weight: .bold)).foregroundStyle(.white))
            }
            .clipShape(Circle())
            .onTapGesture { openProfile(r.pubkey) }
            VStack(alignment: .leading, spacing: 3) {
                HStack {
                    Text(r.author).font(.system(size: settings.bodySize - 1, weight: .bold)).lineLimit(1)
                    Spacer()
                    Text(TimeFormat.string(r.createdAt, settings: settings)).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                }
                RichContent(segments: r.segments, fontSize: settings.bodySize - 1, foreground: .primary, linkColor: Theme.accent, depth: 1)
                    .lineLimit(8)
                ReactionRow(reactions: r.reactions, noteId: r.id, author: r.pubkey)
            }
        }
        .padding(.horizontal, 16).padding(.vertical, 10)
        .contentShape(Rectangle())
    }

    private var composer: some View {
        VStack(spacing: 6) {
            SigningBanner()
            AttachmentStrip(tray: tray)
            HStack(alignment: .bottom, spacing: 8) {
                AttachButton(tray: tray)
                TextField(model.npub == nil ? L("返信するには「自分」で鍵を設定") : L("%@さんに返信", note?.author ?? ""), text: $text, axis: .vertical)
                    .lineLimit(1...5)
                    .focused($focused)
                    .font(.system(size: settings.bodySize))
                    .padding(.horizontal, 14).padding(.vertical, 9)
                    .background(Capsule().fill(Color(.tertiarySystemFill)))
                    .disabled(model.npub == nil)
                Button(action: send) {
                    Image(systemName: "arrow.up").font(.system(size: 17, weight: .bold)).foregroundStyle(.white)
                        .frame(width: 38, height: 38).background(Circle().fill(Theme.accent))
                }
                .disabled((text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && tray.urls.isEmpty) || tray.uploading || model.npub == nil)
            }
            .padding(.horizontal, 10)
            if let e = error { Text(e).font(.caption).foregroundStyle(.red) }
        }
        .padding(.top, 6).padding(.bottom, 8)
        .background(.bar)
    }

    private func send() {
        guard !tray.uploading else { return }
        let body = tray.compose(text)
        guard !body.isEmpty else { return }
        do {
            // a kind 42 channel message is answered in its channel (kind 42), notes with kind 1
            if note?.kind == 42, let ch = model.engine.channelOf(id: id) {
                _ = try model.engine.postMessage(channelId: ch, content: body, replyTo: id)
            } else {
                _ = try model.engine.postNote(content: body, replyTo: id)
            }
            text = ""; tray.clear(); focused = false; error = nil
        } catch { self.error = error.message }
    }

    private func react(_ n: FeedRow, _ c: String) {
        do { _ = try model.engine.react(noteId: n.id, author: n.pubkey, content: c) } catch { self.error = error.message }
    }

    private func fullDate(_ ts: UInt64) -> String {
        let f = DateFormatter()
        f.locale = AppLanguage.current.locale
        f.dateFormat = settings.use24h ? "yyyy/MM/dd HH:mm:ss" : "yyyy/MM/dd h:mm:ss a"
        return f.string(from: Date(timeIntervalSince1970: TimeInterval(ts)))
    }
}

enum Bech32 {
    static func note(_ hex: String) -> String? { try? noteBech32(id: hex) }
}

/// "受信したリレー": the relays this event was received from (tap to expand).
struct SeenOn: View {
    let relays: [String]
    @State private var open = false

    var body: some View {
        if !relays.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                Button { withAnimation { open.toggle() } } label: {
                    HStack(spacing: 5) {
                        Image(systemName: "antenna.radiowaves.left.and.right")
                        Text(L("%@ 台のリレーから受信", relays.count))
                        if !open { Text(short(relays.prefix(2).map(host).joined(separator: "、") + (relays.count > 2 ? L(" ほか") : ""))).foregroundStyle(.tertiary).lineLimit(1) }
                        Image(systemName: open ? "chevron.up" : "chevron.down").font(.caption2)
                    }
                    .font(.footnote).foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                if open {
                    ForEach(relays, id: \.self) { r in
                        Text(r).font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary).textSelection(.enabled)
                            .padding(.leading, 22)
                    }
                }
            }
        }
    }

    private func host(_ u: String) -> String { URL(string: u)?.host ?? u }
    private func short(_ s: String) -> String { s.count > 40 ? String(s.prefix(38)) + "…" : s }
}
