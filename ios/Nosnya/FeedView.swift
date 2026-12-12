import SwiftUI
import UIKit

/// Timeline / notifications: chat-style (newest at the bottom), a window of at
/// most `window` rows paged in both directions, history fetched from relays.
struct FeedView: View {
    let feed: String          // "home" | "global" | "notifications"
    let composer: Bool
    /// tab this feed is the root of (re-tapping the tab acts on it); -1 = none
    var tabTag = -1
    /// order override (profile: always newest first); nil = the user's setting
    var newestFirst: Bool? = nil
    /// shown above the posts, scrolling with them (profile header)
    var header: AnyView? = nil
    @EnvironmentObject var model: AppModel
    @EnvironmentObject var settings: Settings
    @State private var rows: [FeedRow] = []
    @State private var atLatest = true
    @State private var olderState: ChannelView.OlderState = .idle
    @State private var version = ""
    @State private var text = ""
    @State private var replyTo: FeedRow?
    @FocusState private var composerFocused: Bool
    @StateObject private var tray = AttachmentTray()
    @State private var error: String?
    /// short "sent" note, gone after a moment
    @State private var done: String?
    /// bumped to make the list scroll to its bottom (latest / end of a jump)
    @State private var scrollToken = 0
    /// time-travel: showing notes up to this time (nil = following latest)
    @State private var travelUntil: UInt64?
    /// waiting for relays to fill the travel point
    @State private var travelFetching = false
    /// after posting: scroll to our note when it shows up
    @State private var awaitingMine = false
    @State private var showCompose = false

    static let window = 600
    static let pageSize: UInt32 = 100

    var body: some View {
        VStack(spacing: 0) {
            if model.npub == nil && feed != "global" {
                Spacer()
                Text("「自分」で鍵を設定すると表示されます").foregroundStyle(.secondary)
                Spacer()
            } else {
                ZStack(alignment: .top) {
                FeedList(rows: feed == "notifications" ? NotificationGroup.group(rows) : rows, settings: settings, newestFirst: newestFirst ?? settings.feedNewestFirst, header: header, olderState: olderState, followsLatest: atLatest, scrollToken: scrollToken,
                         onReply: { replyTo = $0.asReplyTarget; if composer && !settings.chatComposer { showCompose = true } else { composerFocused = true } }, onReact: react,
                         onTop: loadOlder, onBottom: loadNewer, onJumpLatest: jumpToLatest)
                    .id(newestFirst ?? settings.feedNewestFirst)
                    if let t = travelUntil, !atLatest {
                        HStack(spacing: 6) {
                            Image(systemName: "clock.arrow.circlepath")
                            Text(L("%@ ごろ", TimeFormat.absolute(t, settings: settings))).monospacedDigit()
                            if travelFetching { ProgressView().controlSize(.mini) }
                        }
                        .font(.footnote.bold())
                        .padding(.horizontal, 12).padding(.vertical, 6)
                        .background(Capsule().fill(.thinMaterial))
                        .padding(.top, 6)
                        .onTapGesture { jumpToLatest() }
                    }
                }
            }
            if composer && settings.chatComposer { composerBar }
            // notifications have no composer; replying opens one under the list
            if !composer && replyTo != nil { composerBar }
        }
        // "+ button" mode: a floating button opens a separate compose sheet
        .overlay(alignment: .bottomTrailing) {
            if composer && !settings.chatComposer && model.npub != nil {
                // + is always a new post, never a reply left over from a row's reply button
                Button { replyTo = nil; showCompose = true } label: {
                    Image(systemName: "plus").font(.system(size: 24, weight: .bold)).foregroundStyle(.white)
                        .frame(width: 58, height: 58)
                        .background(Circle().fill(Theme.accent))
                        .shadow(color: Theme.accent.opacity(0.45), radius: 10, y: 4)
                }
                .padding(.trailing, 18).padding(.bottom, 18)
                .accessibilityLabel("投稿する")
            }
        }
        // closing the sheet without posting drops the reply target, so the next + is a fresh post
        .sheet(isPresented: $showCompose, onDismiss: { replyTo = nil }) {
            NavigationStack {
                ComposeSheet(tray: tray, text: $text, replyTo: $replyTo, onSend: { send(); showCompose = false })
            }
            .presentationDetents([.medium, .large])
        }
        .onAppear {
            MemLog.shared.mark("feed:\(feed.hasPrefix("user:") ? "profile" : feed)")
            if composer, let p = UserDefaults.standard.string(forKey: "testAttach"), tray.items.isEmpty { tray.addTest(path: p) }
            model.engine.openFeed(name: feed)
            if tabTag == 1 {
                // Settings may have changed while another tab was visible.
                if settings.tabReselect == 1 {
                    if travelUntil == nil { freezeTimeline() }
                } else if travelUntil != nil {
                    travelUntil = nil
                    travelFetching = false
                    atLatest = true
                }
            }
            version = ""
            rows = []
            reload()
        }
        .onDisappear { model.engine.closeFeed(name: feed) }
        .onChange(of: settings.tabReselect) { _, mode in
            guard tabTag == 1 else { return }
            if mode == 1 {
                freezeTimeline()
            } else {
                jumpToLatest()
            }
        }
        .onReceive(model.tabReselected) { t in
            guard t == tabTag else { return }
            if settings.tabReselect == 1 && feed != "notifications" { travelBack() } else { jumpToLatest() }
        }
        .onChange(of: model.tick) { _, _ in reload() }
        .onChange(of: model.npub) { _, _ in rows = []; version = ""; model.engine.openFeed(name: feed); reload() }
    }

