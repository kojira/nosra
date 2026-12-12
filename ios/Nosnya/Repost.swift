import SwiftUI

enum QuoteDestination: Hashable {
    case timeline
    case channel(String)
}

struct QuoteTarget: Identifiable {
    let destination: QuoteDestination
    let noteId: String
    let author: String
    let preview: String
    var id: String { noteId }
}

/// 🔁: choose リポスト or 引用.
struct RepostButton: View {
    let destination: QuoteDestination
    let noteId: String
    let author: String
    let preview: String
    @EnvironmentObject var model: AppModel
    @State private var done = false

    var body: some View {
        Menu {
            Button { repost() } label: { Label("リポスト", systemImage: "arrow.2.squarepath") }
            Button { model.quoteTarget = QuoteTarget(destination: destination, noteId: noteId, author: author, preview: preview) } label: {
                Label("引用", systemImage: "quote.bubble")
            }
        } label: {
            Image(systemName: "arrow.2.squarepath").foregroundStyle(done ? Theme.ok : .secondary)
        }
        .accessibilityLabel("リポスト")
    }

    private func repost() {
        if (try? model.engine.repost(noteId: noteId)) != nil { done = true }
    }
}

/// Quote composer. The "notify the author" choice is remembered.
struct QuoteSheet: View {
    let target: QuoteTarget
    @EnvironmentObject var model: AppModel
    @EnvironmentObject var settings: Settings
    @Environment(\.dismiss) private var dismiss
    @StateObject private var tray = AttachmentTray()
    @State private var text = ""
    @State private var error: String?
    @FocusState private var focused: Bool

    private var ready: Bool {
        !tray.uploading && !tray.hasFailed && tray.items.allSatisfy { $0.url?.isEmpty == false }
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(alignment: .leading, spacing: 6) {
                        AttachmentStrip(tray: tray)
                        if tray.hasFailed {
                            Text("失敗した添付を取り外してから投稿してください。")
                                .font(.caption).foregroundStyle(.red)
                        }
                        HStack(alignment: .bottom) {
                            AttachButton(tray: tray)
                                .accessibilityLabel("写真・動画を添付")
                            TextField("ひとこと", text: $text, axis: .vertical).lineLimit(3...10).focused($focused)
                        }
                    }
                    .buttonStyle(.borderless)
                }
                Section {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(target.author).font(.footnote.bold())
                        Text(target.preview).font(.footnote).foregroundStyle(.secondary).lineLimit(4)
                    }
                }
                Section {
                    Toggle(isOn: $settings.quoteNotify) {
                        Label("元の投稿者に通知する", systemImage: settings.quoteNotify ? "bell" : "bell.slash")
                    }
                } footer: {
                    Text(settings.quoteNotify ? L("%@ さんの通知に届きます（p タグを付けます）。", target.author) : L("%@ さんの通知には届きません（p タグを付けません）。この選択は次も使います。", target.author))
                }
                if let error { Text(error).font(.footnote).foregroundStyle(.red) }
            }
            .navigationTitle("引用")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("やめる") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) { Button("投稿", action: send).disabled(!ready) }
            }
            .onAppear { focused = true }
        }
        .presentationDetents([.medium, .large])
    }

    private func send() {
        guard ready else { return }
        do {
            let content = tray.compose(text)
            switch target.destination {
            case .timeline:
                _ = try model.engine.quoteNote(noteId: target.noteId, content: content, notify: settings.quoteNotify)
            case .channel(let channelId):
                _ = try model.engine.quoteMessage(channelId: channelId, noteId: target.noteId, content: content, notify: settings.quoteNotify)
            }
            dismiss()
        } catch {
            self.error = error.message
        }
    }
}
