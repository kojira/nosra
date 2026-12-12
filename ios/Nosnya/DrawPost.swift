import CryptoKit
import SwiftUI
import UniformTypeIdentifiers
import UIKit

// MARK: - Posting

/// Post sheet: title, words, tags, who may add to it, and whether it also
/// goes to the timeline (as an image with a link).
struct DrawPostSheet: View {
    @ObservedObject var doc: DrawDocument
    var onPosted: () -> Void = {}
    @EnvironmentObject var model: AppModel
    @ObservedObject private var settings = Settings.shared
    @Environment(\.dismiss) private var dismiss
    @State private var title = ""
    @State private var summary = ""
    @State private var tags = ""
    @AppStorage("drawCollab") private var collab = "follows"
    @AppStorage("drawTimeline") private var timeline = true
    /// timeline image: the drawing being drawn (animated WebP) or the finished picture
    @AppStorage("drawAnimated") private var animated = true
    /// file format of the moving picture (other clients differ in what they play)
    /// GIF by default: other clients play it most widely (new key, so the new default applies)
    @AppStorage("drawAnimFormat2") private var format = AnimFormat.gif.rawValue
    @State private var showError = false
    /// the server stored the picture in another format (e.g. GIF turned into WebP)
    @State private var converted: String?
    @State private var notice: String?
    @State private var progress: String?
    /// the server refused the chosen format: offer WebP instead
    @State private var refusedFormat = false
    @State private var busy = false
    @State private var error: String?
    @State private var preview: UIImage?