    private var composerBar: some View {
        VStack(spacing: 6) {
            SigningBanner()
            AttachmentStrip(tray: tray)
            if let r = replyTo {
                HStack {
                    Rectangle().fill(Theme.accent).frame(width: 3)
                    Text("\(r.author): \(r.content)").font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                    Spacer()
                    Button { replyTo = nil } label: { Image(systemName: "xmark.circle.fill") }.foregroundStyle(.secondary)
                }
                .frame(height: 22).padding(.horizontal, 14)
            }
            MentionSuggestions(text: $text, context: replyTo.map { [$0.pubkey] } ?? [])
            HStack(alignment: .bottom, spacing: 8) {
                AttachButton(tray: tray)
                EmojiPaletteButton(text: $text)
                TextField(model.npub == nil ? L("投稿するには「自分」で鍵を設定") : (replyTo == nil ? L("いまどうしてる？") : L("返信を書く")), text: $text, axis: .vertical)
                    .focused($composerFocused)
                    .lineLimit(1...5)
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
        // a new reply starts clean (no message left from the last one)
        .onChange(of: replyTo?.id) { _, _ in error = nil }
        .overlay(alignment: .top) {
            if let d = done {
                Label(d, systemImage: "checkmark.circle.fill").font(.footnote.bold())
                    .padding(.horizontal, 12).padding(.vertical, 7)
                    .background(Capsule().fill(Color(.secondarySystemBackground)))
                    .foregroundStyle(Theme.ok)
                    .offset(y: -40)
                    .transition(.opacity)
                    .task(id: d) { try? await Task.sleep(for: .seconds(2)); withAnimation { done = nil } }
            }
        }
    }

    private func send() {
        guard !tray.uploading else { return }
        let body = tray.compose(text)
        guard !body.isEmpty else { return }
        do {
            // a reply from the notifications may answer a channel message: the core decides
            let sent = try replyTo.map { try model.engine.replyToEvent(eventId: $0.id, content: body) } ?? model.engine.postNote(content: body, replyTo: nil)
            let wasReply = replyTo != nil
            text = ""; replyTo = nil; tray.clear()
            // notifications: say it went, briefly, above the box (not as a red note under it)
            if wasReply && !composer { composerFocused = false; error = nil; withAnimation { done = L("返信しました") }; return }
            error = (sent.isEmpty && model.engine.signerKind() == "local" && model.engine.connectedRelays() == 0) ? L("接続中のリレーがありません。つながったら自動で送ります") : nil
            jumpToLatest()
            // our note is stored asynchronously (or after the signer approves): follow it in
            awaitingMine = true
        } catch { self.error = error.message }
    }

    private func react(_ r: FeedRow) {
        let c = settings.defaultReaction
        let r = r.asReplyTarget   // a repost: react to the original note
        _ = try? model.engine.reactWith(noteId: r.id, author: r.pubkey, content: c.content, emojiUrl: c.url)
    }

    private func reload() {
        let v = model.engine.feedVersion(name: feed)
        guard v != version else { return }
        // after the head (time:count) come generations (meta, deletions, reactions):
        // when any changes, re-read the rows on screen
        let metaChanged = version.split(separator: ":").dropFirst(2) != v.split(separator: ":").dropFirst(2)
        // The last field is the mute generation. Rebuild this window on mute changes:
        // merging by ID would keep hidden notifications and miss newly unmuted rows.
        let mutesChanged = version.split(separator: ":").last != v.split(separator: ":").last
        version = v
        if rows.isEmpty || mutesChanged {
            let before = atLatest ? nil : (travelUntil ?? rows.last?.createdAt).map { $0 + 1 }
            rows = model.engine.feed(name: feed, limit: max(Self.pageSize, UInt32(rows.count)), before: before)
            return
        }
        if atLatest, let last = rows.last {
            var seen = Set(rows.map(\.id))
            let add = model.engine.feedAfter(name: feed, after: last.createdAt > 0 ? last.createdAt - 1 : 0, limit: 500).filter { seen.insert($0.id).inserted }
            var next = rows + add
            if next.count > Self.window { next.removeFirst(next.count - Self.window); olderState = .idle }
            rows = next
            if awaitingMine, add.contains(where: { $0.mine }) {
                awaitingMine = false
                scrollToken &+= 1
            }
        }
        if metaChanged { rows = refreshed(rows) }
        // posts deleted by their authors (NIP-09) leave the list at once
        // (reactions / zaps on a deleted note go too; reposts stay, showing "削除された")
        let gone = Set(model.engine.deletedAmong(ids: rows.flatMap { [$0.id] + ($0.target.map { [$0] } ?? []) }))
        if !gone.isEmpty {
            rows.removeAll { r in gone.contains(r.id) || ((r.kind == 7 || r.kind == 9735) && r.target.map { gone.contains($0) } == true) }
            rows = refreshed(rows)
        }
        if let t = travelUntil, travelFetching { showTravel(t) }
        if olderState == .fetching { olderState = .idle; loadOlder() }
    }

    /// Re-read the rows on screen (names, pictures, target text that arrived later).
    private func refreshed(_ list: [FeedRow]) -> [FeedRow] {
        guard let first = list.first else { return list }
        let fresh = model.engine.feedAfter(name: feed, after: first.createdAt > 0 ? first.createdAt - 1 : 0, limit: UInt32(list.count + 50))
        let byId = Dictionary(fresh.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a })
        return list.map { byId[$0.id] ?? $0 }
    }

    private func loadOlder() {
        guard olderState != .none, let first = rows.first else { return }
        let older = model.engine.feed(name: feed, limit: Self.pageSize, before: first.createdAt)
        let same = model.engine.feedAfter(name: feed, after: first.createdAt - 1, limit: 200).filter { $0.createdAt == first.createdAt }
        var seen = Set(rows.map(\.id))
        let add = (older + same).filter { seen.insert($0.id).inserted }
        if add.isEmpty {
            if olderState == .idle {
                olderState = model.engine.loadOlderFeed(name: feed, before: first.createdAt) ? .fetching : .none
                if olderState == .fetching {
                    DispatchQueue.main.asyncAfter(deadline: .now() + 11) {
                        if olderState == .fetching { olderState = .idle }
                    }
                }
            }
            return
        }
        var next = add.sorted { $0.createdAt < $1.createdAt } + rows
        if next.count > Self.window { next.removeLast(next.count - Self.window); atLatest = false }
        rows = next
    }

    private func loadNewer() {
        // while time-travelling, the page ends at the travel point: no auto paging forward
        guard !atLatest, travelUntil == nil, let last = rows.last else { return }
        let newer = model.engine.feedAfter(name: feed, after: last.createdAt, limit: Self.pageSize)
        let same = model.engine.feedAfter(name: feed, after: last.createdAt - 1, limit: 200).filter { $0.createdAt == last.createdAt }
        var seen = Set(rows.map(\.id))
        let add = (same + newer).filter { seen.insert($0.id).inserted }
        if add.isEmpty || newer.count < Int(Self.pageSize) { atLatest = true }
        var next = rows + add
        if next.count > Self.window { next.removeFirst(next.count - Self.window); if olderState == .none { olderState = .idle } }
        rows = next
    }

    private func jumpToLatest() {
        atLatest = true
        olderState = .idle
        travelUntil = nil
        travelFetching = false
        rows = model.engine.feed(name: feed, limit: Self.pageSize, before: nil)
        scrollToken &+= 1
    }

    /// Keep the current window in place until the first explicit time step.
    private func freezeTimeline() {
        travelUntil = UInt64(Date().timeIntervalSince1970)
        atLatest = false
    }

    /// Go back by the configured period from what is shown now.
    private func travelBack() {
        let now = UInt64(Date().timeIntervalSince1970)
        let base = travelUntil ?? now
        let step = UInt64(max(5, settings.timeTravelMinutes)) * 60
        let t = base > step ? base - step : 0
        travelUntil = t
        showTravel(t)
        // relays may have more around that time than the cache
        if rows.count < Int(Self.pageSize) || (rows.last?.createdAt ?? 0) + step < t {
            travelFetching = model.engine.loadOlderFeed(name: feed, before: t + 1)
            if travelFetching {
                DispatchQueue.main.asyncAfter(deadline: .now() + 11) { travelFetching = false }
            }
        }
    }

    /// Show the page that ends at `t` (inclusive), scrolled to its bottom.
    private func showTravel(_ t: UInt64) {
        let page = model.engine.feed(name: feed, limit: Self.pageSize, before: t + 1)
        if page.map(\.id) != rows.map(\.id) {
            rows = page
            scrollToken &+= 1
        }
        atLatest = false
        olderState = .idle
    }
}

struct FeedList: UIViewRepresentable {
    @Environment(\.openProfile) private var openProfile
    @Environment(\.openNote) private var openNote
    let rows: [FeedRow]
    let settings: Settings
    let newestFirst: Bool
    var header: AnyView? = nil
    let olderState: ChannelView.OlderState
    let followsLatest: Bool
    var scrollToken = 0
    let onReply: (FeedRow) -> Void
    let onReact: (FeedRow) -> Void
    let onTop: () -> Void
    let onBottom: () -> Void
    let onJumpLatest: () -> Void

