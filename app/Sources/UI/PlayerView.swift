import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// The video surface (AppKit layer view) inside SwiftUI.
struct VideoSurface: NSViewRepresentable {
    let view: VideoLayerView
    func makeNSView(context: Context) -> VideoLayerView { view }
    func updateNSView(_ nsView: VideoLayerView, context: Context) {}
}

extension View {
    @ViewBuilder
    func glassPanel(cornerRadius: CGFloat = 14) -> some View {
        if #available(macOS 26.0, *) {
            self.glassEffect(.regular, in: .rect(cornerRadius: cornerRadius))
        } else {
            self.background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: cornerRadius, style: .continuous).strokeBorder(.white.opacity(0.08)))
        }
    }
}

struct PlayerView: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        GeometryReader { geo in
            ZStack {
                Color.black
                VideoSurface(view: player.videoView)
                if player.hasMedia, player.videoSize == nil {
                    AudioOnlyView(player: player)
                }
                if player.pipActive {
                    ZStack {
                        Color(white: 0.08)
                        VStack(spacing: 12) {
                            Image(systemName: "pip").font(.system(size: 44, weight: .light))
                            Text("Видео воспроизводится в режиме «картинка в картинке»").font(.system(size: 13))
                            Button("Вернуть в окно") { player.togglePictureInPicture() }.controlSize(.small)
                        }
                        .foregroundStyle(.white.opacity(0.7))
                    }
                }
                SubtitleOverlay(player: player, size: geo.size)
                InteractionLayer(player: player)
                if let t = player.torrent, player.errorMessage == nil,
                   player.torrentNeedsPick || !player.hasMedia || player.isOpening || player.buffering {
                    TorrentOverlay(player: player, torrent: t)
                } else if player.isOpening {
                    ProgressView().controlSize(.large).tint(.white)
                } else if player.buffering {
                    ProgressView().controlSize(.regular).tint(.white)
                        .padding(14).glassPanel(cornerRadius: 30)
                }
                if let err = player.errorMessage {
                    ErrorCard(message: err) { player.close() }
                }
                VStack(spacing: 0) {
                    TopBar(player: player)
                    Spacer(minLength: 0)
                    if player.hasMedia {
                        ControlBar(player: player, width: geo.size.width - (player.sidebar == nil ? 0 : 320))
                            .padding(.bottom, 22)
                    }
                }
                .opacity(player.controlsVisible ? 1 : 0)
                .allowsHitTesting(player.controlsVisible)
                .padding(.trailing, player.sidebar == nil ? 0 : 320)
                OSDView(text: player.osd)
                    .padding(.trailing, player.sidebar == nil ? 0 : 320)
                HStack(spacing: 0) {
                    Spacer(minLength: 0)
                    if let tab = player.sidebar {
                        Sidebar(player: player, tab: tab)
                            .transition(.move(edge: .trailing))
                    }
                }
            }
            .onContinuousHover { phase in
                if case .active = phase { player.revealControls() }
            }
        }
        .ignoresSafeArea()
        .animation(.easeOut(duration: 0.2), value: player.sidebar != nil)
        .preferredColorScheme(.dark)
    }
}

/// Click = pause, double click = full screen, drag = move window.
private struct InteractionLayer: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        Color.clear
            .contentShape(Rectangle())
            .gesture(WindowDragGesture())
            .onTapGesture(count: 2) {
                player.window?.toggleFullScreen(nil)
            }
            .onTapGesture(count: 1) {
                if player.sidebar != nil {
                    player.sidebar = nil
                } else if player.hasMedia {
                    player.togglePlay()
                }
            }
            .contextMenu { PlayerContextMenu(player: player) }
            .onDrop(of: [.fileURL, .url, .plainText], isTargeted: nil) { providers in
                loadDroppedURLs(providers) { player.open($0) }
            }
    }
}

struct PlayerContextMenu: View {
    @ObservedObject var player: PlayerController
    var body: some View {
        Button(player.isPlaying ? "Пауза" : "Воспроизвести") { player.togglePlay() }
        Divider()
        Menu("Аудиодорожка") { TrackMenuItems(player: player, type: .audio) }
        Menu("Субтитры") {
            Button("Выкл") { player.disableSubtitles() }
            TrackMenuItems(player: player, type: .subtitle)
        }
        Divider()
        Button("Настройки звука…") { player.sidebar = .audio }
        Button("Информация о видео…") { player.sidebar = .video }
        Button("Плейлист") { player.sidebar = .playlist }
        Divider()
        Button(player.isFullscreen ? "Выйти из полноэкранного режима" : "Полноэкранный режим") { player.window?.toggleFullScreen(nil) }
        Button(player.pipActive ? "Выйти из «картинки в картинке»" : "Картинка в картинке") { player.togglePictureInPicture() }
    }
}