    var body: some View {
        NavigationStack {
            ScrollViewReader { proxy in
            Form {
                Section {
                    HStack {
                        Spacer()
                        Group {
                            if let preview { Image(uiImage: preview).resizable().interpolation(doc.pixelArt ? .none : .high).scaledToFit() }
                            else { ProgressView() }
                        }
                        .frame(height: 180)
                        Spacer()
                    }
                }
                Section("題名とひとこと") {
                    TextField("題名（なくても可）", text: $title)
                    TextField("ひとこと", text: $summary, axis: .vertical).lineLimit(1...4)
                    TextField("タグ（空白で区切る）", text: $tags).textInputAutocapitalization(.never)
                }
                if doc.parent.isEmpty {
                    Section {
                        Picker("描き足し", selection: $collab) {
                            Text("フォローしている人だけ").tag("follows")
                            Text("誰でも").tag("anyone")
                            Text("許可しない").tag("none")
                        }
                    } footer: { Text("描き足しは、元の絵を消さずに上にレイヤーを重ねます。") }
                } else {
                    Section { Label("自分のレイヤーだけを投稿します。元の絵は写さずに指すだけです。", systemImage: "square.3.layers.3d").font(.footnote) }
                }
                Section {
                    Toggle("タイムラインに出す", isOn: $timeline)
                    if timeline {
                        Picker("出す画像", selection: $animated) {
                            Text("描いていく様子").tag(true)
                            Text("完成品").tag(false)
                        }
                        .pickerStyle(.segmented)
                        if animated {
                            Picker("形式", selection: $format) {
                                ForEach(AnimFormat.allCases) { Text($0.label).tag($0.rawValue) }
                            }
                        }
                    }
                } footer: {
                    Text(timeline
                         ? (animated ? L("描いた順に線が引かれていく動く画像（%@）と、お絵描きへのリンクを投稿します。%@", (AnimFormat(rawValue: format) ?? .gif).label, (AnimFormat(rawValue: format) ?? .gif).note) : L("完成した絵の画像と、お絵描きへのリンクを投稿します。"))
                         : L("お絵描きのギャラリーにだけ出します。"))
                }
                if let progress { Section { HStack { ProgressView(); Text(progress).font(.footnote).foregroundStyle(.secondary) } } }
                if let error {
                    Section {
                        Text(error).foregroundStyle(.red).font(.footnote)
                        if refusedFormat {
                            Button("WebP にして投稿する") { format = AnimFormat.webp.rawValue; Task { await post() } }
                        }
                    }
                    .id("error")
                }
            }
            .onChange(of: error) { _, e in
                if e != nil { showError = true; withAnimation { proxy.scrollTo("error", anchor: .bottom) } }
            }
            .alert("投稿しました", isPresented: Binding(get: { notice != nil }, set: { if !$0 { notice = nil; dismiss(); onPosted() } })) {
                Button("OK") {}
            } message: { Text(notice ?? "") }
            .alert("投稿できませんでした", isPresented: $showError) {
                if refusedFormat {
                    Button("WebP にして投稿する") { format = AnimFormat.webp.rawValue; Task { await post() } }
                    Button("完成品の静止画で投稿する") { animated = false; Task { await post() } }
                }
                Button("閉じる", role: .cancel) {}
            } message: { Text(error ?? "") }
            }
            .navigationTitle("絵を投稿").navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("やめる") { dismiss() }.disabled(busy) }
                ToolbarItem(placement: .confirmationAction) {
                    if busy { ProgressView() } else { Button("投稿") { Task { await post() } }.bold() }
                }
            }
            .interactiveDismissDisabled(busy)
            .task {
                let d = doc.drawing
                preview = await Task.detached { DrawRender.image(d, maxSide: 540) }.value
            }
        }
    }

    private func post() async {
        busy = true; error = nil; refusedFormat = false
        defer { busy = false }
        let full = doc.drawing
        let d = doc.ownDrawing
        let parent = doc.parent
        let pixel = doc.pixelArt
        let animServer = settings.animServer
        let stillServer = settings.blossomServer
        let engine = model.engine
        let id = doc.id
        do {
            let enc = try drawEncode(drawing: d)
            // the image for the timeline and the gallery thumbnail
            // the picture shown is the whole drawing (with what it adds onto)
            let anim = timeline && animated && DrawRender.steps(full) > 1
            progress = anim ? L("動く画像を作っています") : L("画像を用意しています")
            let fmt = AnimFormat(rawValue: format) ?? .gif
            let sent = anim ? fmt : nil
            let server = anim ? animServer : stillServer
            let blob: (url: String, sameFile: Bool) = try await Task.detached(priority: .userInitiated) { () throws -> (url: String, sameFile: Bool) in
                let data: Data
                let mime: String
                if anim {
                    data = try DrawAnimation.make(full, pixel: pixel, from: DrawRender.steps(full) - DrawRender.steps(d), format: fmt)
                    mime = fmt.mime
                } else {
                    let png = DrawRender.image(full, maxSide: 720, pixelSharp: pixel).pngData() ?? Data()
                    guard let (c, m) = ImageCompressor.compress(png, type: .png, level: .high) else { return ("", true) }
                    data = c; mime = m
                }
                let b = try engine.uploadMedia(data: data, mime: mime, server: server)
                return (b.url, b.sha256 == SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined())
            }.value
            let imageURL = blob.url
            if let sent, sent != .webp, !blob.sameFile {
                converted = L("画像サーバーが %@ を別の形式に変えて保存しました（%@）。ほかのアプリで動かないことがあります。", sent.label, URL(string: imageURL)?.pathExtension ?? "")
            }
            progress = L("投稿しています")
            let hashtags = tags.split(whereSeparator: { $0 == " " || $0 == "　" }).map(String.init)
            let post = DrawPost(identifier: id, title: title, summary: summary, hashtags: hashtags, collab: collab,
                                content: enc.content, width: d.width, height: d.height,
                                layers: UInt32(d.layers.filter(\.visible).count), pixel: pixel,
                                imageUrl: imageURL, parent: parent, timeline: timeline)
            _ = try await Task.detached { try engine.postDrawing(p: post) }.value
            DrawPosted.mark(id)
            if let converted {
                // posted, but tell what happened to the picture
                progress = nil
                self.error = nil
                notice = converted
                return
            }
            dismiss()
            onPosted()
        } catch {
            let msg = error.message
            let fmt = AnimFormat(rawValue: format) ?? .gif
            if timeline && animated && fmt != .webp && (msg.contains("not allowed") || msg.contains("type") || msg.contains("（4")) {
                // e.g. share.yabu.me accepts PNG only as a still picture
                self.error = L("画像サーバー（%@）が %@ の動く画像を受け付けませんでした。\n%@", settings.animServer.replacingOccurrences(of: "https://", with: ""), fmt.label, msg)
                refusedFormat = true
            } else {
                self.error = msg
            }
        }
        progress = nil
    }
}

/// File format of the moving picture.
enum AnimFormat: String, CaseIterable, Identifiable {
    case webp, apng, gif
    var id: String { rawValue }
    var label: String { ["webp": "WebP", "apng": "PNG（APNG）", "gif": "GIF"][rawValue]! }
    /// APNG is sent as image/png: it is a PNG to everyone, and .png URLs are what other clients recognize
    var mime: String { ["webp": "image/webp", "apng": "image/png", "gif": "image/gif"][rawValue]! }
    var note: String {
        switch self {
        case .webp: return L("いちばん小さく、色もきれいです。")
        case .apng: return L("色はきれいですが、大きくなります。")
        case .gif: return L("多くのアプリで動きます。色は 256 色に減ります。")
        }
    }
}