    func makeCoordinator() -> Coordinator { Coordinator() }

    /// item id of the header cell (always the first item when there is a header)
    static let headerId = "__header"

    func makeUIView(context: Context) -> UIView {
        let container = KeepBottomContainer()
        let top = newestFirst
        context.coordinator.newestFirst = top
        context.coordinator.header = header
        var cfg = UICollectionLayoutListConfiguration(appearance: .plain)
        cfg.showsSeparators = true
        cfg.backgroundColor = .systemBackground
        // the "older history" row sits where older posts are: top, or bottom when newest is first
        if top { cfg.footerMode = .supplementary } else { cfg.headerMode = .supplementary }
        let cv = UICollectionView(frame: .zero, collectionViewLayout: UICollectionViewCompositionalLayout.list(using: cfg))
        // cards that load later (link preview, quote, drawing) change a row's height:
        // let the cell grow / shrink instead of overlapping the next row
        cv.selfSizingInvalidation = .enabledIncludingConstraints
        cv.keyboardDismissMode = .interactive
        // newest at the bottom: keep the bottom in view when the keyboard comes up.
        // newest at the top: the top stays put by itself.
        container.scrollView = top ? nil : cv
        // the system "scroll to top" would page older history in again and again
        cv.scrollsToTop = false
        cv.delegate = context.coordinator
        cv.translatesAutoresizingMaskIntoConstraints = false
        container.addSubview(cv)
        NSLayoutConstraint.activate([
            cv.topAnchor.constraint(equalTo: container.topAnchor), cv.bottomAnchor.constraint(equalTo: container.bottomAnchor),
            cv.leadingAnchor.constraint(equalTo: container.leadingAnchor), cv.trailingAnchor.constraint(equalTo: container.trailingAnchor),
        ])
        let co = context.coordinator
        co.cv = cv
        let headerReg = UICollectionView.CellRegistration<UICollectionViewListCell, String> { [weak co] cell, _, _ in
            guard let co, let h = co.header else { return }
            cell.contentConfiguration = UIHostingConfiguration { h.environment(\.locale, Settings.shared.language.locale) }.margins(.all, 0)
            cell.backgroundConfiguration = .clear()
        }
        let reg = UICollectionView.CellRegistration<UICollectionViewListCell, String> { [weak co] cell, _, id in
            guard let co, let r = co.byId[id] else { return }
            cell.contentConfiguration = UIHostingConfiguration {
                FeedRowView(r: r, settings: co.settings ?? Settings.shared, onReply: { [weak co] in co?.onReply?(r) }, onReact: { [weak co] in co?.onReact?(r) })
                    .environment(\.openProfile, co.openProfile)
                    .environment(\.openNote, co.openNote)
                    .environmentObject(AppModel.shared!)
                    .environmentObject(Settings.shared)
                    .environment(\.locale, Settings.shared.language.locale)
            }
            .margins(.vertical, 8)
            cell.backgroundConfiguration = .clear()
        }
        let header = UICollectionView.SupplementaryRegistration<UICollectionViewListCell>(elementKind: top ? UICollectionView.elementKindSectionFooter : UICollectionView.elementKindSectionHeader) { [weak co] cell, _, _ in
            let state = co?.olderState ?? .idle
            cell.contentConfiguration = UIHostingConfiguration { HistoryHeader(state: state).environment(\.locale, Settings.shared.language.locale) }
            cell.backgroundConfiguration = .clear()
        }
        co.dataSource = UICollectionViewDiffableDataSource<Int, String>(collectionView: cv) { cv, ip, id in
            id == FeedList.headerId ? cv.dequeueConfiguredReusableCell(using: headerReg, for: ip, item: id) : cv.dequeueConfiguredReusableCell(using: reg, for: ip, item: id)
        }
        co.dataSource?.supplementaryViewProvider = { cv, _, ip in cv.dequeueConfiguredReusableSupplementary(using: header, for: ip) }
        let jump = UIButton(configuration: {
            var c = UIButton.Configuration.filled()
            c.title = top ? L("↑ 最新へ") : L("↓ 最新へ"); c.baseBackgroundColor = .secondarySystemBackground; c.baseForegroundColor = .label; c.cornerStyle = .capsule
            return c
        }())
        jump.translatesAutoresizingMaskIntoConstraints = false
        jump.isHidden = true
        jump.addAction(UIAction { [weak co] _ in co?.jumpToLatest() }, for: .touchUpInside)
        container.addSubview(jump)
        NSLayoutConstraint.activate([
            jump.trailingAnchor.constraint(equalTo: container.trailingAnchor, constant: -14),
            top ? jump.topAnchor.constraint(equalTo: container.topAnchor, constant: 12) : jump.bottomAnchor.constraint(equalTo: container.bottomAnchor, constant: -12),
        ])
        co.jumpButton = jump
        return container
    }

