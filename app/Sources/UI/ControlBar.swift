import SwiftUI

/// IINA-style floating controller. Three densities so nothing spills out of
/// the panel in small windows; the transport buttons always stay centred.
struct ControlBar: View {
    @ObservedObject var player: PlayerController
    let width: CGFloat

    private enum Density { case full, medium, compact }

    var body: some View {
        let barWidth = min(max(width * 0.62, 520), 720, max(width - 16, 180))
        let inner = barWidth - 32
        // Widths each density needs: 2 × widest side group + transport + gaps.
        let density: Density = inner >= 552 ? .full : inner >= 480 ? .medium : .compact
        VStack(spacing: 6) {
            ZStack {
                HStack(spacing: 0) {
                    VolumeControl(player: player, sliderWidth: density == .full ? 84 : density == .medium ? 60 : (inner >= 290 ? 44 : 0))
                    Spacer(minLength: 8)
                    if density == .compact {
                        HStack(spacing: 8) {
                            pipButton
                            SidebarMenu(player: player)
                        }
                    } else {
                        HStack(spacing: density == .full ? 13 : 6) {
                            pipButton
                            SidebarButton(player: player, tab: .video, symbol: "film", help: "Видео")
                            SidebarButton(player: player, tab: .audio, symbol: "airpodsmax", help: "Звук и наушники")
                            SidebarButton(player: player, tab: .subtitles, symbol: "captions.bubble", help: "Субтитры")
                            SidebarButton(player: player, tab: .playlist, symbol: "list.bullet", help: "Плейлист и главы")
                        }
                    }
                }
                HStack(spacing: density == .full ? 18 : 14) {
                    IconButton(symbol: "backward.end.fill", size: 13, help: "Предыдущий") { player.previous() }
                        .opacity(player.playlist.count > 1 ? 1 : 0.35)
                    if density != .compact {
                        IconButton(symbol: "gobackward.10", size: 16, help: "Назад 10 с") { player.seek(by: -10) }
                    }
                    IconButton(symbol: player.isPlaying ? "pause.fill" : "play.fill", size: 24, help: "Пауза / воспроизведение (пробел)") {
                        player.togglePlay()
                    }
                    .frame(width: 30)
                    if density != .compact {
                        IconButton(symbol: "goforward.10", size: 16, help: "Вперёд 10 с") { player.seek(by: 10) }
                    }
                    IconButton(symbol: "forward.end.fill", size: 13, help: "Следующий") { player.next() }
                        .opacity(player.playlistIndex + 1 < player.playlist.count ? 1 : 0.35)
                }
            }
            HStack(spacing: 10) {
                Text(formatTime(player.position))
                    .frame(minWidth: 52, alignment: .leading)
                SeekBar(player: player)
                Button {
                    player.showRemaining.toggle()
                } label: {
                    Text(player.showRemaining ? "−" + formatTime(max(0, player.duration - player.position)) : formatTime(player.duration))
                        .frame(minWidth: 52, alignment: .trailing)
                }
                .buttonStyle(.plain)
                .help("Показать оставшееся время")
            }
            .font(.system(size: 11, weight: .medium).monospacedDigit())
            .foregroundStyle(.white.opacity(0.85))
        }
        .padding(.horizontal, 16)
        .padding(.top, 10)
        .padding(.bottom, 9)
        .frame(width: barWidth)
        .glassPanel(cornerRadius: 14)
        .shadow(color: .black.opacity(0.25), radius: 16, y: 4)
        .onHover { inside in
            player.isHoveringControls = inside
        }
    }

    private var pipButton: some View {
        IconButton(symbol: player.pipActive ? "pip.exit" : "pip.enter", size: 13, active: player.pipActive,
                   help: "Картинка в картинке (⌃⌘P)") { player.togglePictureInPicture() }
            .opacity(player.pipPossible || player.pipActive ? 1 : 0.35)
    }
}

/// Sidebar tabs folded into one button for narrow windows.
private struct SidebarMenu: View {
    @ObservedObject var player: PlayerController
    var body: some View {
        Menu {
            ForEach(SidebarTab.allCases) { tab in
                Button {
                    player.sidebar = player.sidebar == tab ? nil : tab
                } label: {
                    Label(tab.title, systemImage: tab.symbol)
                }
            }
        } label: {
            Image(systemName: "sidebar.right")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(player.sidebar != nil ? Color.accentColor : .white.opacity(0.85))
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .help("Видео, звук, субтитры, плейлист")
    }
}

struct IconButton: View {
    let symbol: String
    var size: CGFloat = 15
    var active = false
    var help = ""
    let action: () -> Void
    @State private var hover = false

