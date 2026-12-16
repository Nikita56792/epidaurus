import AppKit
import AVFoundation
import Combine
import CoreMedia
import SwiftUI
import UniformTypeIdentifiers

enum SidebarTab: String, CaseIterable, Identifiable {
    case video, audio, subtitles, playlist
    var id: String { rawValue }
    var title: String {
        switch self {
        case .video: "Видео"
        case .audio: "Аудио"
        case .subtitles: "Субтитры"
        case .playlist: "Плейлист"
        }
    }
    var symbol: String {
        switch self {
        case .video: "film"
        case .audio: "airpodsmax"
        case .subtitles: "captions.bubble"
        case .playlist: "list.bullet"
        }
    }
}

struct SubtitleFrame: Equatable {
    var revision: UInt64
    var text: String
    var align: Int
    var images: [SubImage]
    var canvas: CGSize

    struct SubImage: Equatable {
        let image: CGImage
        let rect: CGRect
        static func == (a: SubImage, b: SubImage) -> Bool { a.image === b.image && a.rect == b.rect }
    }
}

private let ticksPerSecond: Double = {
    var tb = mach_timebase_info_data_t()
    mach_timebase_info(&tb)
    return 1e9 * Double(tb.denom) / Double(tb.numer)
}()

final class PlayerController: ObservableObject {
    static let mediaExtensions: Set<String> = [
        "mkv", "mk3d", "mka", "mp4", "m4v", "m4a", "mov", "avi", "webm", "ts", "m2ts", "mts", "tp", "trp",
        "mpg", "mpeg", "m2v", "vob", "flv", "wmv", "asf", "ogv", "ogg", "ogm", "3gp", "rm", "rmvb", "divx",
        "hevc", "h264", "264", "265", "266", "vvc", "av1", "ivf", "y4m", "mxf", "dv", "wtv", "f4v",
        "flac", "mp3", "aac", "ac3", "eac3", "ec3", "thd", "truehd", "mlp", "dts", "dtshd", "wav", "w64", "aiff",
        "aif", "caf", "opus", "wv", "ape", "mpc", "tta", "alac", "m4b", "dsf", "dff",
    ]
    static let subtitleExtensions: Set<String> = ["srt", "ass", "ssa", "vtt", "sub", "sup", "idx", "smi", "txt"]

    // MARK: media state
    @Published private(set) var url: URL?
    @Published private(set) var title = ""
    @Published private(set) var isOpening = false
    @Published private(set) var errorMessage: String?
    @Published private(set) var isPlaying = false
    @Published var position = 0.0
    @Published private(set) var duration = 0.0
    @Published private(set) var seekable = true
    @Published private(set) var tracks: [Track] = []
    @Published private(set) var chapters: [Chapter] = []
    @Published private(set) var videoSize: CGSize?
    @Published private(set) var rotation = 0.0
    @Published private(set) var hdr = HDRKind.sdr
    @Published private(set) var hardwareDecoding: Bool?
    @Published private(set) var audioFormat: AudioFormat?
    @Published private(set) var renderDescription = ""
    @Published private(set) var cover: NSImage?
    @Published private(set) var buffering = false
    @Published private(set) var ended = false

    // MARK: audio
    @Published var volume = Prefs.volume
    @Published private(set) var muted = ProcessInfo.processInfo.environment["RP_MUTE"] != nil
    @Published private(set) var speed = 1.0
    @Published private(set) var audioDelay = 0.0
    @Published private(set) var device = OutputDevice.current()
    @Published private(set) var profile = Profiles.headphones
    @Published private(set) var profileIsAutomatic = true
    @Published private(set) var spatial = Prefs.spatial
    @Published private(set) var room = Prefs.room
    @Published private(set) var headphoneEQ = Prefs.headphoneEQ
    @Published private(set) var bass = 0.0
    @Published private(set) var atmosObjects = Prefs.atmosRendering == "objects"
    @Published private(set) var nightMode = Prefs.nightMode
    @Published private(set) var upmixMode = StereoUpmixMode(rawValue: Prefs.upmixMode) ?? .off
    @Published private(set) var upmixWidth = Prefs.upmixWidth
    let spatialModels = SpatialModelManager()

    // MARK: subtitles
    @Published private(set) var subtitle: SubtitleFrame?
    @Published private(set) var subDelay = 0.0
    @Published var subScale = Prefs.subtitleScale { didSet { Prefs.subtitleScale = subScale } }

    // MARK: ui
    @Published var controlsVisible = true
    @Published var sidebar: SidebarTab? = ProcessInfo.processInfo.environment["RP_SIDEBAR"].flatMap(SidebarTab.init(rawValue:)) {
        didSet {
            if sidebar != nil {
                revealControls()
            } else {
                scheduleHide()
            }
        }
    }
    @Published private(set) var osd: String?
    @Published var videoRect = CGRect.zero
    @Published var showRemaining = false
    @Published var isScrubbing = false
    @Published var aspectOverride: Double? { didSet { videoView.aspectOverride = aspectOverride } }
    @Published private(set) var isFullscreen = false
    @Published private(set) var pipActive = false
    @Published private(set) var pipPossible = false
    @Published private(set) var refreshDescription = ""

    // MARK: playlist
    @Published private(set) var playlist: [URL] = []
    @Published private(set) var playlistIndex = -1

    // MARK: torrent
    @Published private(set) var torrent: TorrentSession?
    /// Metadata is in and the torrent has several media files to choose from.
    @Published private(set) var torrentNeedsPick = false
    /// Current media is still downloading (torrent): rebuffer instead of stuttering.
    private var progressive: Bool { url?.scheme == "torrent" }

    /// Waiting so the rest of the film plays without stopping (slow download).
    struct NoStopsPlan: Equatable {
        var estimating: Bool
        var waitSeconds: Double
        var progress: Double
        var speed: Double
        var need: Double
    }
    @Published private(set) var noStopsPlan: NoStopsPlan?
    /// "Без остановок": when the download is slower than the film, wait once
    /// for a cushion that lasts to the end instead of pausing again and again.
    @Published var noStops = Prefs.torrentNoStops {
        didSet {
            Prefs.torrentNoStops = noStops
            if !noStops { noStopsPlan = nil }
        }
    }
    private var noStopsSkipped = false
    private var speedEMA = 0.0
    private var speedSince: Date?
    /// (time, verified bytes) over the last 30 s: sustained download rate.
    private var speedSamples: [(Date, Int64)] = []
    private var lastSpeedSample = Date.distantPast
    /// Start position for the next opened file (switch to a lighter version).
    private var pendingStart: Double?
    private var pendingSidecarSubs: [URL] = []