    func updateUIView(_ view: UIView, context: Context) {
        let co = context.coordinator
        guard let cv = co.cv else { return }
        co.settings = settings
        co.onReply = onReply; co.onReact = onReact; co.onTop = onTop; co.onBottom = onBottom; co.onJumpLatest = onJumpLatest
        co.openProfile = openProfile
        co.openNote = openNote
        co.followsLatest = followsLatest
        // UIHostingConfiguration creates separate roots, outside the app locale environment.
        let locale = settings.language.locale
        if co.olderState != olderState || co.locale != locale {
            co.locale = locale
            co.jumpButton?.configuration?.title = co.newestFirst ? L("↑ 最新へ") : L("↓ 最新へ")
            co.olderState = olderState
            if let ds = co.dataSource, !co.ids.isEmpty {
                var snap = ds.snapshot(); snap.reloadSections([0]); ds.apply(snap, animatingDifferences: false)
            }
        }
        let byId = Dictionary(rows.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a })
        let chrono = rows.map(\.id).reduce(into: [String]()) { acc, id in if acc.last != id && !acc.contains(id) { acc.append(id) } }
        let top = co.newestFirst
        // the header (profile) is redrawn whenever the parent passes a new one
        co.header = header
        if header != nil, co.ids.first == FeedList.headerId, let ds = co.dataSource {
            var snap = ds.snapshot()
            if snap.itemIdentifiers.contains(FeedList.headerId) {
                snap.reconfigureItems([FeedList.headerId])
                ds.apply(snap, animatingDifferences: false)
            }
        }
        let ids = (header == nil ? [] : [FeedList.headerId]) + (top ? Array(chrono.reversed()) : chrono)
        let changed = ids.filter { co.byId[$0].map { $0 != byId[$0.id] } ?? false }
        let forceBottom = co.scrollToken != scrollToken
        co.scrollToken = scrollToken
        if forceBottom && ids == co.ids && co.fontStep == settings.fontStep && changed.isEmpty {
            if !ids.isEmpty { if top { cv.safeScrollToItem(at: IndexPath(item: 0, section: 0), at: .top, animated: true) } else { cv.scrollToLastItem(animated: true) } }
            co.updateJump()
            return
        }
        guard ids != co.ids || co.fontStep != settings.fontStep || !changed.isEmpty else { return }
        // "at the latest edge": the bottom, or the top when newest is first
        let atBottom = top
            ? cv.contentOffset.y + cv.adjustedContentInset.top <= 80
            : cv.contentOffset.y + cv.bounds.height >= cv.contentSize.height - 80
        let first = co.ids.isEmpty || forceBottom
        let relayout = co.fontStep != settings.fontStep
        let anchor: (id: String, offset: CGFloat)? = {
            guard !first, let ip = cv.indexPathsForVisibleItems.min(), ip.item < co.ids.count, let a = cv.layoutAttributesForItem(at: ip) else { return nil }
            return (co.ids[ip.item], a.frame.minY - cv.contentOffset.y)
        }()
        // older history arrived at the far end from the latest edge
        let prepended = top ? false : (!first && co.ids.first != ids.first && ids.contains(co.ids.first ?? ""))
        co.byId = byId; co.ids = ids; co.fontStep = settings.fontStep
        var snap = NSDiffableDataSourceSnapshot<Int, String>()
        snap.appendSections([0]); snap.appendItems(ids)
        if relayout { snap.reconfigureItems(ids) } else if !changed.isEmpty { snap.reconfigureItems(changed) }
        co.applying = true
        co.dataSource?.apply(snap, animatingDifferences: false) {
            defer { co.applying = false }
            if !ids.isEmpty, first || (atBottom && followsLatest && !prepended) {
                if top {
                    // newest first: stay at the top
                    let firstIP = IndexPath(item: 0, section: 0)
                    cv.layoutIfNeeded(); cv.safeScrollToItem(at: firstIP, at: .top, animated: false)
                } else {
                    let last = IndexPath(item: ids.count - 1, section: 0)
                    cv.layoutIfNeeded(); cv.safeScrollToItem(at: last, at: .bottom, animated: false)
                    DispatchQueue.main.async { cv.layoutIfNeeded(); cv.safeScrollToItem(at: last, at: .bottom, animated: false) }
                }
            } else if let a = anchor, let i = ids.firstIndex(of: a.id) {
                cv.layoutIfNeeded()
                if let attr = cv.layoutAttributesForItem(at: IndexPath(item: i, section: 0)) { cv.contentOffset.y = attr.frame.minY - a.offset }
            }
            co.updateJump()
        }
    }

