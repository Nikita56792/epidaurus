import Foundation

struct TorrentFile: Identifiable, Hashable {
    let index: Int
    let path: String
    let size: Int64
    let isMedia: Bool
    var id: Int { index }
    var name: String { (path as NSString).lastPathComponent }
}

struct TorrentStats: Equatable {
    enum State: Int32 { case resolving = 0, checking = 1, ready = 2, failed = 3 }
    var state = State.resolving
    var name = ""
    var total: Int64 = 0
    var downloaded: Int64 = 0
    var downSpeed = 0.0
    var upSpeed = 0.0
    var peers = 0
    var peersSeen = 0
    var webseeds = 0
    var webseedsActive = 0
    var error = ""
    var folder = ""

    var progress: Double { total > 0 ? Double(downloaded) / Double(total) : 0 }
    var complete: Bool { total > 0 && downloaded >= total }
}

/// One torrent in the shared session (libtorrent-rasterbar in the core), polled
/// for progress while the player uses it.
final class TorrentSession: ObservableObject {
    let id: Int32
    let source: String
    @Published private(set) var stats = TorrentStats()
    @Published private(set) var files: [TorrentFile] = []
    /// Downloaded fraction (0…1) of the current file in equal byte buckets.
    @Published private(set) var fileMap: [Double] = []
    var currentFile: Int? {
        didSet {
            if currentFile != oldValue {
                fileMap = []
                if pollInFlight {
                    needsRefreshAgain = true
                } else {
                    refresh()
                }
            }
        }
    }
    var onReady: (() -> Void)? {
        didSet { announceIfNeeded() }
    }
    var onFailure: ((String) -> Void)? {
        didSet { announceIfNeeded() }
    }

    private var timer: Timer?
    private var announcedReady = false
    private var announcedFailure = false
    private var removed = false
    private var pollInFlight = false
    private var needsRefreshAgain = false
    private var activity: NSObjectProtocol?
    private static let pollQueue = DispatchQueue(label: "ep.torrent.poll", qos: .utility)

    private static var configured = false

    /// Default download folder: ~/Movies is not behind a privacy prompt.
    static var defaultFolder: URL {
        FileManager.default.urls(for: .moviesDirectory, in: .userDomainMask)[0].appendingPathComponent("Epidaurus Torrents")
    }

    static func isTorrent(_ url: URL) -> Bool {
        url.scheme?.lowercased() == "magnet" || url.pathExtension.lowercased() == "torrent"
    }

    private func ensureActivity() {
        guard activity == nil, !removed else { return }
        // Prevent macOS App Nap & E-core timer coalescing from throttling
        // libtorrent network I/O when the player is backgrounded or buffering.
        activity = ProcessInfo.processInfo.beginActivity(
            options: [.userInitiatedAllowingIdleSystemSleep],
            reason: "Active BitTorrent streaming download"
        )
    }

    private func endActivity() {
        if let act = activity {
            ProcessInfo.processInfo.endActivity(act)
            activity = nil
        }
    }