/// The stroke-order animation for the timeline
/// (spec 9: ≤ 6 s, 15 fps, ≤ 720 px, holds the finished picture 2 s, ~2 MB).
enum DrawAnimation {
    static func webp(_ d: Drawing, pixel: Bool, from: Int = 0) throws -> Data { try make(d, pixel: pixel, from: from, format: .webp) }

    /// `from`: steps already there when the animation starts (additions show the
    /// drawing below them right away and animate only the new part)
    static func make(_ d: Drawing, pixel: Bool, from: Int = 0, format: AnimFormat) throws -> Data {
        let total = DrawRender.steps(d)
        let start = max(0, min(from, total - 1))
        // PNG / GIF are much larger than WebP: start smaller and with fewer frames
        var side: CGFloat = format == .webp ? 720 : 540
        var quality: Float = 75
        var fps = format == .webp ? 15 : 10
        // shrink when the result is too large
        for _ in 0..<4 {
            let out = try encode(d, start: start, total: total, side: side, quality: quality, pixel: pixel, fps: fps, format: format)
            if out.count <= 2_000_000 { return out }
            side *= 0.75; quality -= 10; fps = max(6, fps - 2)
        }
        return try encode(d, start: start, total: total, side: side, quality: quality, pixel: pixel, fps: fps, format: format)
    }

    private static func encode(_ d: Drawing, start: Int, total: Int, side: CGFloat, quality: Float, pixel: Bool, fps: Int, format: AnimFormat) throws -> Data {
        if format != .webp { return try encodeImageIO(d, start: start, total: total, side: side, pixel: pixel, fps: fps, format: format) }
        let scale = side / CGFloat(max(d.width, d.height))
        let w = max(1, Int(CGFloat(d.width) * scale)), h = max(1, Int(CGFloat(d.height) * scale))
        // drawing time: up to 4 s (a few strokes take less), then the picture stays 2 s
        let drawMs = min(4000, max(1000, (total - start) * 250))
        let frames = max(2, drawMs * fps / 1000)
        let enc = try AnimWebp(width: UInt32(w), height: UInt32(h), quality: quality)
        let space = CGColorSpace(name: CGColorSpace.sRGB)!
        var rgba = [UInt8](repeating: 0, count: w * h * 4)
        for f in 0...frames {
            let pos = Double(start) + Double(total - start) * Double(f) / Double(frames)
            let ok = rgba.withUnsafeMutableBytes { buf -> Bool in
                guard let ctx = CGContext(data: buf.baseAddress, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4,
                                          space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return false }
                ctx.setFillColor(UIColor.white.cgColor)
                ctx.fill(CGRect(x: 0, y: 0, width: w, height: h))
                ctx.translateBy(x: 0, y: CGFloat(h)); ctx.scaleBy(x: 1, y: -1)   // UIKit orientation
                ctx.scaleBy(x: scale, y: scale)
                if pixel { ctx.setShouldAntialias(false) }
                DrawRender.draw(d, in: ctx, upTo: Int(pos), partial: CGFloat(pos - floor(pos)))
                return true
            }
            guard ok else { throw NSError(domain: "nosnya", code: 2, userInfo: [NSLocalizedDescriptionKey: L("画像を作れませんでした")]) }
            try enc.addFrame(rgba: Data(rgba), timestampMs: Int32(f * 1000 / fps))
        }
        return try enc.finish(endMs: Int32(frames * 1000 / fps + 2000))
    }

