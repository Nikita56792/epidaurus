import SwiftUI
import UniformTypeIdentifiers

struct WelcomeView: View {
    let open: () -> Void
    let openURL: () -> Void
    let openTorrent: () -> Void
    let openMedia: ([URL]) -> Void
    @State private var recents = NSDocumentController.shared.recentDocumentURLs
    @State private var dropTarget = false

    var body: some View {
        HStack(spacing: 0) {
            VStack(spacing: 14) {
                Spacer()
                AppLogo(size: 128)
                Text("Epidaurus").font(.system(size: 26, weight: .semibold))
                Text("Версия \(Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "")")
                    .font(.system(size: 11)).foregroundStyle(.secondary)
                Spacer()
                VStack(spacing: 8) {
                    Button(action: open) { Label("Открыть файл…", systemImage: "folder").frame(maxWidth: .infinity) }
                        .keyboardShortcut("o")
                    Button(action: openURL) { Label("Открыть URL…", systemImage: "link").frame(maxWidth: .infinity) }
                    Button(action: openTorrent) { Label("Открыть торрент…", systemImage: "arrow.down.circle").frame(maxWidth: .infinity) }
                }
                .controlSize(.large)
                .frame(width: 200)
                Text("или перетащите файл в это окно").font(.system(size: 11)).foregroundStyle(.secondary)
                Spacer().frame(height: 24)
            }
            .frame(width: 300)
            Divider()
            VStack(alignment: .leading, spacing: 6) {
                Text("Недавние").font(.system(size: 12, weight: .semibold)).foregroundStyle(.secondary)
                    .padding(.horizontal, 10).padding(.top, 28)
                if recents.isEmpty {
                    Spacer()
                    Text("Пока пусто").foregroundStyle(.tertiary).frame(maxWidth: .infinity)
                    Spacer()
                } else {
                    ScrollView {
                        VStack(spacing: 1) {
                            ForEach(recents, id: \.self) { u in
                                RecentRow(url: u) { openMedia([u]) }
                            }
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .padding(.horizontal, 8)
        }
        .frame(width: 680, height: 400)
        .overlay {
            if dropTarget {
                RoundedRectangle(cornerRadius: 12).strokeBorder(Color.accentColor, lineWidth: 3).padding(4)
            }
        }
        .onDrop(of: [.fileURL, .url, .plainText], isTargeted: $dropTarget) { providers in
            loadDroppedURLs(providers) { openMedia($0) }
        }
        .onAppear { recents = NSDocumentController.shared.recentDocumentURLs }
    }
}

private struct RecentRow: View {
    let url: URL
    let action: () -> Void
    @State private var hover = false
    var body: some View {
        Button(action: action) {
            HStack(spacing: 10) {
                if url.isFileURL {
                    Image(nsImage: NSWorkspace.shared.icon(forFile: url.path)).resizable().frame(width: 28, height: 28)
                } else {
                    Image(systemName: "globe").font(.system(size: 18)).frame(width: 28, height: 28).foregroundStyle(.secondary)
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text(url.isFileURL ? url.deletingPathExtension().lastPathComponent : (url.host ?? url.absoluteString))
                        .font(.system(size: 13)).lineLimit(1)
                    Text(url.isFileURL
                         ? url.deletingLastPathComponent().path.replacingOccurrences(of: NSHomeDirectory(), with: "~")
                         : url.absoluteString)
                        .font(.system(size: 10)).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 10).padding(.vertical, 6)
            .background(hover ? Color.primary.opacity(0.08) : .clear, in: RoundedRectangle(cornerRadius: 6))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hover = $0 }
    }
}

/// File URLs, URLs and pasted magnet/http text from a drop.
func loadDroppedURLs(_ providers: [NSItemProvider], _ open: @escaping ([URL]) -> Void) -> Bool {
    guard !providers.isEmpty else { return false }
    let group = DispatchGroup()
    let lock = NSLock()
    var collected: [(Int, URL)] = []
    for (idx, p) in providers.enumerated() {
        if p.canLoadObject(ofClass: URL.self) {
            group.enter()
            _ = p.loadObject(ofClass: URL.self) { u, _ in
                if let u {
                    lock.lock()
                    collected.append((idx, u))
                    lock.unlock()
                }
                group.leave()
            }
        } else if p.canLoadObject(ofClass: String.self) {
            group.enter()
            _ = p.loadObject(ofClass: String.self) { s, _ in
                let t = (s ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                if let u = URL(string: t), u.scheme != nil {
                    lock.lock()
                    collected.append((idx, u))
                    lock.unlock()
                }
                group.leave()
            }
        }
    }
    group.notify(queue: .main) {
        let urls = collected.sorted { $0.0 < $1.0 }.map(\.1)
        if !urls.isEmpty { open(urls) }
    }
    return true
}

struct SettingsView: View {
    @AppStorage("resumePlayback") private var resume = true
    @AppStorage("autoAdvance") private var autoAdvance = true
    @AppStorage("resizeWindow") private var resizeWindow = true
    @AppStorage("audioLanguages") private var alang = "rus,ru,eng,en"
    @AppStorage("subtitleLanguages") private var slang = "rus,ru,eng,en"
    @AppStorage("hwdec") private var hwdec = true
    @AppStorage("autoLoadSubtitles") private var autoSubs = true
    @AppStorage("torrentDeleteOnClose") private var torrentDelete = false
    @AppStorage("torrentNoStops") private var torrentNoStops = true
    @State private var torrentFolder = Prefs.torrentFolder

    var body: some View {
        TabView {
            Form {
                Toggle("Продолжать просмотр с места остановки", isOn: $resume)
                Toggle("Автоматически воспроизводить следующий файл папки", isOn: $autoAdvance)
                Toggle("Подстраивать окно под размер видео", isOn: $resizeWindow)
            }
            .tabItem { Label("Основные", systemImage: "gearshape") }
            Form {
                TextField("Языки аудио (по приоритету)", text: $alang)
                TextField("Языки субтитров", text: $slang)
                Toggle("Подгружать субтитры рядом с видео (.srt, .ass…)", isOn: $autoSubs)
                Text("Коды ISO 639 через запятую, например: rus,eng. Применяется к новым файлам.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            .tabItem { Label("Языки", systemImage: "character.bubble") }
            Form {
                Toggle("Аппаратное декодирование (VideoToolbox)", isOn: $hwdec)
                Text("H.264, HEVC (включая 10 бит и HDR), AV1, VP9 и ProRes декодируются чипом Apple. Остальное — многопоточным программным декодером FFmpeg.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            .tabItem { Label("Видео", systemImage: "film") }
            Form {
                LabeledContent("Папка загрузок") {
                    HStack {
                        Text(torrentFolder.path.replacingOccurrences(of: NSHomeDirectory(), with: "~"))
                            .lineLimit(1).truncationMode(.middle).foregroundStyle(.secondary)
                        Button("Изменить…") { chooseTorrentFolder() }
                    }
                }
                Toggle("Удалять загруженное после закрытия торрента", isOn: $torrentDelete)
                Toggle("Без остановок на медленной раздаче", isOn: $torrentNoStops)
                Text("Фильм начинает играть сразу: всё впереди текущей позиции качается по порядку, ближайшее — первым. Если скорость ниже битрейта, плеер один раз подождёт столько, чтобы досмотреть без пауз. Новая папка применяется после перезапуска.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            .tabItem { Label("Торренты", systemImage: "arrow.down.circle") }
        }
        .formStyle(.grouped)
        .frame(width: 520, height: 300)
    }
}

extension SettingsView {
    fileprivate func chooseTorrentFolder() {
        let p = NSOpenPanel()
        p.canChooseDirectories = true
        p.canChooseFiles = false
        p.canCreateDirectories = true
        p.directoryURL = torrentFolder
        if p.runModal() == .OK, let u = p.url {
            Prefs.torrentFolder = u
            torrentFolder = u
        }
    }
}
