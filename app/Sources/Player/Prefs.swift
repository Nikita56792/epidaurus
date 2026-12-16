import Foundation

/// User preferences (UserDefaults).
enum Prefs {
    private static let d = UserDefaults.standard

    private static func value<T>(_ key: String, _ def: T) -> T { d.object(forKey: key) as? T ?? def }

    static var volume: Double {
        get { value("volume", 1.0) }
        set { d.set(newValue, forKey: "volume") }
    }
    static var resumePlayback: Bool {
        get { value("resumePlayback", true) }
        set { d.set(newValue, forKey: "resumePlayback") }
    }
    static var autoAdvance: Bool {
        get { value("autoAdvance", true) }
        set { d.set(newValue, forKey: "autoAdvance") }
    }
    static var audioLanguages: String {
        get { value("audioLanguages", "rus,ru,eng,en") }
        set { d.set(newValue, forKey: "audioLanguages") }
    }
    static var subtitleLanguages: String {
        get { value("subtitleLanguages", "rus,ru,eng,en") }
        set { d.set(newValue, forKey: "subtitleLanguages") }
    }
    static var hardwareDecoding: Bool {
        get { value("hwdec", true) }
        set { d.set(newValue, forKey: "hwdec") }
    }
    static var autoLoadSubtitles: Bool {
        get { value("autoLoadSubtitles", true) }
        set { d.set(newValue, forKey: "autoLoadSubtitles") }
    }
    static var subtitleScale: Double {
        get { value("subtitleScale", 1.0) }
        set { d.set(newValue, forKey: "subtitleScale") }
    }
    static var spatial: Bool {
        get { value("spatial", true) }
        set { d.set(newValue, forKey: "spatial") }
    }
    static var room: Double {
        get { value("room", 0.15) }
        set { d.set(newValue, forKey: "room") }
    }
    static var headphoneEQ: Bool {
        get { value("headphoneEQ", true) }
        set { d.set(newValue, forKey: "headphoneEQ") }
    }
    /// "objects" (real Atmos object rendering) or "bed" (decoder's 7.1).
    static var atmosRendering: String {
        get { value("atmosRendering", "objects") }
        set { d.set(newValue, forKey: "atmosRendering") }
    }
    static var nightMode: Bool {
        get { value("nightMode", false) }
        set { d.set(newValue, forKey: "nightMode") }
    }
    /// Stereo → 3D spatial upmix: "off" | "dsp" | "cinema" | "music".
    static var upmixMode: String {
        get { value("upmixMode", "off") }
        set { d.set(newValue, forKey: "upmixMode") }
    }
    /// Immersion width for Stereo → 3D spatial upmix (0…1).
    static var upmixWidth: Double {
        get { value("upmixWidth", 0.75) }
        set { d.set(newValue, forKey: "upmixWidth") }
    }
    static var torrentFolder: URL {
        get { d.string(forKey: "torrentFolder").map { URL(fileURLWithPath: $0) } ?? TorrentSession.defaultFolder }
        set { d.set(newValue.path, forKey: "torrentFolder") }
    }
    /// Slow torrents: wait once for a stall-free cushion instead of pausing repeatedly.
    static var torrentNoStops: Bool {
        get { value("torrentNoStops", true) }
        set { d.set(newValue, forKey: "torrentNoStops") }
    }
    /// Delete downloaded torrent data when playback of the torrent ends.
    static var torrentDeleteOnClose: Bool {
        get { value("torrentDeleteOnClose", false) }
        set { d.set(newValue, forKey: "torrentDeleteOnClose") }
    }
    static var resizeWindowToVideo: Bool {
        get { value("resizeWindow", true) }
        set { d.set(newValue, forKey: "resizeWindow") }
    }

    /// Profile chosen for an output device (by device UID); nil = automatic.
    static func profile(forDevice uid: String) -> String? {
        (d.dictionary(forKey: "deviceProfiles") as? [String: String])?[uid]
    }

    static func setProfile(_ id: String?, forDevice uid: String) {
        var map = (d.dictionary(forKey: "deviceProfiles") as? [String: String]) ?? [:]
        map[uid] = id
        d.set(map, forKey: "deviceProfiles")
    }

    /// Bass adjustment per headphone profile (dB).
    static func bass(forProfile p: AudioProfile) -> Double {
        (d.dictionary(forKey: "profileBass") as? [String: Double])?[p.id] ?? Double(p.defaultBass)
    }

    static func setBass(_ v: Double, forProfile id: String) {
        var map = (d.dictionary(forKey: "profileBass") as? [String: Double]) ?? [:]
        map[id] = v
        d.set(map, forKey: "profileBass")
    }

    /// Extra audio delay per device (seconds).
    static func audioDelay(forDevice uid: String) -> Double {
        (d.dictionary(forKey: "deviceDelays") as? [String: Double])?[uid] ?? 0
    }

    static func setAudioDelay(_ v: Double, forDevice uid: String) {
        var map = (d.dictionary(forKey: "deviceDelays") as? [String: Double]) ?? [:]
        map[uid] = v
        d.set(map, forKey: "deviceDelays")
    }

    // MARK: resume positions

    static func resumePosition(for key: String) -> Double? {
        (d.dictionary(forKey: "resume") as? [String: Double])?[key]
    }

    static func setResumePosition(_ t: Double?, for key: String) {
        guard !key.isEmpty else { return }
        var map = (d.dictionary(forKey: "resume") as? [String: Double]) ?? [:]
        var order = (d.stringArray(forKey: "resumeOrder") ?? Array(map.keys)).filter { $0 != key }
        map[key] = t
        if t != nil {
            order.append(key)
        }
        while order.count > 300 {
            let oldest = order.removeFirst()
            map.removeValue(forKey: oldest)
        }
        d.set(map, forKey: "resume")
        d.set(order, forKey: "resumeOrder")
    }
}