    // MARK: engine
    let videoView = VideoLayerView(frame: .zero)
    let clock = PlaybackClock()
    private(set) lazy var feeder = VideoFeeder(layer: videoView.displayLayer, clock: clock)
    private(set) lazy var pip = PictureInPicture(layer: videoView.displayLayer, player: self)
    private let audio = AudioOutput()
    private let refresh = RefreshMatcher()
    private var screenObserver: NSObjectProtocol?
    private var defaultsObserver: NSObjectProtocol?
    private let deviceMonitor = OutputDeviceMonitor()
    private(set) var core: MediaCore?
    private var serial: UInt64 = 0
    private var hasVideo = false
    private var hasAudio = false
    private var generation: UInt64 = 0
    private var timer: Timer?
    private var prerolling = false
    private var prerollStart = Date()
    private var gateOpened = false
    private var timingSeqAtPreroll: UInt64 = 0
    private var lastAnchorSeq: UInt64 = 0
    private var lastUIUpdate = 0.0
    private var lastSubRevision: UInt64 = 0
    private var osdTimer: Timer?
    private var hideTimer: Timer?
    private var mouseInsideWindow = false
    private var lastHoverPoint: CGPoint?
    var isHoveringControls = false {
        didSet {
            if isHoveringControls {
                hideTimer?.invalidate()
            } else {
                scheduleHide()
            }
        }
    }
    var isDraggingVolume = false {
        didSet {
            if isDraggingVolume {
                hideTimer?.invalidate()
            } else {
                scheduleHide()
            }
        }
    }
    private var playbackActivity: NSObjectProtocol?
    private var starvingSince: Date?
    private var rebuffering = false
    private var rebufferStart = Date()
    private var rebufferCount = 0
    private var openToken: UInt64 = 0
    private var testScriptStarted = false
    private var lastResumeSave = Date()

    weak var window: NSWindow?

    init() {
        videoView.onVideoRect = { [weak self] r in
            DispatchQueue.main.async { if self?.videoRect != r { self?.videoRect = r } }
        }
        feeder.onFirstFrame = { [weak self] pts, ser, gen in
            guard let self, gen == self.generation, ser == self.serial else { return }
            self.firstFrameArrived(pts)
        }
        feeder.onFrameInfo = { [weak self] size, hdr, gen in
            guard let self, gen == self.generation, self.hasVideo else { return }
            if self.videoSize != size {
                self.videoSize = size
                self.videoView.displaySize = size
            }
            self.hdr = hdr
        }
        feeder.onNeedsRefresh = { [weak self] in
            guard let self, self.core != nil, !self.isPlaying, self.hasVideo else { return }
            self.seek(to: self.clock.time, exact: true)
        }
        refresh.onSummaryChange = { [weak self] s in
            guard let self else { return }
            if self.refreshDescription != s { self.refreshDescription = s }
        }
        pip.onActiveChange = { [weak self] active in
            self?.pipActive = active
            self?.videoView.pipActive = active
        }
        pip.onPossibleChange = { [weak self] possible in self?.pipPossible = possible }
        audio.onConfigurationChange = { [weak self] in
            guard let self else { return }
            self.deviceMonitor.refreshNow()
            self.rebuildAudio()
        }
        spatialModels.onModelReady = { [weak self] in
            guard let self else { return }
            self.showOSD("AI-модель 3D-аудио загружена")
            if self.upmixMode.isAI { self.applyUpmix() }
        }
        spatialModels.onModelDeleted = { [weak self] in
            guard let self else { return }
            if self.upmixMode.isAI {
                self.applyUpmix()
                self.showOSD("AI-модель удалена: переключение на 3D DSP")
            }
        }
        deviceMonitor.onChange = { [weak self] d in self?.deviceChanged(d) }
        device = deviceMonitor.device
        resolveProfile()
        screenObserver = NotificationCenter.default.addObserver(forName: NSWindow.didChangeScreenNotification, object: nil, queue: .main) { [weak self] n in
            guard let self, n.object as? NSWindow === self.window else { return }
            self.updateRefresh()
        }
        defaultsObserver = NotificationCenter.default.addObserver(forName: UserDefaults.didChangeNotification, object: nil, queue: .main) { [weak self] _ in
            guard let self else { return }
            let pref = Prefs.torrentNoStops
            if self.noStops != pref { self.noStops = pref }
        }
        let t = Timer(timeInterval: 1.0 / 60.0, repeats: true) { [weak self] _ in self?.tick() }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    deinit {
        timer?.invalidate()
        osdTimer?.invalidate()
        hideTimer?.invalidate()
        if let screenObserver { NotificationCenter.default.removeObserver(screenObserver) }
        if let defaultsObserver { NotificationCenter.default.removeObserver(defaultsObserver) }
        if let act = playbackActivity { ProcessInfo.processInfo.endActivity(act) }
    }

    var hasMedia: Bool { core != nil }
    var selectedVideo: Track? { tracks.first { $0.type == .video && $0.selected } }
    var selectedAudio: Track? { tracks.first { $0.type == .audio && $0.selected } }
    var selectedSubtitle: Track? { tracks.first { $0.type == .subtitle && $0.selected } }
    var currentChapter: Chapter? { chapters.last { $0.start <= position + 0.25 } }

    // MARK: - Opening

    func open(_ urls: [URL], playFirst: Bool = true) {
        if let t = urls.first(where: TorrentSession.isTorrent) {
            openTorrent(t)
            return
        }
        let media = urls.filter { !Self.subtitleExtensions.contains($0.pathExtension.lowercased()) }
        let subs = urls.filter { Self.subtitleExtensions.contains($0.pathExtension.lowercased()) }
        if media.isEmpty, !subs.isEmpty, hasMedia {
            subs.forEach { addSubtitle($0) }
            return
        }
        guard let first = media.first else { return }
        pendingStart = nil
        pendingSidecarSubs = subs
        endTorrent()
        if media.count == 1, first.isFileURL {
            playlist = [first]
            playlistIndex = 0
            let openGen = generation &+ 1
            DispatchQueue.global(qos: .utility).async { [weak self] in
                let siblings = Self.siblings(of: first)
                DispatchQueue.main.async {
                    guard let self, self.generation == openGen, self.url == first else { return }
                    self.playlist = siblings
                    self.playlistIndex = siblings.firstIndex(of: first) ?? 0
                }
            }
        } else {
            playlist = media
            playlistIndex = media.firstIndex(of: first) ?? 0
        }
        if playFirst { load(first) }
    }

    func playPlaylistItem(_ i: Int) {
        guard playlist.indices.contains(i) else { return }
        playlistIndex = i
        load(playlist[i])
    }

    func next() { playPlaylistItem(playlistIndex + 1) }
    func previous() {
        if position > 5 { seek(to: 0); return }
        playPlaylistItem(playlistIndex - 1)
    }

    /// Other media files in the same folder, sorted like Finder.
    static func siblings(of url: URL) -> [URL] {
        let dir = url.deletingLastPathComponent()
        let items = (try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil, options: [.skipsHiddenFiles])) ?? []
        let ext = url.pathExtension.lowercased()
        let audioOnly: Set<String> = ["flac", "mp3", "m4a", "wav", "aac", "opus", "ogg", "alac", "aiff", "ape", "wv", "dsf"]
        let sameKind = items.filter {
            let e = $0.pathExtension.lowercased()
            return mediaExtensions.contains(e) && (audioOnly.contains(e) == audioOnly.contains(ext))
        }
        let sorted = sameKind.sorted { $0.lastPathComponent.localizedStandardCompare($1.lastPathComponent) == .orderedAscending }
        return sorted.isEmpty ? [url] : sorted
    }