    /// One frame of the animation at `pos` steps, as a CGImage (white background).
    private static func frame(_ d: Drawing, pos: Double, w: Int, h: Int, scale: CGFloat, pixel: Bool) -> CGImage? {
        guard let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0, space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return nil }
        ctx.setFillColor(UIColor.white.cgColor)
        ctx.fill(CGRect(x: 0, y: 0, width: w, height: h))
        ctx.translateBy(x: 0, y: CGFloat(h)); ctx.scaleBy(x: 1, y: -1)
        ctx.scaleBy(x: scale, y: scale)
        if pixel { ctx.setShouldAntialias(false) }
        DrawRender.draw(d, in: ctx, upTo: Int(pos), partial: CGFloat(pos - floor(pos)))
        return ctx.makeImage()
    }

    /// Animated PNG (APNG) or GIF with ImageIO; loops forever, last frame held 2 s.
    private static func encodeImageIO(_ d: Drawing, start: Int, total: Int, side: CGFloat, pixel: Bool, fps: Int, format: AnimFormat) throws -> Data {
        let scale = side / CGFloat(max(d.width, d.height))
        let w = max(1, Int(CGFloat(d.width) * scale)), h = max(1, Int(CGFloat(d.height) * scale))
        let drawMs = min(4000, max(1000, (total - start) * 250))
        let frames = max(2, drawMs * fps / 1000)
        let out = NSMutableData()
        let type = (format == .gif ? UTType.gif : UTType.png).identifier as CFString
        let key = format == .gif ? kCGImagePropertyGIFDictionary : kCGImagePropertyPNGDictionary
        let loopKey = format == .gif ? kCGImagePropertyGIFLoopCount : kCGImagePropertyAPNGLoopCount
        let delayKey = format == .gif ? kCGImagePropertyGIFDelayTime : kCGImagePropertyAPNGDelayTime
        guard let dst = CGImageDestinationCreateWithData(out, type, frames + 1, nil) else {
            throw NSError(domain: "nosnya", code: 3, userInfo: [NSLocalizedDescriptionKey: L("画像を作れませんでした")])
        }
        CGImageDestinationSetProperties(dst, [key: [loopKey: 0]] as CFDictionary)
        for f in 0...frames {
            let pos = Double(start) + Double(total - start) * Double(f) / Double(frames)
            guard let img = autoreleasepool(invoking: { frame(d, pos: pos, w: w, h: h, scale: scale, pixel: pixel) }) else { continue }
            let delay = f == frames ? 2.0 : 1.0 / Double(fps)
            CGImageDestinationAddImage(dst, img, [key: [delayKey: delay]] as CFDictionary)
        }
        guard CGImageDestinationFinalize(dst) else {
            throw NSError(domain: "nosnya", code: 3, userInfo: [NSLocalizedDescriptionKey: L("画像を作れませんでした")])
        }
        return out as Data
    }
}

/// Drafts that have been posted (so the gallery can mark them).
enum DrawPosted {
    static func mark(_ id: String) {
        var s = Set(UserDefaults.standard.stringArray(forKey: "drawPosted") ?? [])
        s.insert(id)
        UserDefaults.standard.set(Array(s), forKey: "drawPosted")
    }
    static func contains(_ id: String) -> Bool { (UserDefaults.standard.stringArray(forKey: "drawPosted") ?? []).contains(id) }
}

// MARK: - Gallery card and viewer

/// Renders a posted drawing (decoded once, off the main thread).
struct DrawingThumb: View {
    let content: String
    var side: CGFloat = 360
    @State private var img: UIImage?
    var body: some View {
        RoundedRectangle(cornerRadius: 12).fill(Color.white)
            .aspectRatio(1, contentMode: .fit)
            .overlay { if let img { Image(uiImage: img).resizable().interpolation(.none).scaledToFit() } }
            .clipShape(RoundedRectangle(cornerRadius: 12))
            .task(id: content) {
                let c = content, s = side
                img = await Task.detached(priority: .utility) { drawDecode(content: c).map { DrawRender.image($0, maxSide: s, pixelSharp: true) } }.value
            }
    }
}

struct DrawingCell: View {
    let row: DrawingRow
    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            DrawingThumb(content: row.content)
            HStack(spacing: 4) {
                RemoteImage(url: row.picture, size: 16) { Theme.color(for: row.pubkey) }.clipShape(Circle())
                Text(row.title.isEmpty ? row.author : row.title).font(.caption).lineLimit(1)
                Spacer(minLength: 0)
                if row.collab != "none" { Image(systemName: "person.2.fill").font(.caption2).foregroundStyle(Theme.accent) }
            }
        }
    }
}

/// Start adding onto a drawing (the merged picture below is read-only).
struct AddRoute: Hashable {
    let parent: String
    let base: Drawing
    let id = UUID()
    static func == (a: AddRoute, b: AddRoute) -> Bool { a.id == b.id }
    func hash(into h: inout Hasher) { h.combine(id) }
}

extension DrawDocument {
    /// reopen a draft (an addition keeps its base layers locked)
    static func draft(_ id: String) -> DrawDocument {
        let doc = DrawDocument(id: id, drawing: DrawDrafts.load(id))
        if let m = DrawDrafts.meta(id) {
            doc.parent = m.parent
            doc.baseLayers = m.baseLayers
            doc.active = max(doc.active, m.baseLayers)
        }
        return doc
    }
}