    final class Coordinator: NSObject, UICollectionViewDelegate {
        weak var cv: UICollectionView?
        weak var jumpButton: UIButton?
        var dataSource: UICollectionViewDiffableDataSource<Int, String>?
        var byId: [String: FeedRow] = [:]
        var ids: [String] = []
        var scrollToken = 0
        var locale: Locale?
        var fontStep = -1
        var settings: Settings?
        var olderState: ChannelView.OlderState = .idle
        var followsLatest = true
        var applying = false
        /// newest posts at the top (the list is shown in reverse)
        var newestFirst = false
        var header: AnyView?
        var onReply: ((FeedRow) -> Void)?
        var onReact: ((FeedRow) -> Void)?
        var onTop: (() -> Void)?
        var onBottom: (() -> Void)?
        var onJumpLatest: (() -> Void)?
        var openProfile = OpenProfileAction { _ in }
        var openNote = OpenNoteAction { _, _ in }

        func collectionView(_ cv: UICollectionView, didSelectItemAt ip: IndexPath) {
            cv.deselectItem(at: ip, animated: true)
            guard ip.item < ids.count, let r = byId[ids[ip.item]] else { return }
            // a reaction / repost opens what it points at; a note opens itself.
            // A Yo points at a profile (kind 0), so it opens the Yo event itself.
            let target = r.isYo ? r.id : ((r.kind == 6 || r.kind == 16 || r.kind == 7 || r.kind == 9735) ? r.target : r.id)
            if let t = target { openNote(t) }
        }

        func scrollViewDidScroll(_ sv: UIScrollView) {
            (sv.superview as? KeepBottomContainer)?.scrolled()
            guard !applying, !ids.isEmpty else { return }
            let nearTop = sv.contentOffset.y + sv.adjustedContentInset.top < sv.bounds.height * 1.5
            let nearBottom = sv.contentOffset.y + sv.bounds.height > sv.contentSize.height - sv.bounds.height * 1.5
            // onTop loads older posts, onBottom newer ones (when not following the latest)
            let nearOlder = newestFirst ? nearBottom : nearTop
            let nearNewer = newestFirst ? nearTop : nearBottom
            if nearOlder { DispatchQueue.main.async { self.onTop?() } }
            if nearNewer, !followsLatest { DispatchQueue.main.async { self.onBottom?() } }
            updateJump()
        }

        func updateJump() {
            guard let cv else { return }
            let far = newestFirst
                ? cv.contentOffset.y + cv.adjustedContentInset.top > cv.bounds.height * 2
                : cv.contentOffset.y + cv.bounds.height < cv.contentSize.height - cv.bounds.height * 2
            jumpButton?.isHidden = !(far || !followsLatest)
        }

        func jumpToLatest() {
            if followsLatest, let cv, !ids.isEmpty {
                if newestFirst { cv.safeScrollToItem(at: IndexPath(item: 0, section: 0), at: .top, animated: true) } else { cv.scrollToLastItem(animated: true) }
            } else { ids = []; onJumpLatest?() }
        }

        func collectionView(_ cv: UICollectionView, contextMenuConfigurationForItemsAt indexPaths: [IndexPath], point: CGPoint) -> UIContextMenuConfiguration? {
            guard let ip = indexPaths.first, ip.item < ids.count, let r = byId[ids[ip.item]] else { return nil }
            return UIContextMenuConfiguration(actionProvider: { _ in
                UIMenu(children: [
                    UIAction(title: L("返信"), image: UIImage(systemName: "arrowshape.turn.up.left")) { [weak self] _ in self?.onReply?(r) },
                    UIAction(title: L("いいね"), image: UIImage(systemName: "heart")) { [weak self] _ in self?.onReact?(r) },
                    UIAction(title: L("コピー"), image: UIImage(systemName: "doc.on.doc")) { _ in UIPasteboard.general.string = r.content },
                ] + BroadcastPost.actions(r.id) + (r.mine ? [
                    UIAction(title: L("この投稿を消す"), image: UIImage(systemName: "trash"), attributes: .destructive) { _ in DeletePost.confirm(r.id) },
                ] : [
                    UIAction(title: L("%@ さんをこの端末でミュート", r.author), image: UIImage(systemName: "speaker.slash")) { _ in _ = try? AppModel.shared?.engine.setMutedLocal(pubkey: r.pubkey, mute: true) },
                    UIAction(title: L("通報"), image: UIImage(systemName: "exclamationmark.bubble"), attributes: .destructive) { _ in AppModel.shared?.reportTarget = ReportTarget(pubkey: r.pubkey, name: r.author, noteId: r.id) },
                ]))
            })
        }
    }
}

extension FeedRow {
    /// Replying to a repost replies to the reposted note.
    var asReplyTarget: FeedRow {
        guard kind == 6 || kind == 16, let o = reposted else { return self }
        var r = self
        r.id = o.id
        r.pubkey = o.pubkey
        r.author = o.author
        r.content = o.segments.map { s -> String in
            switch s {
            case .text(let t): return t
            case .link(let u), .image(let u), .video(let u): return u
            default: return ""
            }
        }.joined()
        r.kind = 1
        r.reposted = nil
        return r
    }
}

struct FeedRowView: View {
    let r: FeedRow
    let settings: Settings
    let onReply: () -> Void
    let onReact: () -> Void
    @Environment(\.openProfile) private var openProfile