    private func load(_ url: URL) {
        saveResume()
        closeMedia()
        generation += 1
        let gen = generation
        self.url = url
        title = url.isFileURL || url.scheme == "torrent" ? url.deletingPathExtension().lastPathComponent : url.absoluteString
        isOpening = true
        errorMessage = nil
        ended = false
        if let t = torrent, let f = t.file(for: url) {
            torrentNeedsPick = false
            if t.currentFile != f.index { speedSamples.removeAll() }
            t.select(f)
        } else if url.isFileURL {
            NSDocumentController.shared.noteNewRecentDocumentURL(url)
        }
        let path = url.isFileURL ? url.path : url.absoluteString
        // closing or opening something else aborts a slow open (torrent pieces, network)
        let token = rp_cancel_token()
        openToken = token
        let options = coreOptions() + ";cancel=\(token)"
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let result = Result { try MediaCore(url: path, options: options) }
            rp_cancel_release(token)
            DispatchQueue.main.async {
                guard let self, gen == self.generation else {
                    // Close superseded MediaCore asynchronously off the main thread.
                    if case .success(let stale) = result { stale.closeAsync() }
                    return
                }
                self.isOpening = false
                switch result {
                case .success(let core): self.didOpen(core, url: url)
                case .failure(let e):
                    self.pendingStart = nil
                    self.pendingSidecarSubs = []
                    self.errorMessage = "Не удалось открыть «\(url.lastPathComponent)»: \(e.localizedDescription)"
                    self.revealControls()
                    self.runTestScript()
                }
            }
        }
    }

    // MARK: - Torrents

    /// Magnet link, URL of a .torrent or a local .torrent file.
    func openTorrent(_ url: URL) {
        saveResume()
        closeMedia()
        generation += 1
        pendingStart = nil
        pendingSidecarSubs = []
        endTorrent()
        self.url = nil
        playlist = []
        playlistIndex = -1
        errorMessage = nil
        ended = false
        revealControls()
        do {
            let t = try TorrentSession(source: url.isFileURL ? url.path : url.absoluteString)
            torrent = t
            speedEMA = 0
            speedSince = nil
            speedSamples = []
            title = t.stats.name
            runTestScript()
            t.onReady = { [weak self, weak t] in
                guard let self, let t, self.torrent === t else { return }
                self.torrentReady(t)
            }
            t.onFailure = { [weak self, weak t] msg in
                guard let self, let t, self.torrent === t else { return }
                self.errorMessage = "Не удалось загрузить торрент: \(msg)"
            }
        } catch {
            errorMessage = "Не удалось загрузить торрент: \(error.localizedDescription)"
        }
    }

    private func torrentReady(_ t: TorrentSession) {
        title = t.stats.name
        let media = t.mediaFiles
        guard !media.isEmpty else {
            errorMessage = "В торренте нет видео- или аудиофайлов"
            return
        }
        playlist = media.map { t.url(for: $0) }
        if media.count == 1 {
            playPlaylistItem(0)
        } else {
            torrentNeedsPick = true
        }
    }

    /// Show the torrent's file list again (from the playlist or overlay).
    func pickTorrentFile() {
        guard torrent != nil, playlist.count > 1 else { return }
        saveResume()
        closeMedia()
        generation += 1
        url = nil
        torrentNeedsPick = true
    }

    private func endTorrent() {
        torrentNeedsPick = false
        guard let t = torrent else { return }
        torrent = nil
        t.remove(deleteFiles: Prefs.torrentDeleteOnClose)
    }

    private func coreOptions() -> String {
        let atmos = !atmosObjects ? "off" : (wantsObjectRendering ? "objects" : "speakers")
        let model = spatialModels.modelPath
        return "alang=\(Prefs.audioLanguages);slang=\(Prefs.subtitleLanguages);hwdec=\(Prefs.hardwareDecoding ? 1 : 0);atmos=\(atmos);drc=\(nightMode ? 1 : 0);upmix=\(upmixMode.rawValue);upmix_width=\(String(format: "%.3f", upmixWidth));upmix_model=\(model)"
    }

    /// Objects stay separate (HRTF) on headphones/MacBook speakers with spatial on.
    private var wantsObjectRendering: Bool {
        spatial && profile.kind != .speakers
    }

    private func didOpen(_ core: MediaCore, url: URL) {
        self.core = core
        let openGen = generation
        core.setEventHandler { [weak self, weak core] ev, msg in
            DispatchQueue.main.async {
                guard let self, let core, self.core === core, self.generation == openGen else { return }
                self.handleEvent(ev, msg)
            }
        }
        let info = core.info
        duration = info.duration
        seekable = info.seekable != 0
        hasVideo = info.has_video != 0
        hasAudio = info.has_audio != 0
        let metaTitle = cString(info.title)
        if !metaTitle.isEmpty, !url.isFileURL, url.scheme != "torrent" { title = metaTitle }
        tracks = core.tracks
        chapters = core.chapters
        cover = core.cover.flatMap { NSImage(data: $0) }
        if let v = selectedVideo {
            let size = CGSize(width: Double(v.width) * v.sar, height: Double(v.height))
            rotation = v.rotation
            videoView.displaySize = size
            videoView.rotation = v.rotation
            videoSize = size.width > 0 ? size : nil
            hdr = v.hdr
        } else {
            videoSize = nil
        }
        serial = 0
        gateOpened = !hasVideo
        feeder.attach(core, serial: 0, generation: openGen)
        clock.set(time: 0, rate: 0)
        position = 0
        core.start()
        pip.invalidate()
        audioDelay = Prefs.audioDelay(forDevice: device.uid) + profile.extraLatency
        let droppedSubs = pendingSidecarSubs
        pendingSidecarSubs = []
        if !droppedSubs.isEmpty {
            droppedSubs.forEach { addSubtitle($0) }
        }
        if Prefs.autoLoadSubtitles, url.isFileURL { loadSidecarSubtitlesAsync(for: url, core: core, generation: openGen) }
        beginPreroll()
        if let p = pendingStart {
            pendingStart = nil
            seek(to: p)
        } else if Prefs.resumePlayback, let r = Prefs.resumePosition(for: resumeKey), r > 10, duration <= 0 || r < duration - 30 {
            seek(to: r)
            showOSD("Продолжение с \(formatTime(r))")
        }
        play()
        runTestScript()
    }

    /// RP_TEST="5:seek=1500;9:pause;11:play;15:quit" — scripted actions for testing.
    private func runTestScript() {
        guard !testScriptStarted, let script = ProcessInfo.processInfo.environment["RP_TEST"] else { return }
        testScriptStarted = true
        for step in script.split(separator: ";") {
            let parts = step.split(separator: ":", maxSplits: 1)
            guard parts.count == 2, let at = Double(parts[0]) else { continue }
            let kv = parts[1].split(separator: "=", maxSplits: 1).map(String.init)
            DispatchQueue.main.asyncAfter(deadline: .now() + at) { [weak self] in
                guard let self else { return }
                FileHandle.standardError.write("[rp] test \(kv.joined(separator: "=")) at clock \(String(format: "%.3f", self.clock.time))\n".data(using: .utf8)!)
                switch kv[0] {
                case "seek": self.seek(to: Double(kv[1]) ?? 0)
                case "pause": self.pause()
                case "play": self.play()
                case "audio": self.cycle(.audio)
                case "sub": self.cycle(.subtitle)
                case "spatial": self.setSpatial(!self.spatial)
                case "upmix":
                    if kv.count > 1, let m = StereoUpmixMode(rawValue: kv[1]) {
                        self.setUpmixMode(m)
                    } else {
                        self.cycleUpmixMode()
                    }
                case "pip": self.togglePictureInPicture()
                case "sidebar": self.sidebar = SidebarTab(rawValue: kv.count > 1 ? kv[1] : "")
                case "pick": self.playPlaylistItem(Int(kv.count > 1 ? kv[1] : "") ?? 0)
                case "watchnow": self.watchNow()
                case "size":
                    let wh = (kv.count > 1 ? kv[1] : "").split(separator: "x").compactMap { Double($0) }
                    if wh.count == 2 { self.window?.setContentSize(NSSize(width: wh[0], height: wh[1])) }
                case "lighter": if let f = self.lighterVersions.first { self.switchVersion(f) }
                case "quit": NSApp.terminate(nil)
                default: break
                }
            }
        }
    }

    private func closeMedia(sync: Bool = false) {
        if openToken != 0 {
            rp_cancel(openToken)
            openToken = 0
        }
        if let act = playbackActivity {
            ProcessInfo.processInfo.endActivity(act)
            playbackActivity = nil
        }
        isOpening = false
        prerolling = false
        gateOpened = false
        serial = 0
        rebuffering = false
        rebufferCount = 0
        resyncOnResume = false
        starvingSince = nil
        noStopsSkipped = false
        noStopsPlan = nil
        pip.stop()
        pip.invalidate()
        refresh.stop()
        audio.stop()
        feeder.detach()
        let closing = core
        core = nil
        if let closing {
            if sync { closing.closeSync() } else { closing.closeAsync() }
        }
        tracks = []
        chapters = []
        videoSize = nil
        audioFormat = nil
        subtitle = nil
        cover = nil
        isPlaying = false
        buffering = false
        duration = 0
        position = 0
        hdr = .sdr
        hardwareDecoding = nil
        renderDescription = ""
    }

    func close() {
        saveResume()
        generation += 1
        closeMedia()
        url = nil
        title = ""
        errorMessage = nil
        pendingStart = nil
        pendingSidecarSubs = []
        playlist = []
        playlistIndex = -1
        endTorrent()
        hideTimer?.invalidate()
        controlsVisible = true
        NSCursor.setHiddenUntilMouseMoves(false)
    }

    // MARK: - Core events

    private func handleEvent(_ ev: Int32, _ msg: String) {
        guard core != nil else { return }
        switch Int(ev) {
        case RP_EVENT_AUDIO_FORMAT:
            rebuildAudio()
        case RP_EVENT_TRACKS:
            tracks = core?.tracks ?? []
        case RP_EVENT_VIDEO_DECODER:
            hardwareDecoding = msg == "hardware"
            // VideoToolbox → software fallback triggers a refresh seek in the core.
            afterCoreRefresh()
        case RP_EVENT_ERROR:
            showOSD(msg)
            NSLog("Epidaurus core: %@", msg)
        default:
            break
        }
    }

    private var audioSettings: AudioSettings {
        AudioSettings(profile: profile, spatial: spatial, room: Float(room), eq: headphoneEQ, bass: Float(bass),
                      volume: Float(volume), muted: muted, speed: Float(speed))
    }

    private func rebuildAudio() {
        guard let core, let fmt = core.audioFormat else { return }
        do {
            try audio.build(core: core, format: fmt, serial: serial, gateOpen: gateOpened, settings: audioSettings)
            audioFormat = fmt
            renderDescription = audio.renderDescription
            // a new graph starts a new timing sequence
            timingSeqAtPreroll = 0
            lastAnchorSeq = 0
            if isPlaying {
                try audio.start()
                if !prerolling && !rebuffering {
                    // re-anchor once the new graph renders
                    timingSeqAtPreroll = 0
                    prerolling = true
                    prerollStart = Date()
                }
            }
        } catch {
            audio.stop()
            showOSD("Ошибка аудио: \(error.localizedDescription)")
        }
    }

    // MARK: - Transport

    func play() {
        guard core != nil else { return }
        if ended {
            ended = false
            resyncOnResume = false
            seek(to: 0)
        } else if resyncOnResume {
            resyncOnResume = false
            seek(to: clock.time)
        }
        isPlaying = true
        if playbackActivity == nil {
            playbackActivity = ProcessInfo.processInfo.beginActivity(
                options: [.userInitiated, .idleDisplaySleepDisabled],
                reason: "Epidaurus media playback"
            )
        }
        if audio.feed != nil {
            try? audio.start()
        }
        beginPreroll()
        revealControls()
        pip.invalidate()
        updateRefresh()
    }

    /// Match the display refresh to the video frame rate while playing.
    func updateRefresh() {
        let fps = hasVideo ? (selectedVideo?.fps ?? 0) : 0
        refresh.update(view: videoView, fps: fps, active: isPlaying && hasVideo)
        refreshDescription = refresh.summary
    }

    func togglePictureInPicture() {
        guard hasVideo else { return }
        pip.toggle()
    }

    func pause() {
        guard core != nil else { return }
        isPlaying = false
        if let act = playbackActivity {
            ProcessInfo.processInfo.endActivity(act)
            playbackActivity = nil
        }
        prerolling = false
        rebuffering = false
        buffering = false
        clock.set(time: clock.time, rate: 0)
        audio.pause()
        pip.invalidate()
        updateRefresh()
        // The device still held `latency` worth of audio: resume exactly here.
        if hasAudio, audio.latency > 0.06 {
            resyncOnResume = true
        }
        saveResume()
        revealControls()
    }

    private var resyncOnResume = false

    func togglePlay() {
        if isPlaying {
            pause()
            showOSD("Пауза")
        } else {
            play()
            showOSD("Воспроизведение")
        }
    }

    private func beginPreroll() {
        rebuffering = false
        noStopsPlan = nil
        prerolling = true
        prerollStart = Date()
        timingSeqAtPreroll = audio.timing?.seq ?? 0
    }

    func seek(to t: Double, exact: Bool = true) {
        guard let core, seekable || t == 0 else { return }
        resyncOnResume = false
        let target = max(0, duration > 0 ? min(t, duration - 0.05) : t)
        serial = core.seek(target, exact: exact)
        feeder.reset(serial: serial)
        gateOpened = !hasVideo
        audio.setSerial(serial, gateOpen: gateOpened)
        clock.set(time: target, rate: 0)
        position = target
        ended = false
        subtitle = nil
        lastSubRevision = 0
        beginPreroll()
        revealControls()
    }

    func seek(by delta: Double) {
        let t = clock.time + delta
        seek(to: t, exact: true)
        showOSD("\(formatTime(position)) / \(formatTime(duration))")
    }

    func stepFrame() {
        guard core != nil else { return }
        if isPlaying { pause() }
        if let pts = feeder.stepForward() {
            clock.set(time: pts, rate: 0)
            position = pts
            if hasAudio { resyncOnResume = true }
        }
    }

    func stepBack() {
        guard core != nil else { return }
        if isPlaying { pause() }
        let rawFPS = selectedVideo?.fps ?? 0
        let fps = rawFPS > 1 ? rawFPS : 25
        seek(to: clock.time - 1.0 / fps, exact: true)
    }

    func setSpeed(_ s: Double) {
        speed = min(4, max(0.25, (s * 100).rounded() / 100))
        showOSD(String(format: "Скорость: %.3g×", speed))
        rebuildAudio()
        if isPlaying, !hasAudio { clock.set(time: clock.time, rate: speed) }
    }

    func setVolume(_ v: Double) {
        volume = min(1, max(0, v))
        if volume > 0 { muted = false }
        Prefs.volume = volume
        audio.setVolume(Float(volume), muted: muted)
    }

    func adjustVolume(_ d: Double) {
        setVolume(volume + d)
        showOSD("Громкость: \(Int((volume * 100).rounded()))%")
    }

    func toggleMute() {
        muted.toggle()
        audio.setVolume(Float(volume), muted: muted)
        showOSD(muted ? "Звук выключен" : "Громкость: \(Int(volume * 100))%")
    }

    func setAudioDelay(_ v: Double) {
        audioDelay = (v * 1000).rounded() / 1000
        Prefs.setAudioDelay(audioDelay - profile.extraLatency, forDevice: device.uid)
        showOSD(String(format: "Задержка звука: %+.0f мс", audioDelay * 1000))
        lastAnchorSeq = 0
        if isPlaying { beginPreroll() }
    }

    func setSubDelay(_ v: Double) {
        subDelay = (v * 10).rounded() / 10
        showOSD(String(format: "Задержка субтитров: %+.1f с", subDelay))
    }

    // MARK: - Tracks

    func select(_ track: Track) {
        guard let core else { return }
        core.select(track.type, id: track.id, position: clock.time)
        let info = core.info
        hasVideo = info.has_video != 0
        hasAudio = info.has_audio != 0
        refreshTracksAfterSelect(track.type)
        if track.type == .video, let v = selectedVideo {
            rotation = v.rotation
            videoView.rotation = v.rotation
            updateRefresh()
        }
        if track.type != .subtitle {
            // the core performs a refresh seek when the audio/video track changes
            afterCoreRefresh()
        }
        showOSD("\(track.type == .audio ? "Аудио" : track.type == .video ? "Видео" : "Субтитры"): \(track.displayName)")
    }

    func disableSubtitles() {
        core?.select(.subtitle, id: -1, position: clock.time)
        refreshTracksAfterSelect(.subtitle)
        subtitle = nil
        showOSD("Субтитры: выкл")
    }

    private func refreshTracksAfterSelect(_ type: TrackType) {
        tracks = core?.tracks ?? []
        if type == .subtitle { lastSubRevision = 0 }
    }

    func cycle(_ type: TrackType) {
        let list = tracks.filter { $0.type == type }
        guard !list.isEmpty else { return }
        let cur = list.firstIndex { $0.selected }
        if type == .subtitle, let cur, cur == list.count - 1 {
            disableSubtitles()
            return
        }
        let next = list[cur.map { ($0 + 1) % list.count } ?? 0]
        select(next)
    }

    func addSubtitle(_ url: URL) {
        guard let core else { return }
        do {
            let id = try core.addSubtitle(path: url.path)
            tracks = core.tracks
            if let t = tracks.first(where: { $0.id == id }) { select(t) }
        } catch {
            showOSD("Субтитры: \(error.localizedDescription)")
        }
    }

    private func loadSidecarSubtitlesAsync(for url: URL, core: MediaCore, generation gen: UInt64) {
        let base = url.deletingPathExtension().lastPathComponent.lowercased()
        let dir = url.deletingLastPathComponent()
        let hadEmbedded = tracks.contains { $0.type == .subtitle && $0.selected }
        DispatchQueue.global(qos: .utility).async { [weak self, weak core] in
            let items = (try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)) ?? []
            let found = items.filter {
                Self.subtitleExtensions.contains($0.pathExtension.lowercased()) &&
                    $0.deletingPathExtension().lastPathComponent.lowercased().hasPrefix(base)
            }.prefix(8)
            guard !found.isEmpty else { return }
            DispatchQueue.main.async {
                guard let self, let core, self.core === core, self.generation == gen else { return }
                var autoSelected = hadEmbedded || self.selectedSubtitle != nil
                for f in found {
                    guard let id = try? core.addSubtitle(path: f.path) else { continue }
                    self.tracks = core.tracks
                    if !autoSelected, let t = self.tracks.first(where: { $0.id == id }) {
                        core.select(.subtitle, id: t.id, position: 0)
                        self.tracks = core.tracks
                        autoSelected = true
                    }
                }
            }
        }
    }

    // MARK: - Audio output / profiles

    private func deviceChanged(_ d: OutputDevice) {
        device = d
        resolveProfile()
        audioDelay = Prefs.audioDelay(forDevice: d.uid) + profile.extraLatency
        showOSD("Вывод: \(d.name) — \(profile.name)")
        applyAtmosMode()
        rebuildAudio()
    }

    private func resolveProfile() {
        if let id = Prefs.profile(forDevice: device.uid), let p = Profiles.byID(id) {
            profile = p
            profileIsAutomatic = false
        } else {
            profile = Profiles.automatic(for: device)
            profileIsAutomatic = true
        }
        bass = Prefs.bass(forProfile: profile)
    }

    func setBass(_ db: Double) {
        bass = db.rounded()
        Prefs.setBass(bass, forProfile: profile.id)
        audio.setBass(Float(bass))
    }

    /// nil = automatic for this device.
    func chooseProfile(_ id: String?) {
        Prefs.setProfile(id, forDevice: device.uid)
        resolveProfile()
        audioDelay = Prefs.audioDelay(forDevice: device.uid) + profile.extraLatency
        showOSD("Профиль: \(profile.name)")
        applyAtmosMode()
        rebuildAudio()
    }

    func setSpatial(_ on: Bool) {
        spatial = on
        Prefs.spatial = on
        showOSD(on ? "Пространственный звук: вкл" : "Пространственный звук: выкл")
        applyAtmosMode()
        rebuildAudio()
    }

    func setRoom(_ v: Double) {
        room = v
        Prefs.room = v
        audio.setRoom(Float(v))
    }

    func setHeadphoneEQ(_ on: Bool) {
        headphoneEQ = on
        Prefs.headphoneEQ = on
        showOSD(on ? "Коррекция наушников: вкл" : "Коррекция наушников: выкл")
        audio.setHeadphoneEQ(on)
        renderDescription = audio.renderDescription
    }

    func setAtmosObjects(_ on: Bool) {
        atmosObjects = on
        Prefs.atmosRendering = on ? "objects" : "bed"
        applyAtmosMode()
    }

    func setNightMode(_ on: Bool) {
        nightMode = on
        Prefs.nightMode = on
        core?.setDRC(on ? 1 : 0, position: clock.time)
        afterCoreRefresh()
        showOSD(on ? "Ночной режим: вкл" : "Ночной режим: выкл")
    }

    var isStereoTrack: Bool {
        guard let a = selectedAudio else { return false }
        return a.channels == 2 && a.atmos == 0
    }

    var isStereoUpmixActive: Bool {
        isStereoTrack && upmixMode != .off
    }

    func setUpmixMode(_ mode: StereoUpmixMode) {
        upmixMode = mode
        Prefs.upmixMode = mode.rawValue
        applyUpmix()
        showOSD("Стерео → 3D: \(mode.shortTitle)")
    }

    func setUpmixWidth(_ w: Double) {
        upmixWidth = min(1, max(0, w))
        Prefs.upmixWidth = upmixWidth
        // Live atomic update in the core — no decoder reload, no seek, no glitch.
        core?.setUpmix(mode: upmixMode.rawValue, width: Float(upmixWidth), modelPath: spatialModels.modelPath, position: clock.time)
    }

    func cycleUpmixMode() {
        let all = StereoUpmixMode.allCases
        let next = all[((all.firstIndex(of: upmixMode) ?? 0) + 1) % all.count]
        setUpmixMode(next)
    }

    private func applyUpmix() {
        guard let core else { return }
        core.setUpmix(mode: upmixMode.rawValue, width: Float(upmixWidth), modelPath: spatialModels.modelPath, position: clock.time)
        afterCoreRefresh()
    }

    private func applyAtmosMode() {
        guard let core else { return }
        let mode = !atmosObjects ? "off" : (wantsObjectRendering ? "objects" : "speakers")
        core.setAtmosMode(mode, position: clock.time)
        afterCoreRefresh()
    }

    /// The core issued a refresh seek (audio decoder rebuilt).
    private func afterCoreRefresh() {
        guard let core else { return }
        let s = core.serial
        guard s != serial else { return }
        serial = s
        feeder.reset(serial: s)
        gateOpened = !hasVideo
        audio.setSerial(s, gateOpen: gateOpened)
        clock.set(time: clock.time, rate: 0)
        beginPreroll()
    }

    // MARK: - Clock

    private func firstFrameArrived(_ pts: Double) {
        if !isPlaying, pts > clock.time {
            clock.set(time: pts, rate: 0)
            position = pts
        }
    }

    private func anchor(_ t: AudioTiming) {
        let offsetTicks = Int64(((audio.latency + audioDelay) * ticksPerSecond).rounded())
        let host: UInt64 = offsetTicks >= 0
            ? t.hostTicks &+ UInt64(offsetTicks)
            : t.hostTicks &- min(t.hostTicks, UInt64(-offsetTicks))
        clock.anchor(media: t.pts, hostTicks: host, rate: speed)
        lastAnchorSeq = t.seq
        anchors += 1
    }

    private var anchors = 0
    private var lastDebug = 0.0
    private static let debug = ProcessInfo.processInfo.environment["RP_DEBUG"] != nil

    private func debugLog() {
        let wall = CACurrentMediaTime()
        guard Self.debug, wall - lastDebug >= 1 else { return }
        lastDebug = wall
        var drift = Double.nan
        if let t = audio.timing {
            let now = Double(mach_absolute_time()) / ticksPerSecond
            let audible = t.pts + (now - Double(t.hostTicks) / ticksPerSecond - audio.latency - audioDelay) * speed
            drift = (audible - clock.time) * 1000
        }
        let st = core?.stats ?? rp_stats()
        FileHandle.standardError.write(String(format: "[rp] clock %.3f rate %.2f playing %d preroll %d | audio running %d lat %.0fms drift %+.1fms anchors %d starving %d eos %d | video q %.2fs dec %lld drop %lld hw %d | %@\n",
            clock.time, clock.rate, isPlaying ? 1 : 0, prerolling ? 1 : 0, audio.isRunning ? 1 : 0, audio.latency * 1000, drift, anchors,
            audio.starving ? 1 : 0, audio.reachedEnd ? 1 : 0, st.video_queue, st.frames_decoded, st.frames_dropped, st.video_hw,
            renderDescription).data(using: .utf8)!)
        if let t = torrent {
            let ts = t.stats
            FileHandle.standardError.write(String(format: "[rp] torrent buffered %.1fs rebuffering %d buffering %d | %.1f/%.1f MB ↓ %.2f MB/s peers %d/%d\n",
                st.buffered, rebuffering ? 1 : 0, buffering ? 1 : 0, Double(ts.downloaded) / 1e6, Double(ts.total) / 1e6,
                ts.downSpeed / 1e6, ts.peers, ts.peersSeen).data(using: .utf8)!)
            let map = stride(from: 0, to: t.fileMap.count, by: 6).map { i -> Character in
                let v = t.fileMap[i]; return v >= 1 ? "#" : v > 0 ? "+" : "." }
            FileHandle.standardError.write("[rp] torrent map [\(String(map))]\n".data(using: .utf8)!)
            FileHandle.standardError.write(String(format: "[rp] nostops ahead %.1fs speedEMA %.0f planning %.0f KB/s plan %@\n",
                aheadSeconds(st), speedEMA / 1e3, planningSpeed / 1e3,
                noStopsPlan.map { String(format: "estimating %d wait %.0fs progress %.2f need %.0f KB/s", $0.estimating ? 1 : 0, $0.waitSeconds, $0.progress, $0.need / 1e3) } ?? "none").data(using: .utf8)!)
        }
    }

    private func tick() {
        updateSpeedEstimate()
        guard let core else { return }
        let audioActive = hasAudio && audio.feed != nil
        if isPlaying {
            if prerolling {
                let waited = Date().timeIntervalSince(prerollStart)
                let cushion = !progressive || startCushionReady(core, waited: waited)
                let videoReady = cushion && (!hasVideo || feeder.firstFramePTS != nil || feeder.endOfStream || waited > (progressive ? 30 : 2))
                if videoReady, !gateOpened {
                    gateOpened = true
                    audio.openGate()
                }
                if videoReady {
                    if audioActive, let t = audio.timing, t.seq > timingSeqAtPreroll, gateOpened {
                        anchor(t)
                        prerolling = false
                        pip.invalidate()
                        if let fmt = core.audioFormat, fmt != audioFormat {
                            audioFormat = fmt
                        }
                        if Self.debug {
                            FileHandle.standardError.write(String(format: "[rp] started after %.0f ms: audio pts %.3f, first video frame %.3f\n",
                                waited * 1000, t.pts, feeder.firstFramePTS ?? -1).data(using: .utf8)!)
                        }
                    } else if !hasAudio || (audioActive && audio.reachedEnd) || (waited > (isStereoUpmixActive && upmixMode.isAI ? 10 : 3) && (!audioActive || !audio.isRunning) && hasVideo) {
                        let start = feeder.firstFramePTS.map { max($0, clock.time) } ?? clock.time
                        clock.set(time: start, rate: speed)
                        prerolling = false
                        pip.invalidate()
                    }
                }
            } else if audioActive, !rebuffering, let t = audio.timing, t.seq != lastAnchorSeq {
                let now = Double(mach_absolute_time()) / ticksPerSecond
                let audible = t.pts + (now - Double(t.hostTicks) / ticksPerSecond - audio.latency - audioDelay) * speed
                if abs(audible - clock.time) > 0.035 {
                    anchor(t)
                }
            }
            // Buffering: the source ran dry (network, torrent pieces). Stop the
            // clock and audio, gather a cushion, then restart like after a seek
            // instead of stuttering on every late packet.
            if rebuffering {
                let st = core.stats
                if noStopsActive {
                    // One wait sized for the rest of the film.
                    let target = noStopsTarget(st)
                    updatePlan(st, target: target)
                    if let target, aheadSeconds(st) >= max(3, target) {
                        beginPreroll()
                    }
                } else {
                    // Each further stall in the same file gathers a bigger cushion
                    // (download slower than the bitrate): 3, 6, 12… up to 30 s.
                    let target = progressive ? min(3 * pow(2, Double(max(rebufferCount - 1, 0))), 30) : 1.5
                    let ahead = progressive ? aheadSeconds(st) : bufferedAhead(core)
                    if ahead >= target || Date().timeIntervalSince(rebufferStart) > 90 {
                        beginPreroll()
                    }
                }
            } else if !prerolling, sourceStarved(core, audioActive: audioActive) {
                if starvingSince == nil { starvingSince = Date() }
                if progressive || Date().timeIntervalSince(starvingSince!) > 0.25 {
                    starvingSince = nil
                    rebuffering = true
                    rebufferCount += 1
                    rebufferStart = Date()
                    audio.closeGate()
                    gateOpened = false
                    clock.set(time: clock.time, rate: 0)
                }
            } else {
                starvingSince = nil
            }
            let waiting = rebuffering || (prerolling && Date().timeIntervalSince(prerollStart) > 0.6)
            if buffering != waiting { buffering = waiting }
            // end of media
            let videoDone = !hasVideo || feeder.finished
            let audioDone = !audioActive || audio.reachedEnd
            if !prerolling, videoDone, audioDone, clock.time > 0.2 || duration < 0.5 {
                mediaEnded()
            }
        }
        let now = clock.time
        let wall = CACurrentMediaTime()
        if !isScrubbing, wall - lastUIUpdate > 0.1 {
            lastUIUpdate = wall
            if abs(position - max(0, now)) > 0.01 { position = max(0, now) }
            if isPlaying, Date().timeIntervalSince(lastResumeSave) > 10 { saveResume() }
        }
        updateSubtitle(core, at: now - subDelay)
        debugLog()
    }

    // MARK: - No-stops (slow torrents)

    private var noStopsActive: Bool { progressive && noStops && !noStopsSkipped }

    /// Smoothed download speed (bytes/s), ~8 s time constant.
    private func updateSpeedEstimate() {
        guard let t = torrent else { return }
        let now = Date()
        let dt = now.timeIntervalSince(lastSpeedSample)
        guard dt >= 0.5 else { return }
        lastSpeedSample = now
        // The counter covers the selected file only: switching files resets it.
        if let last = speedSamples.last, t.stats.downloaded < last.1 { speedSamples.removeAll() }
        speedSamples.append((now, t.stats.downloaded))
        speedSamples.removeAll { now.timeIntervalSince($0.0) > 30 }
        let x = t.stats.complete ? .infinity : t.stats.downSpeed
        if speedSince == nil {
            if x > 0 {
                speedSince = now
                speedEMA = x.isFinite ? x : 1e12
            }
        } else if x.isFinite {
            speedEMA += (x - speedEMA) * min(1, dt / 8)
        } else {
            speedEMA = 1e12
        }
    }

    /// Download speed to plan with: the lower of the short-term estimate and
    /// the sustained rate of the last 30 s (a momentary burst must not make
    /// the cushion too small).
    private var planningSpeed: Double {
        guard let first = speedSamples.first, let last = speedSamples.last else { return speedEMA }
        let dt = last.0.timeIntervalSince(first.0)
        guard dt >= 10, speedEMA < 1e11 else { return speedEMA }
        return min(speedEMA, Double(max(0, last.1 - first.1)) / dt)
    }

    /// Average bytes per second of media of the current torrent file.
    private func mediaByteRate(_ st: rp_stats) -> Double? {
        guard st.source_size > 0, duration > 1 else { return nil }
        return Double(st.source_size) / duration
    }

    /// Seconds of media ready ahead: demuxed queues plus what is already
    /// downloaded contiguously after the demuxer's read position.
    private func aheadSeconds(_ st: rp_stats) -> Double {
        if st.source_eof != 0 { return .infinity }
        guard let br = mediaByteRate(st) else { return st.buffered }
        return st.buffered + Double(max(0, st.download_ahead)) / br
    }

    /// Cushion (seconds) after which the rest of the film plays through at the
    /// current speed; nil while the speed is still being measured.
    private func noStopsTarget(_ st: rp_stats) -> Double? {
        guard let br = mediaByteRate(st) else { return 3 }
        let remaining = max(0, duration - clock.time)
        if aheadSeconds(st) >= remaining - 1 { return 0 }
        let need = br * 1.05 // bitrate varies: small margin
        let speed = planningSpeed
        if speed >= need * 1.1 { return 3 }
        guard let since = speedSince, Date().timeIntervalSince(since) >= 5 else { return nil }
        // Playing T seconds consumes need·T bytes while speed·T arrive:
        // the head start must cover the difference (+25 % and 15 s spare).
        let deficit = remaining * max(0, 1 - speed / need)
        return min(remaining, deficit * 1.25 + 15)
    }

    private func updatePlan(_ st: rp_stats, target: Double?) {
        let need = (mediaByteRate(st) ?? 0) * 1.05
        var plan: NoStopsPlan?
        if let target {
            let ahead = aheadSeconds(st)
            if target > 5, ahead < target {
                let missing = (target - ahead) * (need / 1.05)
                let speed = planningSpeed
                plan = NoStopsPlan(estimating: false, waitSeconds: speed > 0 ? missing / speed : .infinity,
                                   progress: min(1, ahead / target), speed: speed, need: need)
            }
        } else {
            plan = NoStopsPlan(estimating: true, waitSeconds: .infinity, progress: 0, speed: planningSpeed, need: need)
        }
        if plan != noStopsPlan { noStopsPlan = plan }
    }

    /// Start (or restart after a seek) once enough is downloaded.
    private func startCushionReady(_ core: MediaCore, waited: Double) -> Bool {
        let st = core.stats
        let ahead = aheadSeconds(st)
        guard noStopsActive else { return ahead >= 1 || waited > 30 }
        let target = noStopsTarget(st)
        updatePlan(st, target: target)
        guard let target else { return false }
        return ahead >= max(1, target)
    }

    /// Give up waiting for a stall-free cushion and play now.
    func watchNow() {
        noStopsSkipped = true
        noStopsPlan = nil
        if rebuffering {
            beginPreroll()
        } else if prerolling {
            prerollStart = Date()
        }
    }

    /// Smaller versions of the current file in the same torrent (same title,
    /// other resolution or container), largest first.
    var lighterVersions: [TorrentFile] {
        guard let t = torrent, let u = url, let cur = t.file(for: u) else { return [] }
        let key = Self.versionKey(cur.name)
        return t.mediaFiles
            .filter { $0.index != cur.index && $0.size < cur.size * 8 / 10 && Self.versionKey($0.name) == key }
            .sorted { $0.size > $1.size }
    }

    /// Continue from the current position in another file of the torrent.
    func switchVersion(_ f: TorrentFile) {
        guard let t = torrent, let i = t.mediaFiles.firstIndex(of: f) else { return }
        pendingStart = clock.time
        playPlaylistItem(i)
    }

    /// File name without extension and quality/codec tags.
    static func versionKey(_ name: String) -> String {
        let tags: Set<String> = [
            "2160p", "1440p", "1080p", "1080i", "720p", "576p", "480p", "360p", "4k", "uhd", "fhd", "hd", "sd",
            "hdr", "hdr10", "hdr10plus", "dv", "dovi", "sdr", "remux", "bdremux", "bdrip", "brrip", "bluray", "bd",
            "webdl", "web", "dl", "webrip", "hdtv", "dvdrip", "x264", "x265", "h264", "h265", "hevc", "avc", "av1",
            "xvid", "divx", "10bit", "8bit", "aac", "ac3", "eac3", "dts", "dtshd", "truehd", "atmos", "ddp", "dd",
            "surround", "stereo", "51", "71", "proper", "repack",
        ]
        let base = (name as NSString).deletingPathExtension.lowercased()
        let words = base.split { !$0.isLetter && !$0.isNumber }.map(String.init)
        return words.filter { !tags.contains($0) }.joined(separator: " ")
    }

    private func bufferedAhead(_ core: MediaCore) -> Double {
        let st = core.stats
        return st.source_eof != 0 ? .infinity : st.buffered
    }

    /// Playback is waiting for data that has not arrived (not end of file).
    private func sourceStarved(_ core: MediaCore, audioActive: Bool) -> Bool {
        if progressive {
            // Downloading: pause before the queues run dry instead of
            // stuttering on pieces that trickle in.
            let st = core.stats
            return st.source_eof == 0 && st.buffered < 0.15 && clock.time > 0
        }
        if audioActive {
            return audio.starving && !audio.reachedEnd && core.stats.source_eof == 0
        }
        guard hasVideo, !feeder.finished else { return false }
        let st = core.stats
        return st.source_eof == 0 && st.buffered < 0.05 && feeder.waitingForFrame
    }

    private func mediaEnded() {
        guard !ended else { return }
        ended = true
        isPlaying = false
        if let act = playbackActivity {
            ProcessInfo.processInfo.endActivity(act)
            playbackActivity = nil
        }
        audio.pause()
        clock.set(time: clock.time, rate: 0)
        pip.invalidate()
        updateRefresh()
        Prefs.setResumePosition(nil, for: resumeKey)
        revealControls()
        if Prefs.autoAdvance, playlistIndex + 1 < playlist.count {
            next()
        }
    }

    // MARK: - Subtitles

    private func updateSubtitle(_ core: MediaCore, at t: Double) {
        var s = rp_subtitle()
        guard rp_get_subtitle(core.handle, t, &s) != 0 else {
            if subtitle != nil { subtitle = nil }
            lastSubRevision = 0
            return
        }
        guard s.revision != lastSubRevision else { return }
        lastSubRevision = s.revision
        let text = s.text.map { String(cString: $0) } ?? ""
        var images: [SubtitleFrame.SubImage] = []
        withUnsafeBytes(of: s.rects) { raw in
            let rects = raw.bindMemory(to: rp_sub_rect.self)
            for r in rects.prefix(Int(s.rect_count)) {
                guard let p = r.bgra, r.w > 0, r.h > 0 else { continue }
                let data = Data(bytes: p, count: Int(r.w * r.h * 4))
                guard let provider = CGDataProvider(data: data as CFData),
                      let img = CGImage(width: Int(r.w), height: Int(r.h), bitsPerComponent: 8, bitsPerPixel: 32,
                                        bytesPerRow: Int(r.w * 4), space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                        bitmapInfo: CGBitmapInfo(rawValue: CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.premultipliedFirst.rawValue),
                                        provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
                else { continue }
                images.append(.init(image: img, rect: CGRect(x: Int(r.x), y: Int(r.y), width: Int(r.w), height: Int(r.h))))
            }
        }
        subtitle = SubtitleFrame(revision: s.revision, text: text, align: Int(s.align), images: images,
                                 canvas: CGSize(width: Int(s.canvas_w), height: Int(s.canvas_h)))
    }

    // MARK: - Resume

    private var resumeKey: String {
        guard let url else { return "" }
        if let t = torrent, let f = t.file(for: url) { return "torrent:\(t.stats.name)/\(f.path)" }
        return url.isFileURL ? url.path : url.absoluteString
    }

    private func saveResume() {
        lastResumeSave = Date()
        guard core != nil, url != nil, duration > 60 else { return }
        let t = clock.time
        Prefs.setResumePosition(t > 10 && t < duration - 30 ? t : nil, for: resumeKey)
    }

    func applicationWillTerminate() {
        saveResume()
        closeMedia(sync: true)
        if let t = torrent {
            torrent = nil
            t.shutdownSync(deleteFiles: Prefs.torrentDeleteOnClose)
        }
        rp_torrent_shutdown()
    }

    // MARK: - UI helpers

    func showOSD(_ text: String) {
        osd = text
        osdTimer?.invalidate()
        osdTimer = Timer.scheduledTimer(withTimeInterval: 1.6, repeats: false) { [weak self] _ in
            withAnimation(.easeOut(duration: 0.3)) { self?.osd = nil }
        }
    }

    /// Called on real pointer movement inside the player window; compares global
    /// `NSEvent.mouseLocation` so 10 Hz SwiftUI re-renders or differing view
    /// coordinate spaces never falsely reset the auto-hide timer.
    func handleHover(_ phase: HoverPhase) {
        switch phase {
        case .active:
            handleMouseMoved(at: NSEvent.mouseLocation)
        case .ended:
            handleMouseExited()
        }
    }

    func handleMouseMoved(at screenPoint: CGPoint = NSEvent.mouseLocation) {
        let pt = NSEvent.mouseLocation
        let wasOutside = !mouseInsideWindow
        mouseInsideWindow = true
        if let prev = lastHoverPoint, !wasOutside, hypot(pt.x - prev.x, pt.y - prev.y) <= 2 {
            return
        }
        lastHoverPoint = pt
        revealControls()
    }

    func handleMouseExited() {
        mouseInsideWindow = false
        lastHoverPoint = nil
        // In windowed mode, hide controls promptly once the pointer leaves the window.
        scheduleHide(delay: 0.35)
    }

    func windowDidResignKey() {
        mouseInsideWindow = false
        lastHoverPoint = nil
        if !isFullscreen {
            scheduleHide(delay: 0.25)
        }
    }

    func revealControls() {
        if !controlsVisible {
            withAnimation(.easeOut(duration: 0.15)) { controlsVisible = true }
        }
        NSCursor.setHiddenUntilMouseMoves(false)
        scheduleHide()
    }

    func scheduleHide(delay: TimeInterval = 2.2) {
        hideTimer?.invalidate()
        hideTimer = Timer.scheduledTimer(withTimeInterval: delay, repeats: false) { [weak self] _ in
            guard let self, self.isPlaying, !self.isScrubbing, !self.isHoveringControls, !self.isDraggingVolume, self.sidebar == nil, self.hasVideo else { return }
            withAnimation(.easeOut(duration: 0.35)) { self.controlsVisible = false }
            // Only hide the macOS cursor when it is actually inside the active
            // player window (or fullscreen), never while working in other apps.
            if self.isFullscreen || (self.mouseInsideWindow && (self.window?.isKeyWindow ?? false)) {
                NSCursor.setHiddenUntilMouseMoves(true)
            }
        }
    }

    func setFullscreen(_ v: Bool) {
        isFullscreen = v
        scheduleHide()
    }

    var badges: [String] {
        var b: [String] = []
        if let v = selectedVideo {
            let h = v.height
            if h >= 2000 { b.append("4K") } else if h >= 1000 { b.append("HD") }
            if let label = (hdr != .sdr ? hdr : v.hdr).label { b.append(label) }
        }
        if let a = selectedAudio {
            if a.atmos == 1 {
                b.append("ATMOS")
            } else if a.atmos == 2 {
                b.append("ATMOS · JOC")
            } else if isStereoUpmixActive {
                b.append(upmixMode.isAI && spatialModels.isDownloaded && spatialModels.runtimeSupported ? "3D AI" : "3D DSP")
            }
        }
        return b
    }
}

func formatTime(_ s: Double) -> String {
    guard s.isFinite else { return "--:--" }
    let t = Int(max(0, s))
    let h = t / 3600, m = t / 60 % 60, sec = t % 60
    return h > 0 ? String(format: "%d:%02d:%02d", h, m, sec) : String(format: "%d:%02d", m, sec)
}
