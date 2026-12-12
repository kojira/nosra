import SwiftUI

/// Opens a user's profile from anywhere inside a tab's NavigationStack.
struct OpenProfileAction {
    let open: (String) -> Void
    func callAsFunction(_ pubkey: String) { open(pubkey) }
}

private struct OpenProfileKey: EnvironmentKey {
    static let defaultValue = OpenProfileAction { _ in }
}

extension EnvironmentValues {
    var openProfile: OpenProfileAction {
        get { self[OpenProfileKey.self] }
        set { self[OpenProfileKey.self] = newValue }
    }
}

/// Navigation value for profiles (distinct from channel ids, which are Strings).
struct ProfileRoute: Hashable { let pubkey: String }

/// Icon / banner opened in the full-screen viewer.
struct ImageViewerTarget: Identifiable {
    let urls: [String]
    let start: Int
    var id: String { urls.joined(separator: "|") }
}

/// Actions that push onto a tab's NavigationStack.
struct NavActions {
    let profile: OpenProfileAction
    let note: OpenNoteAction
    init(path: Binding<NavigationPath>) {
        profile = OpenProfileAction { pk in path.wrappedValue.append(ProfileRoute(pubkey: pk)) }
        note = OpenNoteAction { id, destination in path.wrappedValue.appendNote(id, destination: destination) }
    }
}

extension View {
    func navActions(_ a: NavActions) -> some View {
        environment(\.openProfile, a.profile).environment(\.openNote, a.note)
    }

    /// Make `openProfile` push onto this NavigationStack's path.
    func profileNavigation(path: Binding<NavigationPath>) -> some View {
        let openP = OpenProfileAction { pk in path.wrappedValue.append(ProfileRoute(pubkey: pk)) }
        let openN = OpenNoteAction { id, destination in path.wrappedValue.appendNote(id, destination: destination) }
        // pushed screens do not reliably inherit environment values set here,
        // so every destination gets the same actions explicitly
        return self
            .environment(\.openProfile, openP)
            .environment(\.openNote, openN)
            .modifier(PendingProfile(open: openP))
            .navigationDestination(for: ProfileRoute.self) { r in
                ProfileView(pubkey: r.pubkey).environment(\.openProfile, openP).environment(\.openNote, openN)
            }
            .navigationDestination(for: NoteRoute.self) { r in
                NoteView(id: r.id).environment(\.openProfile, openP).environment(\.openNote, openN.quoting(to: r.destination))
            }
            .navigationDestination(for: DrawingRoute.self) { r in
                DrawingView(pubkey: r.pubkey, identifier: r.identifier).environment(\.openProfile, openP).environment(\.openNote, openN)
            }
            .navigationDestination(for: SearchRoute.self) { r in
                SearchView(author: r.author, authorName: r.authorName).environment(\.openProfile, openP).environment(\.openNote, openN)
            }
    }
}

/// Opens a profile asked for from a sheet at the app root, in the tab on screen.
struct PendingProfile: ViewModifier {
    let open: OpenProfileAction
    @EnvironmentObject var model: AppModel
    @State private var visible = false
    func body(content: Content) -> some View {
        content
            .onAppear { visible = true }
            .onDisappear { visible = false }
            .onChange(of: model.pendingProfile) { _, pk in
                guard visible, let pk else { return }
                model.pendingProfile = nil
                open(pk)
            }
    }
}

struct ProfileView: View {
    let pubkey: String
    /// false when shown as a tab's root (the 自分 tab), so the tab bar stays
    var hidesTabBar = true
    @EnvironmentObject var model: AppModel
    @EnvironmentObject var settings: Settings
    @State private var p: Profile?
    @State private var busy = false
    @State private var error: String?
    @State private var aboutExpanded = false
    @State private var copied = false
    @State private var jsonFor: JSONTarget?
    @State private var celebrating = false
    @State private var celebrated = false
    @State private var editing = false
    @State private var viewer: ImageViewerTarget?

