import CoreAudio
import CoreVideo
import Foundation

/// Swift view of the Rust media core (ffi/realplayer.h).

func cString<T>(_ tuple: T) -> String {
    withUnsafeBytes(of: tuple) { raw in
        let bytes = raw.prefix { $0 != 0 }
        return String(decoding: bytes, as: UTF8.self)
    }
}

enum TrackType: Int32 {
    case video = 0, audio = 1, subtitle = 2
}

enum HDRKind: Int32 {
    case sdr = 0, hdr10, hdr10Plus, hlg, dolbyVision

    var label: String? {
        switch self {
        case .sdr: nil
        case .hdr10: "HDR10"
        case .hdr10Plus: "HDR10+"
        case .hlg: "HLG"
        case .dolbyVision: "Dolby Vision"
        }
    }
}

struct Track: Identifiable, Equatable {
    let id: Int32
    let type: TrackType
    var selected: Bool
    let isDefault: Bool
    let isForced: Bool
    let isExternal: Bool
    let codec: String
    let codecDesc: String
    let language: String
    let title: String
    let bitRate: Int64
    let channels: Int
    let sampleRate: Int
    let atmos: Int32
    let layout: String
    let width: Int
    let height: Int
    let fps: Double
    let hdr: HDRKind
    let doviProfile: Int32
    let bitDepth: Int
    let rotation: Double
    let sar: Double

    init(_ t: rp_track) {
        id = t.id
        type = TrackType(rawValue: t.type) ?? .video
        selected = t.selected != 0
        isDefault = t.is_default != 0
        isForced = t.is_forced != 0
        isExternal = t.is_external != 0
        codec = cString(t.codec)
        codecDesc = cString(t.codec_desc)
        language = cString(t.language)
        title = cString(t.title)
        bitRate = t.bit_rate
        channels = Int(t.channels)
        sampleRate = Int(t.sample_rate)
        atmos = t.atmos
        layout = cString(t.layout)
        width = Int(t.width)
        height = Int(t.height)
        fps = t.fps
        hdr = HDRKind(rawValue: t.hdr) ?? .sdr
        doviProfile = t.dovi_profile
        bitDepth = Int(t.bit_depth)
        rotation = t.rotation
        sar = t.sar_den > 0 && t.sar_num > 0 ? Double(t.sar_num) / Double(t.sar_den) : 1
    }

    var languageName: String {
        guard !language.isEmpty, language != "und" else { return "" }
        let name = Locale(identifier: "ru_RU").localizedString(forLanguageCode: language) ?? language
        return name.prefix(1).uppercased() + name.dropFirst()
    }

    /// "Русский · Dolby TrueHD + Dolby Atmos · 7.1"
    var displayName: String {
        var parts: [String] = []
        let name = [languageName, title].filter { !$0.isEmpty }
        if let first = name.first { parts.append(first) }
        if name.count > 1, name[1] != name[0] { parts.append(name[1]) }
        switch type {
        case .audio:
            parts.append(codecDesc)
            if !layout.isEmpty { parts.append(layout) }
        case .video:
            parts.append(codecDesc)
            if width > 0 { parts.append("\(width)×\(height)") }
            if let h = hdr.label { parts.append(h) }
        case .subtitle:
            parts.append(codec.uppercased())
            if isForced { parts.append("форсированные") }
        }
        if parts.isEmpty { return "#\(id)" }
        return parts.joined(separator: " · ")
    }
}

struct AudioFormat: Equatable {
    var channels: Int
    var sampleRate: Double
    var objects: Bool
    var version: UInt32
    var labels: [AudioChannelLabel]
    var layout: String
    var decoder: String
}

struct SourcePosition {
    var x: Float, y: Float, z: Float
    var size: Float
    var isLFE: Bool
    var isBed: Bool
    var active: Bool
}

struct AtmosObject: Identifiable {
    let id: Int32
    let x: Float, y: Float, z: Float
    let gain: Float
    let level: Float
    let isBed: Bool
}

struct Chapter: Identifiable {
    let id: Int
    let start: Double
    let title: String
}

/// Owns one rp_player.
final class MediaCore {
    let handle: OpaquePointer
    private var eventBox: Unmanaged<EventBox>?
    private var closed = false
    private let closeLock = NSLock()
    private static let closeQueue = DispatchQueue(label: "ep.core.close", qos: .userInitiated)

    final class EventBox {
        let handler: (Int32, String) -> Void
        init(_ h: @escaping (Int32, String) -> Void) { handler = h }
    }

