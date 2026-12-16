import AppKit
import SwiftUI

/// Centre overlay while a torrent is being resolved, a file is chosen, or
/// playback waits for pieces.
struct TorrentOverlay: View {
    @ObservedObject var player: PlayerController
    @ObservedObject var torrent: TorrentSession

    var body: some View {
        if player.torrentNeedsPick {
            TorrentFilePicker(player: player, torrent: torrent)
        } else if let plan = player.noStopsPlan {
            NoStopsCard(player: player, torrent: torrent, plan: plan)
        } else {
            let st = torrent.stats
            VStack(spacing: 10) {
                ProgressView().controlSize(.regular).tint(.white)
                Text(headline).font(.system(size: 13, weight: .semibold))
                Text(detail(st)).font(.system(size: 11).monospacedDigit()).foregroundStyle(.white.opacity(0.7))
                if !player.hasMedia {
                    Button("Отмена") { player.window?.performClose(nil) }
                        .controlSize(.small)
                        .padding(.top, 2)
                }
            }
            .foregroundStyle(.white)
            .padding(.horizontal, 22)
            .padding(.vertical, 16)
            .frame(minWidth: 240)
            .glassPanel(cornerRadius: 16)
        }
    }

    private var headline: String {
        switch torrent.stats.state {
        case .resolving: "Получение данных торрента…"
        case .checking: "Проверка загруженного…"
        case .ready: player.hasMedia ? "Буферизация" : "Загрузка начала фильма…"
        case .failed: "Ошибка торрента"
        }
    }

    private func detail(_ st: TorrentStats) -> String {
        var parts: [String] = []
        if st.state == .ready || st.downSpeed > 0 {
            parts.append("↓ \(formatSpeed(st.downSpeed))")
        }
        parts.append(st.peers > 0 || st.peersSeen > 0 ? "пиры \(st.peers) из \(st.peersSeen)" : "поиск пиров")
        if st.total > 0, st.state == .ready {
            parts.append(String(format: "%.0f%%", st.progress * 100))
        }
        return parts.joined(separator: " · ")
    }
}

/// Waiting once so the rest of the film plays without stopping.
struct NoStopsCard: View {
    @ObservedObject var player: PlayerController
    @ObservedObject var torrent: TorrentSession
    let plan: PlayerController.NoStopsPlan

    var body: some View {
        VStack(spacing: 10) {
            Text("Подготовка к просмотру без остановок").font(.system(size: 13, weight: .semibold))
            if plan.estimating {
                ProgressView().controlSize(.small).tint(.white)
                Text("Измеряю скорость загрузки…").font(.system(size: 11)).foregroundStyle(.white.opacity(0.7))
            } else {
                Text("Фильм пойдёт без пауз \(waitText)").font(.system(size: 12)).foregroundStyle(.white.opacity(0.9))
                ProgressView(value: plan.progress).tint(.accentColor).frame(width: 260)
            }
            Text("В среднем \(formatSpeed(plan.speed)) · фильму нужно \(formatSpeed(plan.need))")
                .font(.system(size: 11).monospacedDigit()).foregroundStyle(.white.opacity(0.6))
            HStack(spacing: 8) {
                Button("Смотреть сейчас") { player.watchNow() }
                if let lighter = player.lighterVersions.first {
                    Button("Версия полегче: \(formatBytes(lighter.size))") { player.switchVersion(lighter) }
                        .help(lighter.name)
                }
            }
            .controlSize(.small)
            .padding(.top, 2)
        }
        .foregroundStyle(.white)
        .padding(.horizontal, 22)
        .padding(.vertical, 16)
        .frame(minWidth: 300)
        .glassPanel(cornerRadius: 16)
    }

    private var waitText: String {
        let w = plan.waitSeconds
        if !w.isFinite || w > 3 * 3600 { return "не скоро: скорости почти нет" }
        if w < 60 { return "примерно через \(max(1, Int(w.rounded()))) с" }
        if w < 3600 { return "примерно через \(Int((w / 60).rounded())) мин" }
        return String(format: "примерно через %.1f ч", w / 3600)
    }
}

/// Choose which file of a multi-file torrent to play.
struct TorrentFilePicker: View {
    @ObservedObject var player: PlayerController
    @ObservedObject var torrent: TorrentSession

    var body: some View {
        let files = torrent.mediaFiles
        let largest = files.max { $0.size < $1.size }?.index
        VStack(alignment: .leading, spacing: 10) {
            Text(torrent.stats.name).font(.system(size: 14, weight: .semibold)).lineLimit(2)
            Text("Выберите файл: он начнёт играть, пока скачивается").font(.system(size: 11)).foregroundStyle(.white.opacity(0.6))
            ScrollView {
                VStack(spacing: 2) {
                    ForEach(Array(files.enumerated()), id: \.element.id) { i, f in
                        TorrentFileRow(file: f, highlighted: f.index == largest) { player.playPlaylistItem(i) }
                    }
                }
            }
            .frame(height: min(CGFloat(files.count) * 46, 300))
            HStack {
                Spacer()
                Button("Отмена") { player.window?.performClose(nil) }.controlSize(.small)
            }
        }
        .foregroundStyle(.white)
        .padding(18)
        .frame(width: 480)
        .glassPanel(cornerRadius: 16)
    }
}