struct DrawingRoute: Hashable {
    let pubkey: String
    let identifier: String
    /// id understood by openNote: "draw:<pubkey>:<d>"
    var noteId: String { "draw:\(pubkey):\(identifier)" }
}

extension NavigationPath {
    /// push a note, or a drawing when the id is "draw:<pubkey>:<d>"
    mutating func appendNote(_ id: String, destination: QuoteDestination = .timeline) {
        if id.hasPrefix("draw:") {
            let parts = id.split(separator: ":", maxSplits: 2).map(String.init)
            if parts.count == 3 { append(DrawingRoute(pubkey: parts[1], identifier: parts[2])); return }
        }
        append(NoteRoute(id: id, destination: destination))
    }
}

/// One drawing: the whole picture (with everything it adds onto) drawn in
/// stroke order, its family tree (collab), and "描き足す".
struct DrawingView: View {
    let pubkey: String
    let identifier: String
    @EnvironmentObject var model: AppModel
    @ObservedObject private var settings = Settings.shared
    @Environment(\.openProfile) private var openProfile
    @Environment(\.openNote) private var openNote
    @Environment(\.dismiss) private var dismiss
    @State private var row: DrawingRow?
    @State private var drawing: Drawing?
    /// steps of the drawings below this one (shown at once, not animated)
    @State private var baseSteps = 0
    @State private var pos = 0.0
    @State private var total = 0
    @State private var playing = false
    @State private var path: [DrawingRow] = []
    @State private var family: [DrawNode] = []
    @State private var version = ""
    @State private var canAdd = false
    @State private var branchesOf: DrawingRow?
    @State private var showTree = false
    @State private var confirmDelete = false
    @State private var error: String?
    @State private var addRoute: AddRoute?