    /// Blocking: call off the main thread.
    init(url: String, options: String) throws {
        var err = [CChar](repeating: 0, count: 1024)
        guard let h = rp_open(url, options, &err, Int32(err.count)) else {
            throw NSError(domain: "Epidaurus", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: String(cString: err)])
        }
        handle = h
    }

    /// Tear down the Rust threads off the main thread so switching/closing media
    /// never blocks the UI (e.g. during AI inference, network I/O, or VideoToolbox).
    func closeAsync() {
        closeLock.lock()
        guard !closed else { closeLock.unlock(); return }
        closed = true
        let h = handle
        let box = eventBox
        eventBox = nil
        closeLock.unlock()
        rp_set_event_cb(h, nil, nil)
        Self.closeQueue.async {
            rp_close(h)
            box?.release()
        }
    }

    /// Synchronous teardown for application quit.
    func closeSync() {
        closeLock.lock()
        guard !closed else { closeLock.unlock(); return }
        closed = true
        let h = handle
        let box = eventBox
        eventBox = nil
        closeLock.unlock()
        rp_set_event_cb(h, nil, nil)
        rp_close(h)
        box?.release()
    }

    deinit {
        closeSync()
    }

    func setEventHandler(_ h: @escaping (Int32, String) -> Void) {
        closeLock.lock()
        guard !closed else { closeLock.unlock(); return }
        let box = Unmanaged.passRetained(EventBox(h))
        let old = eventBox
        eventBox = box
        rp_set_event_cb(handle, { ctx, ev, msg in
            guard let ctx else { return }
            let box = Unmanaged<EventBox>.fromOpaque(ctx).takeUnretainedValue()
            box.handler(ev, msg.map { String(cString: $0) } ?? "")
        }, box.toOpaque())
        closeLock.unlock()
        old?.release()
    }

    func start() { rp_start(handle) }

    var info: rp_media_info {
        var i = rp_media_info()
        rp_get_media_info(handle, &i)
        return i
    }

    var tracks: [Track] {
        (0..<rp_track_count(handle)).compactMap { i in
            var t = rp_track()
            return rp_get_track(handle, i, &t) == 0 ? Track(t) : nil
        }
    }

    var chapters: [Chapter] {
        (0..<info.chapter_count).compactMap { i in
            var start = 0.0
            var title = [CChar](repeating: 0, count: 256)
            guard rp_get_chapter(handle, i, &start, &title, 256) == 0 else { return nil }
            return Chapter(id: Int(i), start: start, title: String(cString: title))
        }
    }

    var cover: Data? {
        var ptr: UnsafePointer<UInt8>?
        var len: Int64 = 0
        guard rp_get_cover(handle, &ptr, &len) != 0, let ptr, len > 0 else { return nil }
        return Data(bytes: ptr, count: Int(len))
    }

    var audioFormat: AudioFormat? {
        var f = rp_audio_format()
        guard rp_get_audio_format(handle, &f) == 0 else { return nil }
        let labels = withUnsafeBytes(of: f.labels) { raw in
            Array(raw.bindMemory(to: UInt32.self).prefix(Int(f.channels)))
        }
        return AudioFormat(channels: Int(f.channels), sampleRate: Double(f.sample_rate), objects: f.objects != 0,
                           version: f.version, labels: labels.map { AudioChannelLabel($0) },
                           layout: cString(f.layout), decoder: cString(f.decoder))
    }

    @discardableResult
    func seek(_ t: Double, exact: Bool) -> UInt64 { rp_seek(handle, t, exact ? 1 : 0) }

    var serial: UInt64 { rp_serial(handle) }

    func select(_ type: TrackType, id: Int32, position: Double) {
        rp_select_track(handle, type.rawValue, id, position)
    }

    func addSubtitle(path: String) throws -> Int32 {
        var err = [CChar](repeating: 0, count: 512)
        let id = rp_add_subtitle_file(handle, path, &err, 512)
        if id < 0 {
            throw NSError(domain: "Epidaurus", code: 2, userInfo: [NSLocalizedDescriptionKey: String(cString: err)])
        }
        return id
    }

    func setAtmosMode(_ mode: String, position: Double) { rp_set_atmos_mode(handle, mode, position) }
    func setDRC(_ amount: Float, position: Double) { rp_set_drc(handle, amount, position) }
    func setUpmix(mode: String, width: Float, modelPath: String, position: Double) {
        rp_set_upmix(handle, mode, width, modelPath, position)
    }
    static var upmixAIAvailable: Bool { rp_upmix_ai_available() != 0 }

    func sources(max: Int = 32) -> [SourcePosition] {
        closeLock.lock()
        guard !closed else { closeLock.unlock(); return [] }
        var buf = [rp_source](repeating: rp_source(), count: max)
        let n = Int(rp_get_sources(handle, &buf, Int32(max)))
        closeLock.unlock()
        return buf.prefix(n).map {
            SourcePosition(x: $0.x, y: $0.y, z: $0.z, size: $0.size, isLFE: $0.is_lfe != 0,
                           isBed: $0.is_bed != 0, active: $0.active != 0)
        }
    }

    func objects(at t: Double) -> [AtmosObject] {
        closeLock.lock()
        guard !closed else { closeLock.unlock(); return [] }
        var buf = [rp_object](repeating: rp_object(), count: 32)
        let n = Int(rp_get_objects(handle, t, &buf, 32))
        closeLock.unlock()
        return buf.prefix(n).map {
            AtmosObject(id: $0.id, x: $0.x, y: $0.y, z: $0.z, gain: $0.gain, level: $0.level, isBed: $0.is_bed != 0)
        }
    }

    var stats: rp_stats {
        var s = rp_stats()
        rp_get_stats(handle, &s)
        return s
    }
}
