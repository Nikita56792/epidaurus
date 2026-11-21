import SwiftUI
import UniformTypeIdentifiers

struct Sidebar: View {
    static let width: CGFloat = 320
    @ObservedObject var player: PlayerController
    let tab: SidebarTab

    var body: some View {
        VStack(spacing: 0) {
            SidebarTabs(player: player, tab: tab)
                .padding(.horizontal, 10)
                .padding(.top, 34)
                .padding(.bottom, 6)
            Divider().opacity(0.5)
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    switch tab {
                    case .video: VideoTab(player: player)
                    case .audio: AudioTab(player: player)
                    case .subtitles: SubtitleTab(player: player)
                    case .playlist: PlaylistTab(player: player)
                    }
                }
                .padding(14)
                .frame(width: Sidebar.width, alignment: .leading)
            }
            .scrollIndicators(.never)
        }
        .frame(width: Sidebar.width)
        .frame(maxHeight: .infinity)
        .clipped()
        .background(.regularMaterial)
        .environment(\.colorScheme, .dark)
        .transaction { $0.animation = nil }
        .onTapGesture {} // keep clicks from reaching the video
    }
}

/// Equal-width icon tabs that always fit the sidebar.
private struct SidebarTabs: View {
    @ObservedObject var player: PlayerController
    let tab: SidebarTab

    var body: some View {
        HStack(spacing: 2) {
            ForEach(SidebarTab.allCases) { t in
                Button { player.sidebar = t } label: {
                    VStack(spacing: 3) {
                        Image(systemName: t.symbol).font(.system(size: 13, weight: .medium))
                        Text(t.title).font(.system(size: 10, weight: .medium)).lineLimit(1).minimumScaleFactor(0.8)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
                    .foregroundStyle(t == tab ? Color.white : .white.opacity(0.6))
                    .background(t == tab ? Color.white.opacity(0.14) : .clear, in: RoundedRectangle(cornerRadius: 7))
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .frame(maxWidth: .infinity)
    }
}

struct SidebarSection<Content: View>: View {
    let title: String
    @ViewBuilder let content: Content
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title.uppercased())
                .font(.system(size: 10, weight: .semibold))
                .tracking(0.8)
                .foregroundStyle(.secondary)
            content
        }
    }
}

func fpsString(_ fps: Double) -> String {
    abs(fps - fps.rounded()) < 0.001 ? String(format: "%.0f", fps) : String(format: "%.3f", fps)
}

struct SwitchRow: View {
    let title: String
    @Binding var isOn: Bool
    var body: some View {
        HStack {
            Text(title).font(.system(size: 12))
            Spacer(minLength: 8)
            Toggle("", isOn: $isOn).labelsHidden().toggleStyle(.switch).controlSize(.mini)
        }
    }
}

struct InfoRow: View {
    let label: String
    let value: String
    var body: some View {
        HStack(alignment: .firstTextBaseline) {
            Text(label).foregroundStyle(.secondary).fixedSize()
            Spacer(minLength: 10)
            Text(value).multilineTextAlignment(.trailing).textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        }
        .font(.system(size: 12))
    }
}

struct TrackList: View {
    @ObservedObject var player: PlayerController
    let type: TrackType
    var allowOff = false

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            if allowOff {
                row(title: "Выкл", selected: !player.tracks.contains { $0.type == type && $0.selected }) {
                    player.disableSubtitles()
                }
            }
            ForEach(player.tracks.filter { $0.type == type }) { t in
                row(title: t.displayName, selected: t.selected) { player.select(t) }
            }
            if !allowOff, !player.tracks.contains(where: { $0.type == type }) {
                Text("Нет дорожек").font(.system(size: 12)).foregroundStyle(.secondary)
            }
        }
    }

    private func row(title: String, selected: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Image(systemName: "checkmark").opacity(selected ? 1 : 0).font(.system(size: 11, weight: .bold))
                Text(title).font(.system(size: 12)).lineLimit(2).multilineTextAlignment(.leading)
                Spacer(minLength: 0)
            }
            .padding(.vertical, 5)
            .padding(.horizontal, 8)
            .background(selected ? Color.white.opacity(0.1) : .clear, in: RoundedRectangle(cornerRadius: 6))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}

// MARK: - Video