    private var address: String { "31892:\(pubkey):\(identifier)" }
    private var children: [DrawNode] {
        guard let me = family.first(where: { $0.row.address == address }) else { return [] }
        return family.filter { $0.row.parent == address && $0.depth == me.depth + 1 && !$0.hidden }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                ZStack {
                    RoundedRectangle(cornerRadius: 14).fill(Color.white)
                    if let drawing {
                        DrawingFrame(drawing: drawing, upTo: Int(pos), partial: CGFloat(pos - floor(pos)))
                    } else {
                        ProgressView()
                    }
                }
                .aspectRatio(CGFloat(drawing?.width ?? 1) / CGFloat(max(1, drawing?.height ?? 1)), contentMode: .fit)
                .clipShape(RoundedRectangle(cornerRadius: 14))
                .onTapGesture { replay() }
                if total > 0 {
                    HStack {
                        Button { replay() } label: { Label(playing ? L("再生中") : L("描いた順に見る"), systemImage: playing ? "pause.fill" : "play.fill") }
                            .font(.footnote).disabled(playing)
                        Spacer()
                        if canAdd, let d = drawing {
                            Button { addRoute = AddRoute(parent: address, base: d) } label: { Label("描き足す", systemImage: "plus.square.on.square") }
                                .buttonStyle(.borderedProminent).tint(Theme.accent).font(.footnote.bold())
                        }
                    }
                }
                if let r = row {
                    if !r.title.isEmpty { Text(r.title).font(.title3.bold()) }
                    if !r.summary.isEmpty { Text(r.summary).font(.system(size: settings.bodySize)) }
                    HStack(spacing: 8) {
                        RemoteImage(url: r.picture, size: 28) { Theme.color(for: r.pubkey) }.clipShape(Circle())
                        VStack(alignment: .leading, spacing: 1) {
                            Text(r.author).font(.subheadline.bold())
                            Text(TimeFormat.absolute(r.createdAt, settings: settings)).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                        }
                    }
                    .onTapGesture { openProfile(r.pubkey) }
                    collabRow(r)
                    if path.count > 1 || !children.isEmpty || family.count > 1 { lineage }
                    if let error { Text(error).font(.footnote).foregroundStyle(.red) }
                }
            }
            .padding(14)
        }
        .navigationTitle("お絵描き").navigationBarTitleDisplayMode(.inline)
        .toolbar(.hidden, for: .tabBar)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Menu {
                    if let r = row {
                        Button { UIPasteboard.general.string = "nostr:" + r.naddr } label: { Label("リンクをコピー", systemImage: "link") }
                        if let d = drawing {
                            ShareLink(item: Image(uiImage: DrawRender.image(d, maxSide: 1080, pixelSharp: true)), preview: SharePreview(r.title.isEmpty ? L("お絵描き") : r.title)) {
                                Label("画像を共有", systemImage: "square.and.arrow.up")
                            }
                        }
                        if r.pubkey == model.engine.myPubkey() {
                            Button(role: .destructive) { confirmDelete = true } label: { Label("この絵を消す", systemImage: "trash") }
                        }
                    }
                } label: { Image(systemName: "ellipsis.circle") }
            }
        }
        .confirmationDialog("この絵を消しますか？", isPresented: $confirmDelete, titleVisibility: .visible) {
            Button("消す", role: .destructive) {
                guard let r = row else { return }
                do { try model.engine.deleteDrawing(id: r.id, identifier: r.identifier); dismiss() }
                catch { self.error = error.message }
            }
        } message: { Text("リレーに削除をお願いします（NIP-09）。すでに見た人の端末には残ることがあります。") }
        .sheet(item: $branchesOf) { b in
            BranchList(title: L("ここからの描き足し"), nodes: family.filter { $0.row.parent == b.address && !$0.hidden }, open: open)
                .presentationDetents([.medium, .large])
        }
        .sheet(isPresented: $showTree) {
            BranchList(title: L("系図"), nodes: family, open: open, tree: true, current: address).presentationDetents([.large])
        }
        .navigationDestination(item: $addRoute) { r in DrawEditor(doc: DrawDocument(addingTo: r.parent, base: r.base)) }
        .onAppear { model.engine.openDrawingFamily(address: address); load() }
        .onChange(of: model.tick) { _, _ in load() }
    }

    @ViewBuilder private func collabRow(_ r: DrawingRow) -> some View {
        let mine = r.pubkey == model.engine.myPubkey() && r.parent.isEmpty
        HStack {
            Label(collabText(r.collab), systemImage: r.collab == "none" ? "lock" : "person.2")
                .font(.footnote).foregroundStyle(.secondary)
            Spacer()
            if mine {
                Menu("変える") {
                    ForEach([("follows", L("フォローしている人だけ")), ("anyone", L("誰でも")), ("none", L("許可しない"))], id: \.0) { v, label in
                        Button { setCollab(v) } label: { if r.collab == v { Label(label, systemImage: "checkmark") } else { Text(label) } }
                    }
                }
                .font(.footnote)
            }
        }
    }

    /// path from the first drawing to this one; branch counts; additions below
    private var lineage: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("系図").font(.caption.bold()).foregroundStyle(.secondary)
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(Array(path.enumerated()), id: \.element.address) { i, p in
                        if i > 0 { Image(systemName: "chevron.right").font(.caption2).foregroundStyle(.secondary) }
                        let others = family.filter { $0.row.parent == p.address && !$0.hidden }.count
                        VStack(spacing: 3) {
                            DrawingThumb(content: p.content, side: 160).frame(width: 64)
                                .overlay(RoundedRectangle(cornerRadius: 12).stroke(p.address == address ? Theme.accent : .clear, lineWidth: 2))
                            Text(p.author).font(.caption2).lineLimit(1).frame(maxWidth: 70)
                            if others > 1 {
                                Button { branchesOf = p } label: { Label("\(others)", systemImage: "arrow.triangle.branch").font(.caption2) }
                            }
                        }
                        .onTapGesture { if p.address != address { open(p) } }
                    }
                }
            }
            if !children.isEmpty {
                Text(L("この絵への描き足し（%@）", children.count)).font(.caption.bold()).foregroundStyle(.secondary)
                LazyVGrid(columns: [GridItem(.flexible(), spacing: 8), GridItem(.flexible(), spacing: 8), GridItem(.flexible(), spacing: 8)], spacing: 8) {
                    ForEach(children, id: \.row.address) { c in
                        Button { open(c.row) } label: { DrawingCell(row: c.row) }.buttonStyle(.plain)
                    }
                }
            }
            if family.count > 1 {
                Button { showTree = true } label: { Label(L("系図をすべて見る（%@ 枚）", family.filter { !$0.hidden }.count), systemImage: "list.bullet.indent") }.font(.footnote)
            }
        }
    }

    private func open(_ r: DrawingRow) {
        branchesOf = nil; showTree = false
        openNote(DrawingRoute(pubkey: r.pubkey, identifier: r.identifier).noteId)
    }

    private func setCollab(_ v: String) {
        do { try model.engine.setDrawingCollab(identifier: identifier, collab: v); version = ""; Task { try? await Task.sleep(for: .milliseconds(300)); load() } }
        catch { self.error = error.message }
    }

    private func collabText(_ c: String) -> String {
        switch c {
        case "anyone": return L("誰でも描き足せます")
        case "follows": return L("作者がフォローしている人が描き足せます")
        default: return L("描き足しは許可されていません")
        }
    }

    private func load() {
        let v = model.engine.drawingFamilyVersion(address: address)
        guard v != version else { return }
        version = v
        guard let r = model.engine.drawing(pubkey: pubkey, identifier: identifier) else { return }
        let first = row == nil
        row = r
        path = model.engine.drawingPath(address: address)
        family = model.engine.drawingFamily(address: address)
        canAdd = model.engine.canAddToDrawing(address: address)
        let engine = model.engine, a = address
        Task {
            let (merged, own) = await Task.detached { (engine.drawingMerged(address: a), drawDecode(content: r.content)) }.value
            guard let merged else { return }
            let changed = drawing == nil || drawing!.layers.count != merged.layers.count
            drawing = merged
            total = DrawRender.steps(merged)
            baseSteps = max(0, total - (own.map { DrawRender.steps($0) } ?? total))
            if first || changed { replay() } else { pos = Double(total) }
        }
    }

    /// the drawings below appear at once; this drawing's strokes are drawn in about 4 s
    private func replay() {
        guard !playing, total > 0 else { return }
        playing = true
        let start = Double(baseSteps)
        pos = start
        let frames = 120
        Task {
            for f in 1...frames {
                try? await Task.sleep(for: .milliseconds(33))
                pos = start + (Double(total) - start) * Double(f) / Double(frames)
            }
            playing = false
        }
    }
}