    var body: some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: size, weight: .semibold))
                .frame(width: size + 10, height: size + 10)
                .contentShape(Rectangle())
                .foregroundStyle(active ? Color.accentColor : .white.opacity(hover ? 1 : 0.85))
        }
        .buttonStyle(.plain)
        .onHover { hover = $0 }
        .help(help)
        .accessibilityLabel(help.isEmpty ? symbol : help)
    }
}

private struct SidebarButton: View {
    @ObservedObject var player: PlayerController
    let tab: SidebarTab
    let symbol: String
    let help: String
    var body: some View {
        IconButton(symbol: symbol, size: 13, active: player.sidebar == tab, help: help) {
            player.sidebar = player.sidebar == tab ? nil : tab
        }
    }
}

private struct VolumeControl: View {
    @ObservedObject var player: PlayerController
    var sliderWidth: CGFloat = 84
    var body: some View {
        HStack(spacing: 6) {
            IconButton(symbol: symbol, size: 12, help: "Без звука (M)") { player.toggleMute() }
            if sliderWidth > 0 {
                Slider(value: Binding(get: { player.muted ? 0 : player.volume }, set: { player.setVolume($0) }), in: 0...1) { editing in
                    player.isDraggingVolume = editing
                }
                .controlSize(.mini)
                .tint(.white)
                .frame(width: sliderWidth)
            }
        }
    }

    private var symbol: String {
        if player.muted || player.volume == 0 { return "speaker.slash.fill" }
        return player.volume < 0.34 ? "speaker.wave.1.fill" : player.volume < 0.67 ? "speaker.wave.2.fill" : "speaker.wave.3.fill"
    }
}

struct SeekBar: View {
    @ObservedObject var player: PlayerController
    @State private var hoverX: CGFloat?
    @State private var dragValue: Double?

    var body: some View {
        GeometryReader { geo in
            let w = geo.size.width
            let hasDur = player.duration > 0.01
            let dur = max(player.duration, 0.001)
            let value = dragValue ?? player.position
            let frac = hasDur ? CGFloat(min(max(value / dur, 0), 1)) : 0
            let active = hasDur && (hoverX != nil || dragValue != nil)
            ZStack(alignment: .leading) {
                Capsule().fill(.white.opacity(0.22)).frame(height: active ? 5 : 3)
                if let t = player.torrent {
                    TorrentMapView(torrent: t, height: active ? 5 : 3)
                }
                Capsule().fill(.white.opacity(0.95)).frame(width: max(3, w * frac), height: active ? 5 : 3)
                ForEach(player.chapters.dropFirst()) { c in
                    Rectangle().fill(.black.opacity(0.55))
                        .frame(width: 1.5, height: active ? 5 : 3)
                        .offset(x: w * CGFloat(c.start / dur))
                }
                Circle().fill(.white)
                    .frame(width: active ? 11 : 0, height: active ? 11 : 0)
                    .offset(x: w * frac - (active ? 5.5 : 0))
                    .shadow(color: .black.opacity(0.4), radius: 2)
                if w > 0, let x = hoverX ?? dragValue.map({ CGFloat($0 / dur) * w }) {
                    let t = Double(x / w) * dur
                    let chapter = player.chapters.last { $0.start <= t }?.title
                    VStack(spacing: 1) {
                        if let chapter, !chapter.isEmpty {
                            Text(chapter).font(.system(size: 10)).lineLimit(1)
                        }
                        Text(formatTime(t)).font(.system(size: 11, weight: .semibold).monospacedDigit())
                    }
                    .foregroundStyle(.white)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 3)
                    .background(.black.opacity(0.75), in: RoundedRectangle(cornerRadius: 5))
                    .fixedSize()
                    .position(x: min(max(x, min(40, w / 2)), max(w / 2, w - 40)), y: -16)
                }
            }
            .frame(height: geo.size.height)
            .contentShape(Rectangle())
            .onContinuousHover { phase in
                switch phase {
                case .active(let p): hoverX = min(max(p.x, 0), w)
                case .ended: hoverX = nil
                }
            }
            .gesture(DragGesture(minimumDistance: 0)
                .onChanged { g in
                    guard w > 0 else { return }
                    player.isScrubbing = true
                    let t = Double(min(max(g.location.x / w, 0), 1)) * dur
                    dragValue = t
                    player.position = t
                    player.revealControls()
                }
                .onEnded { _ in
                    if let t = dragValue { player.seek(to: t, exact: true) }
                    dragValue = nil
                    player.isScrubbing = false
                    player.scheduleHide()
                })
            .animation(.easeOut(duration: 0.12), value: active)
        }
        .frame(height: 16)
        .disabled(!player.seekable)
    }
}