struct TrackMenuItems: View {
    @ObservedObject var player: PlayerController
    let type: TrackType
    var body: some View {
        ForEach(player.tracks.filter { $0.type == type }) { t in
            Toggle(t.displayName, isOn: Binding(get: { t.selected }, set: { _ in player.select(t) }))
        }
    }
}

private struct TopBar: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        ZStack {
            LinearGradient(colors: [.black.opacity(0.55), .clear], startPoint: .top, endPoint: .bottom)
                .frame(height: 64)
                .allowsHitTesting(false)
            HStack(spacing: 8) {
                Spacer().frame(width: 72)
                Spacer()
                Text(player.title.isEmpty ? "Epidaurus" : player.title)
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(.white.opacity(0.9))
                    .lineLimit(1)
                    .truncationMode(.middle)
                Spacer()
                HStack(spacing: 5) {
                    if let t = player.torrent, player.hasMedia { TorrentPill(torrent: t) }
                    ForEach(player.badges, id: \.self) { Badge(text: $0) }
                }
                .frame(minWidth: 72, alignment: .trailing)
            }
            .padding(.horizontal, 12)
            .frame(height: 28)
            .frame(maxHeight: .infinity, alignment: .top)
            .padding(.top, 2)
        }
        .frame(height: 64)
    }
}

struct Badge: View {
    let text: String
    var body: some View {
        Text(text)
            .font(.system(size: 9.5, weight: .bold))
            .tracking(0.6)
            .foregroundStyle(.white.opacity(0.85))
            .padding(.horizontal, 6)
            .padding(.vertical, 2.5)
            .background(RoundedRectangle(cornerRadius: 4).strokeBorder(.white.opacity(0.45), lineWidth: 1))
    }
}

private struct OSDView: View {
    let text: String?
    var body: some View {
        VStack {
            HStack {
                if let text {
                    Text(text)
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                        .glassPanel(cornerRadius: 10)
                        .transition(.opacity)
                }
                Spacer()
            }
            Spacer()
        }
        .padding(.top, 40)
        .padding(.leading, 18)
        .allowsHitTesting(false)
        .animation(.easeOut(duration: 0.15), value: text)
    }
}

private struct ErrorCard: View {
    let message: String
    let dismiss: () -> Void
    var body: some View {
        VStack(spacing: 12) {
            Image(systemName: "exclamationmark.triangle.fill").font(.system(size: 28)).foregroundStyle(.yellow)
            Text(message).font(.system(size: 13)).multilineTextAlignment(.center).foregroundStyle(.white)
            Button("Закрыть", action: dismiss).keyboardShortcut(.defaultAction)
        }
        .padding(22)
        .frame(maxWidth: 420)
        .glassPanel(cornerRadius: 16)
    }
}

private struct AudioOnlyView: View {
    @ObservedObject var player: PlayerController
    var body: some View {
        VStack(spacing: 18) {
            if let cover = player.cover {
                Image(nsImage: cover)
                    .resizable()
                    .aspectRatio(contentMode: .fit)
                    .frame(maxWidth: 320, maxHeight: 320)
                    .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .shadow(color: .black.opacity(0.5), radius: 24, y: 10)
            } else {
                AppLogo(size: 120)
            }
            Text(player.title).font(.system(size: 17, weight: .semibold)).foregroundStyle(.white)
            if let a = player.selectedAudio {
                Text(a.codecDesc + (a.layout.isEmpty ? "" : " · \(a.layout)"))
                    .font(.system(size: 12)).foregroundStyle(.white.opacity(0.6))
            }
        }
        .allowsHitTesting(false)
    }
}

// MARK: - Subtitles

private struct SubtitleOverlay: View {
    @ObservedObject var player: PlayerController
    let size: CGSize