    var body: some View {
        // the profile scrolls away with the posts (newest first)
        FeedView(feed: "user:\(pubkey)", composer: false, tabTag: -1, newestFirst: true,
                 header: p.map { AnyView(header($0).environmentObject(model).environmentObject(settings)) })
        .navigationTitle(p?.name ?? "")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar(hidesTabBar ? .hidden : .automatic, for: .tabBar)
        .toolbar {
            if let p {
                ToolbarItem(placement: .topBarTrailing) {
                    NavigationLink(value: SearchRoute(author: p.pubkey, authorName: p.name)) {
                        Image(systemName: "magnifyingglass")
                    }
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Menu {
                        Button { UIPasteboard.general.string = p.npub } label: { Label("npub をコピー", systemImage: "doc.on.doc") }
                        Button { UIPasteboard.general.string = p.pubkey } label: { Label("公開鍵（hex）をコピー", systemImage: "number") }
                        if let id = p.eventId {
                            Button { jsonFor = JSONTarget(id: id) } label: { Label("プロフィールの JSON を表示", systemImage: "curlybraces") }
                        }
                        if !p.isMe {
                            Divider()
                            let state = model.engine.muteState(pubkey: p.pubkey)
                            let canPublish = model.npub != nil && model.engine.signerKind() != "readonly"
                            if state == "local" || state == "both" {
                                Button { _ = try? model.engine.setMutedLocal(pubkey: p.pubkey, mute: false); reload() } label: { Label("この端末のミュートを解除", systemImage: "speaker.wave.2") }
                            } else {
                                Button { _ = try? model.engine.setMutedLocal(pubkey: p.pubkey, mute: true); reload() } label: { Label("この端末だけでミュート", systemImage: "iphone") }
                            }
                            if canPublish {
                                if state == "synced" || state == "both" {
                                    Button { model.editPrivateMutes({ [pk = p.pubkey] in try $0.setMuted(session: $1, pubkey: pk, mute: false) }) { _ in reload() } } label: { Label("ミュートリストから外す", systemImage: "speaker.wave.2") }
                                } else {
                                    Button { model.editPrivateMutes({ [pk = p.pubkey] in try $0.setMuted(session: $1, pubkey: pk, mute: true) }) { _ in reload() } } label: { Label("暗号化してミュート", systemImage: "list.bullet") }
                                }
                                Button(role: .destructive) { model.reportTarget = ReportTarget(pubkey: p.pubkey, name: p.name, noteId: nil) } label: {
                                    Label("この人を通報", systemImage: "exclamationmark.bubble")
                                }
                            }
                        }
                        ShareLink(item: "nostr:\(p.npub)") { Label("共有", systemImage: "square.and.arrow.up") }
                    } label: { Image(systemName: "ellipsis.circle") }
                }
            }
        }
        .onAppear {
            model.engine.openProfile(pubkey: pubkey)
            reload()
        }
        .onDisappear { model.engine.closeProfile(pubkey: pubkey) }
        .sheet(item: $jsonFor) { t in NavigationStack { EventJSONView(id: t.id) } }
        .sheet(isPresented: $editing) { ProfileEditView { reload() } }
        .fullScreenCover(item: $viewer) { v in ImageGallery(urls: v.urls, start: v.start) }
        // their birthday: cats float up (once per opening of the profile)
        .overlay {
            if celebrating { BirthdayCats().transition(.opacity) }
        }
        .onChange(of: p?.birthdayToday) { _, today in
            if today == true && !celebrated {
                celebrated = true
                celebrating = true
                DispatchQueue.main.asyncAfter(deadline: .now() + 6) { celebrating = false }
            }
        }
        .onChange(of: model.tick) { _, _ in reload() }
    }

    private func reload() {
        let n = model.engine.profile(pubkey: pubkey)
        if n != p { p = n }
    }