private struct TorrentFileRow: View {
    let file: TorrentFile
    let highlighted: Bool
    let action: () -> Void
    @State private var hover = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 10) {
                Image(systemName: "play.fill").font(.system(size: 10)).frame(width: 14)
                    .foregroundStyle(hover || highlighted ? Color.accentColor : .white.opacity(0.4))
                VStack(alignment: .leading, spacing: 1) {
                    Text(file.name).font(.system(size: 12, weight: highlighted ? .semibold : .regular)).lineLimit(1)
                        .truncationMode(.middle)
                    let dir = (file.path as NSString).deletingLastPathComponent
                    if !dir.isEmpty {
                        Text(dir).font(.system(size: 10)).foregroundStyle(.white.opacity(0.5)).lineLimit(1).truncationMode(.middle)
                    }
                }
                Spacer(minLength: 8)
                Text(formatBytes(file.size)).font(.system(size: 11).monospacedDigit()).foregroundStyle(.white.opacity(0.6))
            }
            .padding(.vertical, 6)
            .padding(.horizontal, 8)
            .background(hover ? Color.white.opacity(0.1) : .clear, in: RoundedRectangle(cornerRadius: 6))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hover = $0 }
    }
}

/// Downloaded parts of the playing file, drawn under the seek bar progress
/// (byte position mapped linearly to time).
struct TorrentMapView: View {
    @ObservedObject var torrent: TorrentSession
    let height: CGFloat

    var body: some View {
        Canvas { ctx, size in
            let map = torrent.fileMap
            guard !map.isEmpty else { return }
            let w = size.width / CGFloat(map.count)
            var i = 0
            // merge runs of complete buckets into one rect, partial ones dimmer
            while i < map.count {
                let v = map[i]
                guard v > 0 else { i += 1; continue }
                var j = i + 1
                while j < map.count, (v >= 1) == (map[j] >= 1), map[j] > 0 { j += 1 }
                let alpha = v >= 1 ? 0.42 : 0.12 + 0.25 * v
                let r = CGRect(x: CGFloat(i) * w, y: (size.height - height) / 2, width: CGFloat(j - i) * w, height: height)
                ctx.fill(Path(roundedRect: r, cornerRadius: height / 2), with: .color(.white.opacity(alpha)))
                i = j
            }
        }
        .allowsHitTesting(false)
    }
}

/// Small "↓ 3.4 МБ/с · 42%" pill in the top bar while playing a torrent.
struct TorrentPill: View {
    @ObservedObject var torrent: TorrentSession

    var body: some View {
        let st = torrent.stats
        let text = st.complete ? "Загружено" : "↓ \(formatSpeed(st.downSpeed)) · \(String(format: "%.0f%%", st.progress * 100))"
        Text(text)
            .font(.system(size: 10, weight: .semibold).monospacedDigit())
            .foregroundStyle(.white.opacity(0.85))
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(.white.opacity(0.12), in: RoundedRectangle(cornerRadius: 4))
            .fixedSize()
    }
}

/// Sidebar section with swarm stats and download options.
struct TorrentSection: View {
    @ObservedObject var player: PlayerController
    @ObservedObject var torrent: TorrentSession
    @AppStorage("torrentDeleteOnClose") private var deleteOnClose = false

    var body: some View {
        let st = torrent.stats
        SidebarSection(title: "Торрент") {
            Text(st.name).font(.system(size: 12, weight: .medium)).lineLimit(2)
            ProgressView(value: min(max(st.progress, 0), 1)).controlSize(.small).tint(.accentColor)
            InfoRow(label: "Загружено", value: "\(formatBytes(st.downloaded)) из \(formatBytes(st.total))")
            InfoRow(label: "Скорость", value: "↓ \(formatSpeed(st.downSpeed))  ↑ \(formatSpeed(st.upSpeed))")
            InfoRow(label: "Пиры", value: "\(st.peers) из \(st.peersSeen)")
            if st.webseeds > 0 {
                InfoRow(label: "Веб-сиды", value: st.webseedsActive > 0 ? "\(st.webseeds), качает \(st.webseedsActive)" : "\(st.webseeds), ждут")
            }
            SwitchRow(title: "Без остановок", isOn: $player.noStops)
            SwitchRow(title: "Удалить загрузку после закрытия", isOn: $deleteOnClose)
            HStack {
                Button("Показать в Finder") { reveal(st) }.controlSize(.small)
                if player.playlist.count > 1 {
                    Button("Другой файл…") { player.pickTorrentFile() }.controlSize(.small)
                }
            }
        }
    }

    private func reveal(_ st: TorrentStats) {
        guard !st.folder.isEmpty else { return }
        let folder = URL(fileURLWithPath: st.folder)
        if let u = player.url, let f = torrent.file(for: u) {
            let file = folder.appendingPathComponent(f.path)
            if FileManager.default.fileExists(atPath: file.path) {
                NSWorkspace.shared.activateFileViewerSelecting([file])
                return
            }
        }
        NSWorkspace.shared.open(folder)
    }
}