extension DrawingRow: Identifiable {}

/// Additions as a list (branches from one stage) or the whole tree, indented.
struct BranchList: View {
    let title: String
    let nodes: [DrawNode]
    let open: (DrawingRow) -> Void
    var tree = false
    var current = ""
    @ObservedObject private var settings = Settings.shared
    @Environment(\.dismiss) private var dismiss
    var body: some View {
        NavigationStack {
            List {
                let minDepth = nodes.map(\.depth).min() ?? 0
                ForEach(nodes, id: \.row.address) { n in
                    if n.hidden {
                        Label("ミュートした人の枝（隠しています）", systemImage: "eye.slash").font(.footnote).foregroundStyle(.secondary)
                            .padding(.leading, tree ? CGFloat(n.depth - minDepth) * 18 : 0)
                    } else {
                        Button { dismiss(); open(n.row) } label: {
                            HStack(spacing: 10) {
                                DrawingThumb(content: n.row.content, side: 160).frame(width: 52)
                                    .overlay(RoundedRectangle(cornerRadius: 12).stroke(n.row.address == current ? Theme.accent : .clear, lineWidth: 2))
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(n.row.title.isEmpty ? n.row.author : n.row.title).font(.subheadline).lineLimit(1)
                                    Text("\(n.row.author) · \(TimeFormat.absolute(n.row.createdAt, settings: settings))").font(.caption.monospacedDigit()).foregroundStyle(.secondary).lineLimit(1)
                                }
                                Spacer()
                                if n.children > 0 { Label("\(n.children)", systemImage: "arrow.triangle.branch").font(.caption2).foregroundStyle(.secondary) }
                            }
                        }
                        .buttonStyle(.plain)
                        .padding(.leading, tree ? CGFloat(n.depth - minDepth) * 18 : 0)
                    }
                }
            }
            .listStyle(.plain)
            .navigationTitle(title).navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("閉じる") { dismiss() } } }
        }
    }
}

/// Stroke-order playback of a drawing (editor preview): play / pause, scrub, speed.
struct StrokePlayer: View {
    let drawing: Drawing
    @Environment(\.dismiss) private var dismiss
    /// position in steps; the fraction is how much of the next stroke is drawn
    @State private var pos = 0.0
    private var step: Int { Int(pos) }
    @State private var playing = false
    @State private var seconds = 4.0
    @State private var run = 0
    private var total: Int { DrawRender.steps(drawing) }

