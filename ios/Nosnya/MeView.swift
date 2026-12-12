import SwiftUI

struct MeView: View {
    @EnvironmentObject var model: AppModel
    @EnvironmentObject var settings: Settings
    @State private var secret = ""
    @State private var readonly = ""
    @State private var error: String?
    @State private var newNsec: String?
    // UI test hook: -testBunker <uri> opens the NIP-46 screen with it filled in
    @State private var openRemote = UserDefaults.standard.string(forKey: "testBunker") != nil

    @State private var path = NavigationPath()
    @State private var editingProfile = false

    /// pushed from the profile screen: no own NavigationStack
    var embedded = false

    var body: some View {
        if embedded { settingsList } else { NavigationStack(path: $path) { settingsList.profileNavigation(path: $path) } }
    }

    private var settingsList: some View {
            List {
                if let npub = model.npub {
                    Section("アカウント") {
                        Text(npub).font(.system(.footnote, design: .monospaced)).textSelection(.enabled)
                        LabeledContent("署名", value: ["remote": L("署名アプリ（NIP-46）"), "readonly": L("見るだけ（npub）")][model.engine.signerKind()] ?? L("この端末の鍵"))
                        if let n = newNsec {
                            VStack(alignment: .leading, spacing: 4) {
                                Text("秘密鍵（必ず控えてください）").font(.caption.bold()).foregroundStyle(.red)
                                Text(n).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                            }
                        }
                        if model.engine.signerKind() != "readonly" {
                            Button { editingProfile = true } label: { Label("プロフィールを編集", systemImage: "person.text.rectangle") }
                        }
                        Button("ログアウト", role: .destructive) { model.logout(); newNsec = nil }
                    }
                } else {
                    Section("はじめる") {
                        Button("鍵を作る") {
                            do { try model.createKey(); newNsec = Keychain.load() } catch { self.error = error.message }
                        }
                    }
                    Section {
                        NavigationLink("署名アプリでログイン（NIP-46）") { RemoteLoginView() }
                    } footer: {
                        Text("秘密鍵を nosnya に渡さずに使えます。nsec.app、Amber、nak bunker などの署名アプリで承認します。")
                    }
                    Section {
                        TextField("npub1…", text: $readonly)
                            .textInputAutocapitalization(.never).autocorrectionDisabled()
                            .font(.system(.footnote, design: .monospaced))
                        Button("見るだけで始める") {
                            do { try model.loginReadonly(readonly); readonly = "" } catch { self.error = L("npub を読めませんでした") }
                        }
                        .disabled(readonly.isEmpty)
                    } header: { Text("npub で見るだけ") } footer: { Text("投稿やリアクションはできません。") }
                    Section("nsec でログイン") {
                        SecureField("nsec1…", text: $secret)
                            .textInputAutocapitalization(.never).autocorrectionDisabled()
                        Button("ログイン") {
                            do { try model.login(secret); secret = "" } catch { self.error = L("鍵を読めませんでした") }
                        }
                        .disabled(secret.isEmpty)
                        if let e = error { Text(e).foregroundStyle(.red).font(.footnote) }
                        Text("秘密鍵はこの端末の Keychain にだけ保存されます").font(.caption).foregroundStyle(.secondary)
                    }
                }
                if model.npub != nil {
                    Section {
                        NavigationLink {
                            YoListView().navActions(NavActions(path: $path))
                        } label: {
                            HStack { Image("yo").resizable().frame(width: 28, height: 28); Text("Yo") }
                        }
                    } footer: {
                        Text("プロフィール画面の「Yo!」で、相手に Yo を送れます（nostr-yo 方式）。")
                    }
                }
                Section("設定") {
                    NavigationLink("表示") { DisplaySettingsView() }
                    NavigationLink("画像の投稿") { MediaSettingsView() }
                    NavigationLink { WalletSettingsView() } label: { Label("ウォレット", systemImage: "bolt") }
                    NavigationLink { MuteSettingsView() } label: { Label("ミュート", systemImage: "speaker.slash") }
                    NavigationLink { RelayListEditor() } label: { Label("リレー", systemImage: "antenna.radiowaves.left.and.right") }
                    NavigationLink("クラスタ") { ClusterView() }
                }
                Section {
                    NavigationLink("利用規約とプライバシー") { TermsView() }
                    LabeledContent("バージョン", value: "\(Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "?")（build \(Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "?")）")
                    LabeledContent("のすにゃ core", value: coreVersion())
                    MemoryRow()
                }
            }
            .navigationDestination(isPresented: $openRemote) { RemoteLoginView() }
            .sheet(isPresented: $editingProfile) { ProfileEditView() }
            .toolbar { if !embedded { ToolbarItem(placement: .topBarTrailing) { SignalButton() } } }
            .navigationTitle("設定")
            .onAppear { MemLog.shared.mark("settings") }
            .navigationBarTitleDisplayMode(.inline)
            .toolbar(embedded ? .hidden : .automatic, for: .tabBar)
    }
}