private struct VideoTab: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        SidebarSection(title: "Дорожка") { TrackList(player: player, type: .video) }
        if let v = player.selectedVideo {
            SidebarSection(title: "Информация") {
                InfoRow(label: "Кодек", value: v.codecDesc)
                InfoRow(label: "Разрешение", value: "\(v.width)×\(v.height)")
                if v.fps > 0 { InfoRow(label: "Частота кадров", value: fpsString(v.fps) + " к/с") }
                InfoRow(label: "Глубина цвета", value: "\(v.bitDepth) бит")
                InfoRow(label: "Динамический диапазон", value: (player.hdr != .sdr ? player.hdr : v.hdr).label ?? "SDR")
                if v.doviProfile >= 0 { InfoRow(label: "Dolby Vision", value: "профиль \(v.doviProfile)") }
                if let hw = player.hardwareDecoding {
                    InfoRow(label: "Декодирование", value: hw ? "аппаратное (VideoToolbox)" : "программное")
                }
                if v.bitRate > 0 { InfoRow(label: "Битрейт", value: String(format: "%.1f Мбит/с", Double(v.bitRate) / 1e6)) }
            }
            SidebarSection(title: "Экран") {
                InfoRow(label: "Дисплей", value: player.window?.screen?.localizedName ?? "—")
                if !player.refreshDescription.isEmpty { InfoRow(label: "Частота", value: player.refreshDescription) }
                if let s = player.window?.screen, s.maximumPotentialExtendedDynamicRangeColorComponentValue > 1 {
                    InfoRow(label: "HDR (EDR)", value: String(format: "запас яркости ×%.1f", s.maximumPotentialExtendedDynamicRangeColorComponentValue))
                }
            }
            if v.doviProfile == 5 {
                Text("Dolby Vision профиль 5 не имеет совместимого базового слоя: цвета могут отображаться неверно.")
                    .font(.system(size: 11)).foregroundStyle(.orange)
            }
        }
        SidebarSection(title: "Соотношение сторон") {
            Picker("", selection: Binding(get: { player.aspectOverride ?? 0 }, set: { player.aspectOverride = $0 == 0 ? nil : $0 })) {
                Text("Авто").tag(0.0)
                Text("16:9").tag(16.0 / 9)
                Text("4:3").tag(4.0 / 3)
                Text("2.35:1").tag(2.35)
                Text("1.85:1").tag(1.85)
            }
            .labelsHidden()
        }
    }
}

// MARK: - Audio