    var body: some View {
        let r = player.videoRect.width > 0 ? player.videoRect : CGRect(origin: .zero, size: size)
        ZStack(alignment: .topLeading) {
            if let s = player.subtitle {
                if !s.images.isEmpty, s.canvas.width > 0 {
                    let sx = r.width / s.canvas.width, sy = r.height / s.canvas.height
                    ForEach(Array(s.images.enumerated()), id: \.offset) { _, img in
                        Image(decorative: img.image, scale: 1)
                            .resizable()
                            .interpolation(.high)
                            .frame(width: img.rect.width * sx, height: img.rect.height * sy)
                            .position(x: r.minX + img.rect.midX * sx, y: r.minY + img.rect.midY * sy)
                    }
                }
                if !s.text.isEmpty {
                    textView(s, in: r)
                }
            }
        }
        .frame(width: size.width, height: size.height)
        .allowsHitTesting(false)
    }

    private func textView(_ s: SubtitleFrame, in r: CGRect) -> some View {
        let fontSize = max(14, r.height * 0.052 * player.subScale)
        let vertical = (s.align - 1) / 3 // 0 bottom, 1 middle, 2 top
        let horizontal = (s.align - 1) % 3 // 0 left, 1 centre, 2 right
        let margin = r.height * 0.05
        // Keep bottom subtitles clear of the control bar while it is shown.
        let barTop = size.height - 112
        let overlap = player.controlsVisible && player.hasMedia ? max(0, r.maxY - barTop) : 0
        let hAlign: HorizontalAlignment = horizontal == 0 ? .leading : horizontal == 2 ? .trailing : .center
        let text = SubtitleText(markup: s.text, fontSize: fontSize)
            .multilineTextAlignment(horizontal == 0 ? .leading : horizontal == 2 ? .trailing : .center)
            .frame(maxWidth: r.width * 0.9, alignment: Alignment(horizontal: hAlign, vertical: .center))
        return VStack(alignment: hAlign, spacing: 0) {
            if vertical != 2 { Spacer(minLength: 0) }
            text
            if vertical != 0 { Spacer(minLength: 0) }
        }
        .padding(.top, vertical == 2 ? margin : 0)
        .padding(.bottom, vertical == 0 ? margin + overlap : 0)
        .padding(.horizontal, r.width * 0.04)
        .frame(width: r.width, height: r.height, alignment: Alignment(horizontal: hAlign, vertical: .center))
        .position(x: r.midX, y: r.midY)
        .animation(.easeOut(duration: 0.2), value: player.controlsVisible)
    }
}

/// White text with a soft black outline, styled with <i>/<b> markup.
struct SubtitleText: View {
    let markup: String
    let fontSize: CGFloat

    var body: some View {
        let text = Text(Self.attributed(markup, size: fontSize))
        text
            .foregroundStyle(.white)
            .shadow(color: .black.opacity(0.95), radius: 0, x: 1.2, y: 1.2)
            .shadow(color: .black.opacity(0.95), radius: 0, x: -1.2, y: -1.2)
            .shadow(color: .black.opacity(0.95), radius: 0, x: 1.2, y: -1.2)
            .shadow(color: .black.opacity(0.95), radius: 0, x: -1.2, y: 1.2)
            .shadow(color: .black.opacity(0.6), radius: fontSize * 0.15)
    }

    static func attributed(_ s: String, size: CGFloat) -> AttributedString {
        var out = AttributedString()
        var italic = false, bold = false
        var rest = Substring(s)
        while !rest.isEmpty {
            if let r = rest.range(of: "<") {
                let before = rest[rest.startIndex..<r.lowerBound]
                if !before.isEmpty { out += piece(String(before), size: size, italic: italic, bold: bold) }
                guard let close = rest[r.upperBound...].firstIndex(of: ">") else {
                    out += piece(String(rest[r.lowerBound...]), size: size, italic: italic, bold: bold)
                    break
                }
                switch rest[r.upperBound..<close].lowercased() {
                case "i": italic = true
                case "/i": italic = false
                case "b": bold = true
                case "/b": bold = false
                default: break
                }
                rest = rest[rest.index(after: close)...]
            } else {
                out += piece(String(rest), size: size, italic: italic, bold: bold)
                break
            }
        }
        return out
    }

    private static func piece(_ s: String, size: CGFloat, italic: Bool, bold: Bool) -> AttributedString {
        var a = AttributedString(s)
        var f = Font.system(size: size, weight: bold ? .bold : .semibold)
        if italic { f = f.italic() }
        a.font = f
        return a
    }
}