/// Design v0.2/v0.3 screen 9.
struct DisplaySettingsView: View {
    @EnvironmentObject var settings: Settings
    private var labels: [String] { [L("小"), L("やや小"), L("標準"), L("大"), L("特大")] }

    var body: some View {
        List {
            Section {
                Picker("外観", selection: $settings.appearance) {
                    Text("システムに合わせる").tag(AppAppearance.system)
                    Text("ライト").tag(AppAppearance.light)
                    Text("ダーク").tag(AppAppearance.dark)
                }
            }
            Section("文字サイズ") {
                VStack(spacing: 8) {
                    Slider(value: Binding(get: { Double(settings.fontStep) }, set: { settings.fontStep = Int($0.rounded()) }), in: 0...4, step: 1)
                    HStack { ForEach(0..<5) { i in Text(labels[i]).font(.caption).foregroundStyle(i == settings.fontStep ? Theme.accent : .secondary); if i < 4 { Spacer() } } }
                }
                Toggle("iOS の文字サイズに合わせる", isOn: $settings.followSystemFont)
            }
            Section {
                Picker("言語", selection: $settings.language) {
                    Text("システムに合わせる").tag(AppLanguage.system)
                    Text(verbatim: "日本語").tag(AppLanguage.ja)
                    Text(verbatim: "English").tag(AppLanguage.en)
                }
            }
            Section("プレビュー") {
                MessageRow(channelId: "", m: Message42(id: "p", pubkey: "preview", author: "jack", picture: nil, createdAt: UInt64(Date().timeIntervalSince1970), content: L("文字の大きさはここで確かめられます"), segments: [.text(text: L("文字の大きさはここで確かめられます"))], replyTo: nil, replyPreview: nil, reactions: [], client: "nosnya", mine: false, zappable: false), showHeader: true, settings: settings)
            }
            Section {
                Picker("", selection: $settings.feedNewestFirst) {
                    Text("下が新しい（チャット式）").tag(false)
                    Text("上が新しい").tag(true)
                }.pickerStyle(.inline).labelsHidden()
            } header: {
                Text("タイムラインの並び")
            } footer: {
                Text("タイムラインと通知の並び順です。プロフィールの投稿は、いつも上が新しい順です。")
            }
            Section {
                Picker("", selection: $settings.chatBubbles) {
                    Text("タイムラインと同じ").tag(false)
                    Text("吹き出し").tag(true)
                }.pickerStyle(.inline).labelsHidden()
            } header: {
                Text("チャンネルの表示")
            } footer: {
                Text("「タイムラインと同じ」では、返信・リアクション・Zap のボタンが各メッセージに出ます。「吹き出し」では、長押しかスワイプで操作します。")
            }
            Section {
                Picker("", selection: $settings.tabReselect) {
                    Text("最新に戻る").tag(0)
                    Text("過去に遡る").tag(1)
                }
                .pickerStyle(.inline).labelsHidden()
                if settings.tabReselect == 1 {
                    Picker("1 回で遡る時間", selection: $settings.timeTravelMinutes) {
                        Text("15 分").tag(15); Text("1 時間").tag(60); Text("3 時間").tag(180)
                        Text("6 時間").tag(360); Text("12 時間").tag(720); Text("1 日").tag(1440)
                    }
                }
            } header: {
                Text("タイムラインのボタンをもう一度押したとき")
            } footer: {
                Text("タイムラインのアイコンを長押ししても切り替えられます。時計を押すたびに設定した時間ずつ遡り、再び長押しすると最新に戻ります。")
            }
            Section {
                Picker("", selection: $settings.chatComposer) {
                    Text("下の入力欄から（チャット式）").tag(true)
                    Text("＋ボタンで投稿画面を開く").tag(false)
                }.pickerStyle(.inline).labelsHidden()
            } header: {
                Text("タイムラインでの投稿のしかた")
            } footer: {
                Text("「＋ボタン」にすると、タイムラインの下の入力欄が消えて、右下の ＋ を押すと投稿画面が開きます。画面を広く使えます。チャンネルはいつも入力欄です。")
            }
            Section {
                Toggle("成人向けのチャンネルを表示する", isOn: $settings.showAdultChannels)
            } header: {
                Text("チャンネルの表示")
            } footer: {
                Text("成人向けは、キュレーターか 3 人以上の利用者が「成人向け」と付けたチャンネルです。")
            }
            Section("アプリアイコン") { AppIconPicker() }
            Section {
                DefaultReactionSetting()
            } header: {
                Text("リアクション")
            } footer: {
                Text("投稿の下の ♡ ボタンで送るリアクションです。ボタンは ♡ のままで、押すと送ったリアクションに変わります。😊 ボタンでは、毎回絵文字を選べます（カスタム絵文字も選べます）。")
            }
            Section {
                Toggle("リンクのプレビュー（OG 画像）を表示", isOn: $settings.linkPreviews)
                Toggle("タイムラインにリアクションを表示", isOn: $settings.feedReactions)
                Toggle("via（クライアント名）を表示", isOn: $settings.showVia)
                Toggle("自分の投稿に via nosnya を付ける", isOn: $settings.sendVia)
            } header: {
                Text("投稿の表示")
            } footer: {
                Text("リンクのプレビューは、そのページを開いてタイトルと画像を取得します。via は投稿の client タグ（NIP-89）です。")
            }
            Section("時刻の表示") {
                Picker("", selection: $settings.relativeTime) {
                    Text("絶対時刻（21:02:15）").tag(false)
                    Text("相対時刻（3分前）").tag(true)
                }.pickerStyle(.inline).labelsHidden()
                Toggle("秒まで表示", isOn: $settings.showSeconds)
                Toggle("24時間表記", isOn: $settings.use24h)
            }
        }
        .navigationTitle("表示")
        .navigationBarTitleDisplayMode(.inline)
    }
}