    /// Start adding a magnet link, URL of a .torrent or local .torrent path.
    init(source: String) throws {
        if !Self.configured {
            Self.configured = true
            rp_torrent_configure(Prefs.torrentFolder.path)
        }
        var err = [CChar](repeating: 0, count: 512)
        let id = rp_torrent_add(source, &err, Int32(err.count))
        guard id > 0 else {
            throw NSError(domain: "Epidaurus", code: 2, userInfo: [NSLocalizedDescriptionKey: String(cString: err)])
        }
        self.id = id
        self.source = source
        ensureActivity()
        refresh()
        let t = Timer(timeInterval: 0.5, repeats: true) { [weak self] _ in self?.refresh() }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    deinit {
        timer?.invalidate()
        endActivity()
    }

    var mediaFiles: [TorrentFile] {
        files.filter(\.isMedia).sorted { $0.path.localizedStandardCompare($1.path) == .orderedAscending }
    }

    func url(for file: TorrentFile) -> URL {
        var c = URLComponents()
        c.scheme = "torrent"
        c.host = String(id)
        c.path = "/\(file.index)/\(file.name)"
        return c.url ?? URL(string: "torrent://\(id)/\(file.index)")!
    }

    func file(for url: URL) -> TorrentFile? {
        guard url.scheme == "torrent", url.host == String(id), url.pathComponents.count > 1,
              let i = Int(url.pathComponents[1]) else { return nil }
        return files.first { $0.index == i }
    }

    /// Download only `file`; pieces around the playback position come first.
    func select(_ file: TorrentFile) {
        ensureActivity()
        _ = rp_torrent_select(id, Int32(file.index))
        currentFile = file.index
    }

    func refresh() {
        guard !removed, !pollInFlight else { return }
        pollInFlight = true
        let id = self.id
        let knownFiles = self.files.count
        let cur = self.currentFile
        Self.pollQueue.async { [weak self] in
            var s = rp_torrent_info()
            let ok = rp_torrent_status(id, &s) == 0
            var newFiles: [TorrentFile]?
            var newMap: [Double]?
            if ok {
                if knownFiles != Int(s.file_count), s.file_count > 0 {
                    newFiles = (0..<s.file_count).compactMap { i in
                        var f = rp_torrent_entry()
                        guard rp_torrent_file(id, i, &f) == 0 else { return nil }
                        return TorrentFile(index: Int(i), path: cString(f.name), size: f.size, isMedia: f.is_media != 0)
                    }
                }
                if let cur {
                    var map = [UInt8](repeating: 0, count: 240)
                    if rp_torrent_file_map(id, Int32(cur), &map, Int32(map.count)) == 0 {
                        newMap = map.map { Double($0) / 255 }
                    }
                }
            }
            DispatchQueue.main.async {
                guard let self else { return }
                self.pollInFlight = false
                let rerun = self.needsRefreshAgain
                self.needsRefreshAgain = false
                guard !self.removed, ok else { return }
                var st = TorrentStats()
                st.state = TorrentStats.State(rawValue: s.state) ?? .resolving
                st.name = cString(s.name)
                st.total = s.total
                st.downloaded = s.downloaded
                st.downSpeed = s.down_speed
                st.upSpeed = s.up_speed
                st.peers = Int(s.peers)
                st.peersSeen = Int(s.peers_seen)
                st.webseeds = Int(s.webseeds)
                st.webseedsActive = Int(s.webseeds_active)
                st.error = cString(s.error)
                st.folder = cString(s.folder)
                if let newFiles { self.files = newFiles }
                if st != self.stats { self.stats = st }
                // Only apply `newMap` if `currentFile` did not switch while the poll was in flight.
                if cur == self.currentFile, let newMap, newMap != self.fileMap {
                    self.fileMap = newMap
                }
                if st.complete || st.state == .failed {
                    self.endActivity()
                } else {
                    self.ensureActivity()
                }
                if st.state == .failed {
                    self.timer?.invalidate()
                    self.timer = nil
                }
                self.announceIfNeeded()
                if rerun { self.refresh() }
            }
        }
    }

    private func announceIfNeeded() {
        if stats.state == .ready, !announcedReady, let cb = onReady {
            announcedReady = true
            cb()
        } else if stats.state == .failed, !announcedFailure, let cb = onFailure {
            announcedFailure = true
            cb(stats.error.isEmpty ? "ошибка торрента" : stats.error)
        }
    }

    /// Stop the torrent; optionally delete what was downloaded.
    func remove(deleteFiles: Bool) {
        removed = true
        timer?.invalidate()
        timer = nil
        endActivity()
        let id = id
        Self.pollQueue.async { rp_torrent_remove(id, deleteFiles ? 1 : 0) }
    }

    /// Synchronous teardown for `applicationWillTerminate`: drains any in-flight
    /// poll before removing the torrent and shutting down libtorrent.
    func shutdownSync(deleteFiles: Bool) {
        removed = true
        timer?.invalidate()
        timer = nil
        endActivity()
        let id = id
        Self.pollQueue.sync {
            if deleteFiles {
                rp_torrent_remove(id, 1)
            }
        }
    }
}

func formatBytes(_ b: Int64) -> String {
    ByteCountFormatter.string(fromByteCount: b, countStyle: .file)
}

func formatSpeed(_ bps: Double) -> String {
    bps >= 1e6 ? String(format: "%.1f МБ/с", bps / 1e6) : String(format: "%.0f КБ/с", bps / 1e3)
}