    var body: some View {
        if r.isYo {
            YoRowView(r: r, settings: settings)
        } else if let g = NotificationGroup.members[r.id] {
            GroupedNotificationView(rows: g, settings: settings)
        } else if r.kind == 6 || r.kind == 16, let o = r.reposted {
            repost(o)
        } else if r.kind == 6 || r.kind == 16 {
            // original deleted (NIP-09) or not found yet: never shown from a copy
            HStack(spacing: 5) {
                Image(systemName: "arrow.2.squarepath").font(.system(size: 11, weight: .semibold)).foregroundStyle(Theme.ok)
                Text(L("%@ がリポスト", r.author)).font(.system(size: 12, weight: .semibold)).foregroundStyle(.secondary).lineLimit(1)
                Text("・元の投稿は削除されたか、見つかりません").font(.system(size: 12)).foregroundStyle(.tertiary).lineLimit(1)
            }
            .padding(.leading, 26).padding(.vertical, 2)
        } else {
            single
        }
    }

    /// Repost: a small "🔁 X がリポスト" line, then the original note as a normal post.
    private func repost(_ o: RepostedNote) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 5) {
                Image(systemName: "arrow.2.squarepath").font(.system(size: 11, weight: .semibold)).foregroundStyle(Theme.ok)
                Text(L("%@ がリポスト", r.author)).font(.system(size: 12, weight: .semibold)).foregroundStyle(.secondary).lineLimit(1)
                Spacer(minLength: 4)
                Text(TimeFormat.string(r.createdAt, settings: settings)).font(.system(size: 11).monospacedDigit()).foregroundStyle(.tertiary)
            }
            .padding(.leading, 26)
            .contentShape(Rectangle())
            .onTapGesture { openProfile(r.pubkey) }
            HStack(alignment: .top, spacing: 10) {
                RemoteImage(url: o.picture, size: 40) {
                    Theme.color(for: o.pubkey).overlay(Text(String(o.author.prefix(1))).font(.system(size: 16, weight: .bold)).foregroundStyle(.white))
                }
                .clipShape(Circle())
                .contentShape(Circle())
                .onTapGesture { openProfile(o.pubkey) }
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 6) {
                        Text(o.author).font(.system(size: settings.bodySize - 1, weight: .bold)).lineLimit(1)
                        Spacer(minLength: 4)
                        Text(TimeFormat.string(o.createdAt, settings: settings)).font(.system(size: 12).monospacedDigit()).foregroundStyle(.secondary)
                    }
                    if settings.showVia, let c = o.client {
                        Text("via \(c)").font(.system(size: 11)).foregroundStyle(.tertiary).lineLimit(1)
                    }
                    if let t = o.replyToContent, !t.isEmpty {
                        Text(t).font(.system(size: settings.bodySize - 2)).foregroundStyle(.secondary).lineLimit(3)
                            .padding(8).frame(maxWidth: .infinity, alignment: .leading)
                            .background(RoundedRectangle(cornerRadius: 10).fill(Color(.secondarySystemBackground)))
                    }
                    RichContent(segments: o.segments, fontSize: settings.bodySize, foreground: .primary, linkColor: Theme.accent)
                    if settings.feedReactions { ReactionRow(reactions: r.reactions, noteId: o.id, author: o.pubkey) }
                    HStack(spacing: 28) {
                        Button(action: onReply) { Image(systemName: "arrowshape.turn.up.left") }
                        RepostButton(destination: .timeline, noteId: o.id, author: o.author, preview: plain(o.segments))
                        ReactionButtons(noteId: o.id, author: o.pubkey)
                        if o.zappable && o.pubkey != AppModel.shared?.engine.myPubkey() { ZapButton(pubkey: o.pubkey, noteId: o.id, name: o.author) }
                        ModerationMenu(pubkey: o.pubkey, name: o.author, noteId: o.id, text: plain(o.segments))
                    }
                    .buttonStyle(.borderless).font(.system(size: 14)).foregroundStyle(.secondary).padding(.top, 2)
                }
            }
        }
        .padding(.horizontal, 4)
    }

    private var single: some View {
        HStack(alignment: .top, spacing: 10) {
            RemoteImage(url: r.picture, size: 40) {
                Theme.color(for: r.pubkey).overlay(Text(String(r.author.prefix(1))).font(.system(size: 16, weight: .bold)).foregroundStyle(.white))
            }
            .clipShape(Circle())
            .contentShape(Circle())
            .onTapGesture { openProfile(r.pubkey) }
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    if r.kind == 7, let u = r.emojiUrl {
                        RemoteImage(url: u, size: 18) { Text(r.content).font(.caption2) }
                    } else if r.kind == 7, !(r.content == "+" || r.content.isEmpty) {
                        // a reaction's own emoji is content, not an icon
                        Text(String(r.content.prefix(2))).font(.system(size: 13))
                    } else if let sym = badgeSymbol {
                        Image(systemName: sym.0).font(.system(size: 12, weight: .semibold)).foregroundStyle(sym.1)
                    }
                    Text(r.author).font(.system(size: settings.bodySize - 1, weight: .bold)).lineLimit(1)
                    Spacer(minLength: 4)
                    Text(TimeFormat.string(r.createdAt, settings: settings)).font(.system(size: 12).monospacedDigit()).foregroundStyle(.secondary)
                }
                if settings.showVia, let c = r.client {
                    Text("via \(c)").font(.system(size: 11)).foregroundStyle(.tertiary).lineLimit(1)
                }
                if let action { Text(action).font(.system(size: settings.bodySize - 2)).foregroundStyle(.secondary) }
                if !r.segments.isEmpty {
                    RichContent(segments: r.segments, fontSize: settings.bodySize, foreground: .primary, linkColor: Theme.accent)
                }
                if let t = r.targetContent, !t.isEmpty {
                    Text(t).font(.system(size: settings.bodySize - 2)).foregroundStyle(.secondary).lineLimit(r.kind == 6 ? 8 : 3)
                        .padding(8).frame(maxWidth: .infinity, alignment: .leading)
                        .background(RoundedRectangle(cornerRadius: 10).fill(Color(.secondarySystemBackground)))
                }
                if r.kind == 1 {
                    if settings.feedReactions { ReactionRow(reactions: r.reactions, noteId: r.id, author: r.pubkey) }
                    HStack(spacing: 28) {
                        Button(action: onReply) { Image(systemName: "arrowshape.turn.up.left") }
                        RepostButton(destination: .timeline, noteId: r.id, author: r.author, preview: r.content)
                        ReactionButtons(noteId: r.id, author: r.pubkey)
                        if !r.mine && r.zappable { ZapButton(pubkey: r.pubkey, noteId: r.id, name: r.author) }
                        ModerationMenu(pubkey: r.pubkey, name: r.author, noteId: r.id, text: r.content)
                    }
                    .buttonStyle(.borderless).font(.system(size: 14)).foregroundStyle(.secondary).padding(.top, 2)
                }
            }
        }
        .padding(.horizontal, 4)
    }

    private func plain(_ segs: [Segment]) -> String {
        segs.map { s -> String in
            switch s {
            case .text(let t): return t
            case .link(let u), .image(let u), .video(let u): return u
            default: return ""
            }
        }.joined()
    }

    /// Line icons in the same style as the reply / like buttons.
    private var badgeSymbol: (String, Color)? {
        switch r.kind {
        case 6: return ("arrow.2.squarepath", Theme.ok)
        case 7: return ("heart.fill", .pink)
        case 42: return ("bubble.left.fill", Theme.accent)
        case 9735: return ("bolt.fill", Theme.zap)
        default: return nil
        }
    }

    private var action: String? {
        switch r.kind {
        case 6: return L("リポスト")
        case 7: return L("リアクション")
        case 42: return L("チャンネルで")
        case 9735: return "Zap"
        default: return r.target != nil ? L("返信") : nil
        }
    }
}