private struct AudioTab: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        SidebarSection(title: "Дорожка") { TrackList(player: player, type: .audio) }

        SidebarSection(title: "Вывод") {
            InfoRow(label: "Устройство", value: player.device.name.isEmpty ? "—" : player.device.name)
            if !player.device.transportLabel.isEmpty { InfoRow(label: "Подключение", value: player.device.transportLabel) }
            Text("Профиль").font(.system(size: 12)).foregroundStyle(.secondary)
            Picker("Профиль", selection: Binding(
                get: { player.profileIsAutomatic ? "auto" : player.profile.id },
                set: { player.chooseProfile($0 == "auto" ? nil : $0) })) {
                Text("Авто (\(Profiles.automatic(for: player.device).name))").tag("auto")
                Divider()
                ForEach(Profiles.all) { Text($0.name).tag($0.id) }
            }
            .labelsHidden()
            .frame(maxWidth: .infinity)
            .font(.system(size: 12))
            Text(player.profile.detail).font(.system(size: 11)).foregroundStyle(.secondary)
        }

        SidebarSection(title: "Пространственный звук") {
            SwitchRow(title: "HRTF / пространство", isOn: Binding(get: { player.spatial }, set: { player.setSpatial($0) }))
                .disabled(player.profile.kind == .speakers)
            SwitchRow(title: "Atmos: рендер объектов", isOn: Binding(get: { player.atmosObjects }, set: { player.setAtmosObjects($0) }))
            if !player.profile.eq.isEmpty {
                SwitchRow(title: "Коррекция АЧХ наушников", isOn: Binding(get: { player.headphoneEQ }, set: { player.setHeadphoneEQ($0) }))
            }
            if player.profile.kind == .headphones {
                HStack {
                    Text("Бас").font(.system(size: 12))
                    Slider(value: Binding(get: { player.bass }, set: { player.setBass($0) }), in: -6...10, step: 1)
                        .controlSize(.small)
                    Text(String(format: "%+.0f дБ", player.bass)).font(.system(size: 11).monospacedDigit())
                        .frame(width: 42, alignment: .trailing)
                }
                if !player.profile.eq.isEmpty, player.headphoneEQ {
                    Text("0 — нейтральный эталон Harman, +8…+10 — фирменный бас Sony без коррекции")
                        .font(.system(size: 10)).foregroundStyle(.secondary)
                }
            }
            HStack {
                Text("Комната").font(.system(size: 12))
                Slider(value: Binding(get: { player.room }, set: { player.setRoom($0) }), in: 0...0.6)
                    .controlSize(.small)
            }
            .disabled(!player.spatial || player.profile.kind == .speakers)
            SwitchRow(title: "Ночной режим (сжатие динамики)", isOn: Binding(get: { player.nightMode }, set: { player.setNightMode($0) }))
        }

        SidebarSection(title: "Стерео → 3D пространство") {
            StereoUpmixSection(player: player, models: player.spatialModels)
        }

        if (player.selectedAudio?.atmos == 1 && player.atmosObjects) || player.isStereoUpmixActive {
            SidebarSection(title: player.selectedAudio?.atmos == 1 ? "Dolby Atmos" : "3D-сцена (объекты)") {
                AtmosView(player: player)
                    .frame(height: 200)
                HStack(spacing: 12) {
                    Label("уровень ушей", systemImage: "circle.fill").foregroundStyle(Color(hue: 0.58, saturation: 0.75, brightness: 1))
                    Label("над головой", systemImage: "circle.circle").foregroundStyle(Color(hue: 0.08, saturation: 0.75, brightness: 1))
                }
                .font(.system(size: 10))
                .labelStyle(.titleAndIcon)
                .frame(maxWidth: .infinity)
            }
        } else if let a = player.selectedAudio, a.atmos == 2 {
            SidebarSection(title: "Dolby Atmos") {
                Text("E-AC-3 JOC: объекты Atmos в этом формате закрыты, воспроизводится канальная основа \(a.layout) через HRTF.")
                    .font(.system(size: 11)).foregroundStyle(.secondary)
            }
        }

        SidebarSection(title: "Синхронизация") {
            HStack {
                Text("Задержка звука").font(.system(size: 12))
                Spacer()
                Stepper(String(format: "%+.0f мс", player.audioDelay * 1000),
                        value: Binding(get: { player.audioDelay }, set: { player.setAudioDelay($0) }),
                        in: -1...1, step: 0.02)
                    .font(.system(size: 12).monospacedDigit())
            }
        }

        if let f = player.audioFormat {
            SidebarSection(title: "Формат") {
                InfoRow(label: "Декодер", value: f.decoder)
                InfoRow(label: "Каналы", value: f.layout)
                InfoRow(label: "Частота", value: String(format: "%g кГц", f.sampleRate / 1000))
                InfoRow(label: "Рендер", value: player.renderDescription)
            }
        }
    }
}

private struct StereoUpmixSection: View {
    @ObservedObject var player: PlayerController
    @ObservedObject var models: SpatialModelManager

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Picker("Режим", selection: Binding(get: { player.upmixMode }, set: { player.setUpmixMode($0) })) {
                ForEach(StereoUpmixMode.allCases) { m in
                    Text(m.title).tag(m)
                }
            }
            .labelsHidden()
            .frame(maxWidth: .infinity)
            .font(.system(size: 12))

            Text(player.upmixMode.detail)
                .font(.system(size: 10.5))
                .foregroundStyle(.secondary)

            if player.upmixMode != .off {
                HStack {
                    Text("Погружение").font(.system(size: 12))
                    Slider(value: Binding(get: { player.upmixWidth }, set: { player.setUpmixWidth($0) }), in: 0...1)
                        .controlSize(.small)
                    Text("\(Int((player.upmixWidth * 100).rounded()))%")
                        .font(.system(size: 11).monospacedDigit())
                        .frame(width: 36, alignment: .trailing)
                }
            }