/// Shows phys_footprint (the number iOS uses for memory limits).
struct MemoryRow: View {
    @State private var mb = MemoryRow.footprintMB()
    let timer = Timer.publish(every: 2, on: .main, in: .common).autoconnect()
    var body: some View {
        LabeledContent("メモリ", value: String(format: "%.1f MB", mb))
            .monospacedDigit()
            .onReceive(timer) { _ in mb = Self.footprintMB() }
    }

    static func footprintMB() -> Double {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size)
        let kr = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count) }
        }
        return kr == KERN_SUCCESS ? Double(info.phys_footprint) / 1_048_576 : 0
    }
}

struct AppIconPicker: View {
    @State private var current = UIApplication.shared.alternateIconName
    private var icons: [(String?, String, String)] { [
        (nil, "AppIcon-f2-preview", L("ふきだしねこ")), ("AppIcon-f1", "AppIcon-f1-preview", L("ひげねこ")), ("AppIcon-f3", "AppIcon-f3-preview", L("電波ねこ")),
    ] }

    var body: some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 72), spacing: 14)], spacing: 14) {
            ForEach(icons, id: \.2) { icon in
                Button {
                    UIApplication.shared.setAlternateIconName(icon.0) { _ in current = UIApplication.shared.alternateIconName }
                } label: {
                    VStack(spacing: 6) {
                        Image(icon.1).resizable().frame(width: 60, height: 60)
                            .clipShape(RoundedRectangle(cornerRadius: 13))
                            .overlay(RoundedRectangle(cornerRadius: 13).stroke(current == icon.0 ? Theme.accent : .clear, lineWidth: 3))
                        Text(icon.2).font(.caption2).foregroundStyle(current == icon.0 ? Theme.accent : .secondary)
                    }
                }
                .buttonStyle(.plain)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 4)
    }
}