/// Damus-style grouping: consecutive reactions / reposts / zaps on the same
/// note become one row ("A と B があなたの投稿にリアクションしました").
enum NotificationGroup {
    /// group key (first row id) -> rows in the group, newest last
    @MainActor static var members: [String: [FeedRow]] = [:]

    private static func groupable(_ r: FeedRow) -> Bool { [6, 7, 9735].contains(r.kind) && r.target != nil && !r.isYo }

    /// Returns one row per group. Reactions / reposts / zaps to the same note are
    /// merged within a run of such notifications (a reply or mention ends the run),
    /// like Damus. The group row takes the position of its newest event and is
    /// keyed by its first id so the cell stays stable as the group grows.
    @MainActor static func group(_ rows: [FeedRow]) -> [FeedRow] {
        var out: [FeedRow] = []
        var groups: [String: [FeedRow]] = [:]
        var run: [String: [FeedRow]] = [:]      // "kind:target" -> rows in this run
        var order: [String] = []                 // keys in order of their newest row
        func flush() {
            for k in order {
                let g = run[k]!
                var head = g.last!
                head.id = g.first!.id
                // the row must differ whenever any member changes, so the cell is reconfigured
                let sig = g.map { "\($0.author)|\($0.picture ?? "")|\($0.emojiUrl ?? "")" }.joined().hashValue
                head.content = "\(head.content)\u{1F}\(g.count)\u{1F}\(sig)"
                groups[head.id] = g
                out.append(head)
            }
            run = [:]
            order = []
        }
        for r in rows {
            if groupable(r) {
                let k = "\(r.kind):\(r.target!)"
                run[k, default: []].append(r)
                order.removeAll { $0 == k }
                order.append(k)
            } else {
                flush()
                out.append(r)
            }
        }
        flush()
        members = groups
        return out
    }
}

struct GroupedNotificationView: View {
    let rows: [FeedRow]
    let settings: Settings
    @Environment(\.openProfile) private var openProfile

    var body: some View {
        let people = uniquePeople
        let last = rows.last!
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: last.kind == 6 ? "arrow.2.squarepath" : (last.kind == 9735 ? "bolt.fill" : "heart.fill"))
                .font(.system(size: 20)).foregroundStyle(last.kind == 9735 ? Theme.zap : (last.kind == 6 ? Theme.ok : Color.pink))
                .frame(width: 40)
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: -6) {
                    ForEach(people.prefix(8), id: \.pubkey) { p in
                        RemoteImage(url: p.picture, size: 30) {
                            Theme.color(for: p.pubkey).overlay(Text(String(p.author.prefix(1))).font(.system(size: 12, weight: .bold)).foregroundStyle(.white))
                        }
                        .clipShape(Circle())
                        .overlay(Circle().stroke(Color(.systemBackground), lineWidth: 2))
                        .onTapGesture { openProfile(p.pubkey) }
                    }
                    if people.count > 8 {
                        Text("+\(people.count - 8)").font(.caption2.bold()).padding(.leading, 10).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Text(TimeFormat.string(last.createdAt, settings: settings)).font(.system(size: 12).monospacedDigit()).foregroundStyle(.secondary)
                }
                Text(sentence(people, last)).font(.system(size: settings.bodySize - 1))
                if !reactionCounts.isEmpty {
                    HStack(spacing: 8) {
                        ForEach(reactionCounts, id: \.0) { c in
                            HStack(spacing: 2) {
                                if let u = c.1 {
                                    RemoteImage(url: u, size: settings.bodySize + 4) { Text(c.0).font(.caption2) }
                                } else {
                                    Text(c.0).font(.system(size: settings.bodySize))
                                }
                                if c.2 > 1 { Text("×\(c.2)").font(.system(size: settings.bodySize - 3)).foregroundStyle(.secondary) }
                            }
                        }
                    }
                }
                if let t = rows.compactMap(\.targetContent).last, !t.isEmpty {
                    Text(t).font(.system(size: settings.bodySize - 2)).foregroundStyle(.secondary).lineLimit(3)
                }
            }
        }
        .padding(.horizontal, 4)
    }

    private var uniquePeople: [FeedRow] {
        var seen = Set<String>()
        return rows.reversed().filter { seen.insert($0.pubkey).inserted }
    }

    /// (display text, custom emoji url, count) per distinct reaction
    private var reactionCounts: [(String, String?, Int)] {
        guard rows.last?.kind == 7 else { return [] }
        var counts: [(String, String?, Int)] = []
        for r in rows {
            let e = r.content == "+" || r.content.isEmpty ? "❤️" : r.content
            if let i = counts.firstIndex(where: { $0.0 == e }) { counts[i].2 += 1 } else { counts.append((e, r.emojiUrl, 1)) }
        }
        return counts
    }

    private func sentence(_ people: [FeedRow], _ last: FeedRow) -> String {
        let names = people.map(\.author)
        let who: String
        switch names.count {
        case 1: who = names[0]
        case 2: who = L("%@ と %@", names[0], names[1])
        default: who = L("%@、%@ ほか %@ 人", names[0], names[1], names.count - 2)
        }
        switch last.kind {
        case 6: return L("%@があなたの投稿をリポストしました", who)
        case 9735: return L("%@があなたの投稿に Zap しました", who)
        default: return L("%@があなたの投稿にリアクションしました", who)
        }
    }
}