    @ViewBuilder private func header(_ p: Profile) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            ZStack(alignment: .bottomLeading) {
                // the banner must never size the layout: a fixed-height box, image as overlay, clipped
                Color(.secondarySystemBackground)
                    .frame(maxWidth: .infinity).frame(height: 96)
                    .overlay {
                        if let b = p.banner {
                            BannerImage(url: b)
                                .contentShape(Rectangle())
                                .onTapGesture { viewer = ImageViewerTarget(urls: [b] + (p.picture.map { [$0] } ?? []), start: 0) }
                        } else {
                            LinearGradient(colors: [Theme.color(for: p.pubkey).opacity(0.6), Theme.accent.opacity(0.5)], startPoint: .topLeading, endPoint: .bottomTrailing)
                        }
                    }
                    .clipped()
                RemoteImage(url: p.picture, size: 72) {
                    Theme.color(for: p.pubkey).overlay(Text(String(p.name.prefix(1))).font(.system(size: 28, weight: .bold)).foregroundStyle(.white))
                }
                .clipShape(Circle())
                .overlay(Circle().stroke(Color(.systemBackground), lineWidth: 3))
                .contentShape(Circle())
                .onTapGesture {
                    if let pic = p.picture { viewer = ImageViewerTarget(urls: [pic] + (p.banner.map { [$0] } ?? []), start: 0) }
                }
                .offset(x: 16, y: 36)
            }
            .padding(.bottom, 30)
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(p.name).font(.title3.bold()).lineLimit(2)
                    if let st = p.status {
                        // NIP-38 user status
                        Label(st, systemImage: "text.bubble").font(.footnote).foregroundStyle(.secondary).lineLimit(2)
                    }
                    if !p.username.isEmpty && p.username != p.name {
                        Text("@\(p.username)").font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                    }
                    if !p.nip05.isEmpty {
                        Text(p.nip05.hasPrefix("_@") ? String(p.nip05.dropFirst(2)) : p.nip05).font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                    }
                    Button {
                        UIPasteboard.general.string = p.npub
                        withAnimation { copied = true }
                        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { withAnimation { copied = false } }
                    } label: {
                        HStack(spacing: 4) {
                            Text(shortNpub(p.npub)).font(.system(.caption, design: .monospaced))
                            Image(systemName: copied ? "checkmark" : "doc.on.doc").font(.caption2)
                            if copied { Text("コピーしました").font(.caption2) }
                        }
                        .foregroundStyle(copied ? Theme.ok : .secondary)
                        .padding(.horizontal, 8).padding(.vertical, 3)
                        .background(Capsule().fill(Color(.tertiarySystemFill)))
                    }
                    .buttonStyle(.plain)
                    .padding(.top, 2)
                }
                Spacer()
                if !p.isMe && model.npub != nil && model.engine.signerKind() != "readonly" {
                    YoButton(pubkey: p.pubkey)
                }
                // zap the person (not a note); only when they have a lightning address
                if !p.isMe && p.zappable && model.npub != nil && model.engine.signerKind() != "readonly" {
                    Button { model.zapTarget = ZapTarget(pubkey: p.pubkey, noteId: nil, name: p.name) } label: {
                        Image(systemName: "bolt.fill").font(.subheadline.bold()).foregroundStyle(Theme.zap)
                            .padding(.horizontal, 12).padding(.vertical, 7)
                            .background(Capsule().fill(Color(.tertiarySystemFill)))
                    }
                    .accessibilityLabel("Zap")
                }
                if p.isMe && model.engine.signerKind() != "readonly" {
                    Button { editing = true } label: {
                        Image(systemName: "pencil").font(.subheadline.bold())
                            .padding(.horizontal, 14).padding(.vertical, 7)
                            .background(Capsule().fill(Color(.tertiarySystemFill)))
                            .foregroundStyle(Color.primary)
                    }
                    .accessibilityLabel("プロフィールを編集")
                }
                if !p.isMe && model.npub != nil {
                    Button {
                        toggleFollow(p)
                    } label: {
                        Text(p.followedByMe ? L("フォロー中") : L("フォローする")).font(.subheadline.bold())
                            .padding(.horizontal, 14).padding(.vertical, 7)
                            .background(Capsule().fill(p.followedByMe ? Color(.tertiarySystemFill) : Theme.accent))
                            .foregroundStyle(p.followedByMe ? Color.primary : Color.white)
                    }
                    .disabled(busy)
                }
            }
            if !p.aboutSegments.isEmpty {
                // the whole about text: links stay links, no OG card in the profile
                let long = p.about.count > 280 || p.about.filter({ $0 == "\n" }).count > 10
                InlineText(segments: p.aboutSegments, fontSize: settings.bodySize - 1, foreground: .primary, linkColor: Theme.accent)
                    .lineLimit(long && !aboutExpanded ? 10 : nil)
                    .fixedSize(horizontal: false, vertical: true)
                if long {
                    Button(aboutExpanded ? L("閉じる") : L("続きを読む")) { withAnimation { aboutExpanded.toggle() } }
                        .font(.footnote.bold())
                }
            }
            if let f = p.following { Text(L("%@ フォロー", f)).font(.footnote) }
            // every kind 0 field, one per row, selectable
            VStack(alignment: .leading, spacing: 4) {
                if !p.website.isEmpty, let u = URL(string: p.website.hasPrefix("http") ? p.website : "https://\(p.website)") {
                    fieldRow(icon: "link", label: nil) { Link(p.website, destination: u) }
                }
                if !p.lud16.isEmpty {
                    fieldRow(icon: "bolt.fill", label: nil) { Text(p.lud16).textSelection(.enabled) }
                }
                if let birthday = p.birthday {
                    let b = AppLanguage.birthday(birthday)
                    fieldRow(icon: "birthday.cake", label: nil) {
                        Text(p.birthdayToday ? L("%@（今日が誕生日！🎉）", b) : b)
                    }
                    .onTapGesture { if p.birthdayToday { celebrating = false; DispatchQueue.main.async { celebrating = true; DispatchQueue.main.asyncAfter(deadline: .now() + 6) { celebrating = false } } } }
                }
                ForEach(p.extra, id: \.key) { f in
                    fieldRow(icon: nil, label: f.key) {
                        if let u = URL(string: f.value), u.scheme == "https" || u.scheme == "http" {
                            Link(f.value, destination: u)
                        } else {
                            Text(f.value).textSelection(.enabled)
                        }
                    }
                }
            }
            .font(.footnote)
            if let e = error { Text(e).font(.caption).foregroundStyle(.red) }
        }
        .padding(.horizontal, 16)
        .padding(.bottom, 8)
        .background(Color(.systemBackground))
        Divider()
    }

    @ViewBuilder private func fieldRow<V: View>(icon: String?, label: String?, @ViewBuilder value: () -> V) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            if let icon { Image(systemName: icon).foregroundStyle(.secondary).frame(width: 16) }
            if let label { Text(label).foregroundStyle(.secondary).lineLimit(1) }
            value().lineLimit(3).foregroundStyle(.primary)
        }
    }

    private func toggleFollow(_ p: Profile) {
        busy = true
        error = nil
        do {
            _ = try model.engine.setFollowing(pubkey: p.pubkey, follow: !p.followedByMe)
        } catch { self.error = error.message }
        busy = false
        reload()
    }

    private func shortNpub(_ s: String) -> String {
        s.count > 20 ? "\(s.prefix(12))…\(s.suffix(6))" : s
    }
}

struct BannerImage: View {
    let url: String
    @State private var image: UIImage?
    @Environment(\.displayScale) private var scale
    var body: some View {
        GeometryReader { g in
            if let image {
                Image(uiImage: image).resizable().scaledToFill()
                    .frame(width: g.size.width, height: g.size.height).clipped()
            } else {
                Color(.secondarySystemBackground)
            }
        }
        .task(id: url) { image = await ImageLoader.shared.image(url, px: Int(400 * scale)) }
    }
}