            if player.upmixMode.isAI {
                if !models.runtimeSupported {
                    Text("Сборка без ONNX Runtime: используется лёгкий 3D DSP. Установите onnxruntime (brew install onnxruntime) и пересоберите приложение.")
                        .font(.system(size: 10.5))
                        .foregroundStyle(.orange)
                } else if models.isDownloaded {
                    HStack(spacing: 6) {
                        Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).font(.system(size: 11))
                        Text("HTDemucs 6-stem AI готова").font(.system(size: 11)).foregroundStyle(.secondary)
                        Spacer()
                        Button("Удалить") { models.deleteModel() }
                            .controlSize(.mini)
                            .buttonStyle(.borderless)
                            .foregroundStyle(.secondary)
                    }
                } else if models.isDownloading {
                    VStack(alignment: .leading, spacing: 4) {
                        ProgressView(value: models.progress).controlSize(.small).tint(.accentColor)
                        HStack {
                            Text("Загрузка AI-модели: \(formatBytes(models.downloadedBytes)) / \(formatBytes(models.totalBytes))")
                                .font(.system(size: 10).monospacedDigit())
                                .foregroundStyle(.secondary)
                            Spacer()
                            Button("Отмена") { models.cancelDownload() }.controlSize(.mini)
                        }
                    }
                } else {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Для AI-режима нужна модель HTDemucs 6-stem (136 МБ, MIT). Пока модель не скачана, работает 3D DSP.")
                            .font(.system(size: 10.5))
                            .foregroundStyle(.secondary)
                        Button("Скачать AI-модель (136 МБ)") { models.startDownload() }
                            .controlSize(.small)
                    }
                }
                if let err = models.error {
                    Text("Ошибка загрузки: \(err)").font(.system(size: 10.5)).foregroundStyle(.red)
                }
            }
        }
    }
}

// MARK: - Subtitles

private struct SubtitleTab: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        SidebarSection(title: "Дорожка") {
            TrackList(player: player, type: .subtitle, allowOff: true)
            Button("Загрузить файл субтитров…") {
                let p = NSOpenPanel()
                p.allowedContentTypes = PlayerController.subtitleExtensions.compactMap { UTType(filenameExtension: $0) }
                p.allowsOtherFileTypes = true
                if p.runModal() == .OK, let u = p.url { player.addSubtitle(u) }
            }
            .controlSize(.small)
        }
        SidebarSection(title: "Вид") {
            HStack {
                Text("Размер").font(.system(size: 12))
                Slider(value: $player.subScale, in: 0.5...2).controlSize(.small)
            }
            HStack {
                Text("Задержка").font(.system(size: 12))
                Spacer()
                Stepper(String(format: "%+.1f с", player.subDelay),
                        value: Binding(get: { player.subDelay }, set: { player.setSubDelay($0) }), in: -60...60, step: 0.1)
                    .font(.system(size: 12).monospacedDigit())
            }
        }
    }
}

// MARK: - Playlist

private struct PlaylistTab: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        if let t = player.torrent {
            TorrentSection(player: player, torrent: t)
        }
        if !player.chapters.isEmpty {
            SidebarSection(title: "Главы") {
                ForEach(player.chapters) { c in
                    let current = player.currentChapter?.id == c.id
                    Button { player.seek(to: c.start) } label: {
                        HStack {
                            Text(c.title.isEmpty ? "Глава \(c.id + 1)" : c.title).lineLimit(1)
                            Spacer()
                            Text(formatTime(c.start)).foregroundStyle(.secondary).monospacedDigit()
                        }
                        .font(.system(size: 12, weight: current ? .semibold : .regular))
                        .padding(.vertical, 4).padding(.horizontal, 8)
                        .background(current ? Color.white.opacity(0.1) : .clear, in: RoundedRectangle(cornerRadius: 6))
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        SidebarSection(title: "Плейлист") {
            ForEach(Array(player.playlist.enumerated()), id: \.offset) { i, u in
                let current = i == player.playlistIndex
                Button { player.playPlaylistItem(i) } label: {
                    HStack(spacing: 8) {
                        Image(systemName: current ? "play.fill" : "film").font(.system(size: 10)).frame(width: 14)
                            .foregroundStyle(current ? Color.accentColor : .secondary)
                        // torrents often carry the same film in several containers
                        Text(u.scheme == "torrent" ? u.lastPathComponent : u.deletingPathExtension().lastPathComponent).lineLimit(2)
                        Spacer(minLength: 0)
                    }
                    .font(.system(size: 12, weight: current ? .semibold : .regular))
                    .padding(.vertical, 5).padding(.horizontal, 8)
                    .background(current ? Color.white.opacity(0.1) : .clear, in: RoundedRectangle(cornerRadius: 6))
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
    }
}