/// Compose screen for the "+ button" posting style.
struct ComposeSheet: View {
    @ObservedObject var tray: AttachmentTray
    @Binding var text: String
    @Binding var replyTo: FeedRow?
    let onSend: () -> Void
    @EnvironmentObject var model: AppModel
    @EnvironmentObject var settings: Settings
    @Environment(\.dismiss) private var dismiss
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let r = replyTo {
                HStack {
                    Rectangle().fill(Theme.accent).frame(width: 3)
                    Text("\(r.author): \(r.content)").font(.footnote).foregroundStyle(.secondary).lineLimit(2)
                    Spacer()
                    Button { replyTo = nil } label: { Image(systemName: "xmark.circle.fill") }.foregroundStyle(.secondary)
                }
                .frame(height: 34)
            }
            TextField("いまどうしてる？", text: $text, axis: .vertical)
                .font(.system(size: settings.bodySize + 1))
                .lineLimit(5...20)
                .focused($focused)
            MentionSuggestions(text: $text, context: replyTo.map { [$0.pubkey] } ?? [])
            AttachmentStrip(tray: tray)
            Spacer(minLength: 0)
            HStack {
                AttachButton(tray: tray)
                EmojiPaletteButton(text: $text)
                Spacer()
                SigningBanner()
            }
        }
        .padding(16)
        .navigationTitle(replyTo == nil ? L("投稿") : L("返信"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) { Button("閉じる") { dismiss() } }
            ToolbarItem(placement: .confirmationAction) {
                Button("投稿", action: onSend).bold()
                    .disabled((text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && tray.urls.isEmpty) || tray.uploading)
            }
        }
        .onAppear { focused = true }
    }
}

/// A Yo (nostr-yo) in notifications: the bundled Yo image (the event's URL is
/// never fetched, per the SPEC) and a "Yo back" button to the verified author.
struct YoRowView: View {
    let r: FeedRow
    let settings: Settings
    @Environment(\.openProfile) private var openProfile

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            Image("yo").resizable().interpolation(.high).frame(width: 40, height: 40)
            RemoteImage(url: r.picture, size: 32) {
                Theme.color(for: r.pubkey).overlay(Text(String(r.author.prefix(1))).font(.system(size: 13, weight: .bold)).foregroundStyle(.white))
            }
            .clipShape(Circle())
            .onTapGesture { openProfile(r.pubkey) }
            VStack(alignment: .leading, spacing: 2) {
                Text(L("%@ から Yo!", r.author)).font(.system(size: settings.bodySize - 1, weight: .bold)).lineLimit(1)
                Text(TimeFormat.string(r.createdAt, settings: settings)).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            YoButton(pubkey: r.pubkey, label: L("Yo! を返す"))
        }
        .padding(.horizontal, 4)
    }
}

/// Sends a Yo to `pubkey` (only on tap; signed by the user's key or signer app).
struct YoButton: View {
    enum State { case idle, sending, sent, failed(String) }
    let pubkey: String
    var label = "Yo!"
    @EnvironmentObject var model: AppModel
    @SwiftUI.State private var state: State = .idle

    var body: some View {
        button.task {
            // UI test hook: -testYoBack YES taps the first Yo button once
            if UserDefaults.standard.bool(forKey: "testYoBack") {
                UserDefaults.standard.set(false, forKey: "testYoBack")
                try? await Task.sleep(for: .seconds(2))
                send()
            }
        }
    }

    private var button: some View {
        Button(action: send) {
            HStack(spacing: 4) {
                switch state {
                case .sending: ProgressView().controlSize(.mini)
                case .sent: Image(systemName: "checkmark")
                case .failed: Image(systemName: "exclamationmark.triangle")
                case .idle: EmptyView()
                }
                Text(label).font(.footnote.bold())
            }
            .padding(.horizontal, 12).padding(.vertical, 6)
            .background(Capsule().fill(Theme.accent))
            .foregroundStyle(.white)
        }
        .buttonStyle(.borderless)
        .disabled(model.npub == nil || model.engine.signerKind() == "readonly" || { if case .sending = state { return true }; return false }())
        .help({ if case let .failed(e) = state { return e }; return "" }())
    }

    private func send() {
        state = .sending
        let engine = model.engine
        let pk = pubkey
        Task {
            do {
                _ = try await Task.detached { try engine.sendYo(pubkey: pk) }.value
                state = .sent
            } catch {
                state = .failed(error.message)
            }
        }
    }
}