    var body: some View {
        NavigationStack {
            VStack(spacing: 14) {
                ZStack {
                    Color.white
                    DrawingFrame(drawing: drawing, upTo: step, partial: CGFloat(pos - floor(pos)))
                }
                .aspectRatio(CGFloat(drawing.width) / CGFloat(max(1, drawing.height)), contentMode: .fit)
                .clipShape(RoundedRectangle(cornerRadius: 14))
                .onTapGesture { toggle() }
                HStack(spacing: 12) {
                    Button { toggle() } label: { Image(systemName: playing ? "pause.fill" : "play.fill").font(.title2).frame(width: 44, height: 44) }
                        .accessibilityLabel(playing ? L("止める") : L("再生"))
                    Slider(value: Binding(get: { pos }, set: { playing = false; run += 1; pos = $0 }), in: 0...Double(max(1, total)))
                    Text("\(step)/\(total)").font(.caption.monospacedDigit()).foregroundStyle(.secondary).frame(minWidth: 64, alignment: .trailing)
                }
                Picker("速さ", selection: $seconds) {
                    Text("2 秒").tag(2.0)
                    Text("4 秒").tag(4.0)
                    Text("8 秒").tag(8.0)
                    Text("1 本ずつ").tag(0.0)
                }
                .pickerStyle(.segmented)
                Text("タイムラインに出すアニメーションも、この順番になります。").font(.caption).foregroundStyle(.secondary)
                Spacer()
            }
            .padding(16)
            .navigationTitle("描いた順に見る").navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("閉じる") { dismiss() } } }
            .onAppear { pos = 0; toggle() }
            .onChange(of: seconds) { _, _ in if playing { playing = false; run += 1; toggle() } }
        }
    }

    private func toggle() {
        if playing { playing = false; run += 1; return }
        guard total > 0 else { return }
        if pos >= Double(total) { pos = 0 }
        playing = true
        run += 1
        let my = run
        let start = pos
        Task {
            // 30 frames a second; "1 本ずつ" takes 0.6 s per stroke, else the whole drawing in `seconds`
            let n = Double(total) - start
            let duration = seconds == 0 ? n * 0.6 : seconds * n / Double(total)
            let frames = max(1, Int(duration * 30))
            for f in 1...frames {
                try? await Task.sleep(for: .milliseconds(33))
                guard run == my else { return }
                pos = start + n * Double(f) / Double(frames)
            }
            if run == my { playing = false }
        }
    }
}

/// Drawing scaled to fit, drawn up to `upTo` steps (strokes / painted cells).
struct DrawingFrame: UIViewRepresentable {
    let drawing: Drawing
    let upTo: Int
    var partial: CGFloat = 0
    func makeUIView(context: Context) -> FrameView { let v = FrameView(); v.backgroundColor = .white; return v }
    func updateUIView(_ v: FrameView, context: Context) { v.drawing = drawing; v.upTo = upTo; v.partial = partial; v.setNeedsDisplay() }

    final class FrameView: UIView {
        var drawing: Drawing?
        var upTo = Int.max
        var partial: CGFloat = 0
        override func draw(_ rect: CGRect) {
            guard let d = drawing, let ctx = UIGraphicsGetCurrentContext() else { return }
            let s = min(bounds.width / CGFloat(d.width), bounds.height / CGFloat(d.height))
            ctx.translateBy(x: (bounds.width - CGFloat(d.width) * s) / 2, y: (bounds.height - CGFloat(d.height) * s) / 2)
            ctx.scaleBy(x: s, y: s)
            ctx.interpolationQuality = .none
            DrawRender.draw(d, in: ctx, upTo: upTo, partial: partial)
        }
    }
}

/// Timeline card for a note that links a drawing (nostr:naddr of kind 31892).
struct DrawingCard: View {
    let pubkey: String
    let identifier: String
    @EnvironmentObject var model: AppModel
    @Environment(\.openNote) private var openNote
    @State private var row: DrawingRow?
    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "paintbrush.pointed.fill").foregroundStyle(Theme.accent)
                Text("お絵描き").font(.caption.bold()).foregroundStyle(.secondary)
                if let r = row, !r.title.isEmpty { Text(r.title).font(.caption).lineLimit(1) }
                Spacer()
                Image(systemName: "play.circle").foregroundStyle(.secondary)
            }
            if let r = row {
                DrawingThumb(content: r.content, side: 480).frame(maxWidth: 260)
            } else {
                HStack(spacing: 6) { ProgressView().controlSize(.small); Text("読み込み中").font(.footnote).foregroundStyle(.secondary) }
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 12).fill(Color(.secondarySystemBackground).opacity(0.6)))
        .overlay(RoundedRectangle(cornerRadius: 12).stroke(Color(.separator), lineWidth: 0.5))
        .contentShape(RoundedRectangle(cornerRadius: 12))
        .onTapGesture { openNote(DrawingRoute(pubkey: pubkey, identifier: identifier).noteId) }
        .onAppear(perform: load)
        .onChange(of: model.tick) { _, _ in if row == nil { load() } }
    }
    private func load() { if row == nil, let r = model.engine.drawing(pubkey: pubkey, identifier: identifier) { row = r } }
}
