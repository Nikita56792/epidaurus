import AVFoundation
import Foundation
import os
import Synchronization

/// Media time of the first sample of the last rendered buffer and the host
/// time at which that buffer leaves the device.
struct AudioTiming {
    var pts: Double = 0
    var hostTicks: UInt64 = 0
    var seq: UInt64 = 0
}

/// State shared with the realtime render callbacks.
final class AudioFeed: @unchecked Sendable {
    let handle: OpaquePointer
    let channels: Int
    let serial: Atomic<UInt64>
    /// Closed after a seek until the first video frame is ready, so audio and
    /// video start together.
    let gate = Atomic<Bool>(false)
    let eos = Atomic<Bool>(false)
    let starving = Atomic<Bool>(false)
    private let timing = OSAllocatedUnfairLock(initialState: AudioTiming())

    // object mode: one block per render cycle shared by all source nodes
    private let renderLock = OSAllocatedUnfairLock()
    private var block: [UnsafeMutablePointer<Float>]
    private var blockPtrs: UnsafeMutablePointer<UnsafeMutablePointer<Float>?>
    private var blockTime = -Double.infinity
    private var blockFrames = 0
    private var blockRead = 0
    private var pulledMask: UInt64 = 0
    private static let maxFrames = 8192

    init(handle: OpaquePointer, channels: Int, serial: UInt64) {
        self.handle = handle
        self.channels = channels
        self.serial = Atomic(serial)
        block = (0..<channels).map { _ in
            let p = UnsafeMutablePointer<Float>.allocate(capacity: Self.maxFrames)
            p.initialize(repeating: 0, count: Self.maxFrames)
            return p
        }
        blockPtrs = .allocate(capacity: channels)
        for (i, p) in block.enumerated() { blockPtrs[i] = p }
    }

    deinit {
        block.forEach { $0.deallocate() }
        blockPtrs.deallocate()
    }

    var lastTiming: AudioTiming { timing.withLock { $0 } }

    private func record(pts: Double, ts: UnsafePointer<AudioTimeStamp>) {
        let host = ts.pointee.mFlags.contains(.hostTimeValid) ? ts.pointee.mHostTime : mach_absolute_time()
        timing.withLock {
            $0.pts = pts
            $0.hostTicks = host
            $0.seq &+= 1
        }
    }

    /// Read `frames` into `ptrs` (channel pointers). Returns frames read.
    private func read(_ ptrs: UnsafeMutablePointer<UnsafeMutablePointer<Float>?>, count: Int, frames: Int,
                      ts: UnsafePointer<AudioTimeStamp>) -> Int {
        guard gate.load(ordering: .acquiring) else { return 0 }
        var pts = 0.0
        var e: Int32 = 0
        let n = Int(rp_read_audio(handle, serial.load(ordering: .acquiring), ptrs, Int32(count), Int32(frames), &pts, &e))
        if n > 0 {
            record(pts: pts, ts: ts)
        }
        if e != 0 { eos.store(true, ordering: .releasing) }
        starving.store(n < frames && e == 0, ordering: .relaxed)
        return n
    }

    /// Multichannel/bed render: one node, `channels` planes.
    func render(frames: Int, abl: UnsafeMutablePointer<AudioBufferList>, ts: UnsafePointer<AudioTimeStamp>) -> Bool {
        let bufs = UnsafeMutableAudioBufferListPointer(abl)
        let count = bufs.count
        let n = withUnsafeTemporaryAllocation(of: UnsafeMutablePointer<Float>?.self, capacity: count) { ptrs -> Int in
            for i in 0..<count { ptrs[i] = bufs[i].mData?.assumingMemoryBound(to: Float.self) }
            return read(ptrs.baseAddress!, count: count, frames: frames, ts: ts)
        }
        if n < frames {
            for b in bufs {
                b.mData?.assumingMemoryBound(to: Float.self).advanced(by: n).update(repeating: 0, count: frames - n)
            }
        }
        return n == 0
    }

    /// Object render: called once per source node and cycle; the first call
    /// of a cycle pulls one block for every element.
    func renderObject(_ index: Int, frames: Int, abl: UnsafeMutablePointer<AudioBufferList>, ts: UnsafePointer<AudioTimeStamp>) -> Bool {
        let bufs = UnsafeMutableAudioBufferListPointer(abl)
        guard let dst = bufs.first?.mData?.assumingMemoryBound(to: Float.self) else { return true }
        let f = min(frames, Self.maxFrames)
        let t = ts.pointee.mSampleTime
        let bit: UInt64 = index < 64 ? (1 << UInt64(index)) : 0
        renderLock.lock()
        if t != blockTime || f != blockFrames || (bit != 0 && (pulledMask & bit) != 0) {
            blockTime = t
            blockFrames = f
            pulledMask = bit
            let n = read(blockPtrs, count: channels, frames: f, ts: ts)
            blockRead = n
            if n < f {
                for p in block { p.advanced(by: n).update(repeating: 0, count: f - n) }
            }
        } else {
            pulledMask |= bit
        }
        if index < channels {
            dst.update(from: block[index], count: f)
        } else {
            dst.update(repeating: 0, count: f)
        }
        let silent = blockRead == 0
        renderLock.unlock()
        if frames > f { dst.advanced(by: f).update(repeating: 0, count: frames - f) }
        return silent
    }
}

struct AudioSettings: Equatable {
    var profile: AudioProfile
    /// Binaural/spatial rendering on (headphones & MacBook speakers).
    var spatial = true
    /// Room reflections for externalisation, 0…1.
    var room: Float = 0.15
    var eq = true
    /// Bass adjustment in dB (headphone profiles).
    var bass: Float = 0
    var volume: Float = 1
    var muted = false
    var speed: Float = 1
}

final class AudioOutput {
    private(set) var engine: AVAudioEngine?
    private(set) var feed: AudioFeed?
    private(set) var format: AudioFormat?
    private(set) var settings: AudioSettings?
    private var env: AVAudioEnvironmentNode?
    private var spatialMixNodes: [AVAudioSourceNode] = []
    private var objectNodes: [(index: Int, node: AVAudioSourceNode)] = []
    private var chainNodes: [AVAudioNode] = []
    private var posTimer: DispatchSourceTimer?
    private let posQueue = DispatchQueue(label: "rp.audio.positions", qos: .userInteractive)
    /// Headphone EQ unit, index of its bass band, full profile correction bands, and whether EQ is currently enabled.
    private var headphoneEQ: (unit: AVAudioUnitEQ, bassIndex: Int, correction: [EQBand], enabled: Bool)?
    private weak var core: MediaCore?
    /// Seconds from "buffer leaves the IO cycle" to "audible".
    private(set) var latency: Double = 0
    var onConfigurationChange: (() -> Void)?
    private var configObserver: NSObjectProtocol?

    var isRunning: Bool { engine?.isRunning ?? false }
    var timing: AudioTiming? { feed?.lastTiming }
    var reachedEnd: Bool { feed?.eos.load(ordering: .acquiring) ?? false }
    var starving: Bool { feed?.starving.load(ordering: .relaxed) ?? false }

    /// What the graph currently does, for the UI.
    private(set) var renderDescription = ""

    deinit {
        stop()
    }

    func stop() {
        if let t = posTimer {
            posTimer = nil
            t.cancel()
            // Drain any in-flight position callback before tearing down nodes or
            // letting `MediaCore.closeAsync()` free the Rust handle.
            posQueue.sync {}
        }
        if let configObserver { NotificationCenter.default.removeObserver(configObserver) }
        configObserver = nil
        engine?.stop()
        engine = nil
        env = nil
        headphoneEQ = nil
        spatialMixNodes = []
        chainNodes = []
        objectNodes = []
        feed = nil
    }

    /// Build a fresh graph for `format`. The engine is left stopped.
    func build(core: MediaCore, format: AudioFormat, serial: UInt64, gateOpen: Bool, settings: AudioSettings) throws {
        stop()
        self.core = core
        self.format = format
        self.settings = settings
        let feed = AudioFeed(handle: core.handle, channels: format.channels, serial: serial)
        feed.gate.store(gateOpen, ordering: .releasing)
        self.feed = feed

        let engine = AVAudioEngine()
        let sr = format.sampleRate > 0 ? format.sampleRate : 48000
        let profile = settings.profile
        let spatialOut = settings.spatial && profile.kind != .speakers
        let stereo = AVAudioFormat(standardFormatWithSampleRate: sr, channels: 2)!
        let post = AVAudioMixerNode()
        engine.attach(post)

        let outFmt = engine.outputNode.outputFormat(forBus: 0)
        let outRate = outFmt.sampleRate
        let outChannels = Int(outFmt.channelCount)
        let chainRate = outRate > 0 ? outRate : sr
        var chainFormat = AVAudioFormat(standardFormatWithSampleRate: chainRate, channels: 2)!

        if format.objects {
            if spatialOut {
                let env = makeEnvironment(profile: profile, room: settings.room)
                engine.attach(env)
                self.env = env
            }
            let mono = AVAudioFormat(standardFormatWithSampleRate: sr, channels: 1)!
            let lfeMixer = AVAudioMixerNode()
            let lfeEQ = AVAudioUnitEQ(numberOfBands: 1)
            lfeEQ.bands[0].filterType = .lowPass
            lfeEQ.bands[0].frequency = 120
            lfeEQ.bands[0].bypass = false
            lfeEQ.globalGain = 6 // LFE is recorded 10 dB down; headphone mixes add it back partially
            engine.attach(lfeMixer)
            engine.attach(lfeEQ)
            engine.connect(lfeMixer, to: lfeEQ, format: mono)
            engine.connect(lfeEQ, to: post, format: mono)
            let sources = core.sources()
            for i in 0..<format.channels {
                let node = AVAudioSourceNode(format: mono) { silence, ts, frames, abl in
                    silence.pointee = ObjCBool(feed.renderObject(i, frames: Int(frames), abl: abl, ts: ts))
                    return noErr
                }
                engine.attach(node)
                let isLFE = i < sources.count && sources[i].isLFE
                if isLFE {
                    engine.connect(node, to: lfeMixer, format: mono)
                } else if spatialOut, let env = self.env {
                    engine.connect(node, to: env, format: mono)
                    node.sourceMode = .pointSource
                    node.renderingAlgorithm = profile.kind == .headphones ? .HRTFHQ : .auto
                    node.reverbBlend = settings.room * 0.5
                    if i < sources.count { node.position = Self.point(sources[i]) }
                    spatialMixNodes.append(node)
                    objectNodes.append((i, node))
                } else {
                    engine.connect(node, to: post, format: mono)
                    if i < sources.count { node.pan = max(-1, min(1, sources[i].x)) }
                    objectNodes.append((i, node))
                }
            }
            if spatialOut, let env = self.env {
                engine.connect(env, to: post, format: stereo)
            }
            if !objectNodes.isEmpty {
                startPositionUpdates(nodes: objectNodes, spatial: spatialOut)
            }
            renderDescription = spatialOut ? "\(format.channels) объектов → HRTF" : "\(format.channels) объектов → стерео"
        } else {
            let layout = Self.channelLayout(format.labels)
            let fmt = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: sr, interleaved: false, channelLayout: layout)
            let node = AVAudioSourceNode(format: fmt) { silence, ts, frames, abl in
                silence.pointee = ObjCBool(feed.render(frames: Int(frames), abl: abl, ts: ts))
                return noErr
            }
            engine.attach(node)
            if format.channels > 2 && spatialOut {
                let env = makeEnvironment(profile: profile, room: settings.room)
                engine.attach(env)
                self.env = env
                engine.connect(node, to: env, format: fmt)
                node.sourceMode = AVAudio3DMixingSourceMode.ambienceBed
                node.renderingAlgorithm = profile.kind == .headphones ? AVAudio3DMixingRenderingAlgorithm.HRTFHQ : .auto
                node.reverbBlend = settings.room * 0.5
                spatialMixNodes.append(node)
                engine.connect(env, to: post, format: stereo)
                renderDescription = "\(format.layout) → HRTF"
            } else if profile.kind == .speakers && !spatialOut && format.channels > 2 && outChannels > 2 {
                // Preserve discrete multichannel speaker layout (5.1 / 7.1 / 7.1.4)
                // when connected to a multichannel HDMI/USB speaker output.
                chainFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: chainRate,
                                            interleaved: false, channelLayout: layout)
                engine.connect(node, to: post, format: fmt)
                renderDescription = "\(format.layout) → \(outChannels) кан."
            } else {
                engine.connect(node, to: post, format: fmt)
                renderDescription = format.channels > 2 ? "\(format.layout) → стерео" : format.layout
            }
        }

        // post → [HRTF timbre] → [headphone EQ] → [time stretch] → limiter → out
        var chain: [AVAudioNode] = [post]
        if env != nil && profile.kind == .headphones {
            chain.append(Self.eqUnit(Profiles.hrtfCompensation, preamp: -1.5, sampleRate: chainRate))
        }
        if profile.kind == .headphones {
            // Allocate all correction bands + bass shelf upfront so toggling EQ live
            // only flips band `bypass` + `globalGain` without rebuilding the graph.
            let allBands = profile.eq + [EQBand.bass(settings.bass)]
            let activeBands = (settings.eq ? profile.eq : []) + [EQBand.bass(settings.bass)]
            let unit = Self.eqUnit(allBands, preamp: EQBand.loudnessMakeup(activeBands), sampleRate: chainRate)
            if !settings.eq {
                for i in 0..<profile.eq.count { unit.bands[i].bypass = true }
            }
            headphoneEQ = (unit, allBands.count - 1, profile.eq, settings.eq)
            chain.append(unit)
            if settings.eq && !profile.eq.isEmpty { renderDescription += " · EQ" }
        } else {
            headphoneEQ = nil
        }
        if abs(settings.speed - 1) > 0.001 {
            let tp = AVAudioUnitTimePitch()
            tp.rate = settings.speed
            chain.append(tp)
        }
        let limiter = AVAudioUnitEffect(audioComponentDescription: AudioComponentDescription(
            componentType: kAudioUnitType_Effect, componentSubType: kAudioUnitSubType_PeakLimiter,
            componentManufacturer: kAudioUnitManufacturer_Apple, componentFlags: 0, componentFlagsMask: 0))
        chain.append(limiter)
        for n in chain.dropFirst() { engine.attach(n) }
        for (a, b) in zip(chain, chain.dropFirst()) {
            engine.connect(a, to: b, format: chainFormat)
        }
        engine.connect(limiter, to: engine.mainMixerNode, format: chainFormat)
        chainNodes = chain
        engine.mainMixerNode.outputVolume = settings.muted ? 0 : settings.volume
        engine.prepare()
        self.engine = engine
        configObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main) { [weak self] _ in
            self?.onConfigurationChange?()
        }
    }

    private func makeEnvironment(profile: AudioProfile, room: Float) -> AVAudioEnvironmentNode {
        let env = AVAudioEnvironmentNode()
        env.outputType = profile.kind == .builtInSpeakers ? .builtInSpeakers : .headphones
        env.distanceAttenuationParameters.distanceAttenuationModel = .inverse
        env.distanceAttenuationParameters.referenceDistance = 1
        env.distanceAttenuationParameters.rolloffFactor = 0
        env.listenerPosition = AVAudio3DPoint(x: 0, y: 0, z: 0)
        env.reverbParameters.enable = room > 0.001
        env.reverbParameters.loadFactoryReverbPreset(.mediumRoom)
        env.reverbParameters.level = -4
        return env
    }

    static func eqUnit(_ bands: [EQBand], preamp: Float, sampleRate: Double) -> AVAudioUnitEQ {
        let eq = AVAudioUnitEQ(numberOfBands: max(bands.count, 1))
        eq.globalGain = preamp
        for (b, p) in zip(bands, eq.bands) { b.apply(to: p, sampleRate: sampleRate) }
        if bands.isEmpty { eq.bands[0].bypass = true }
        return eq
    }

    static func channelLayout(_ labels: [AudioChannelLabel]) -> AVAudioChannelLayout {
        let n = max(labels.count, 1)
        let size = MemoryLayout<AudioChannelLayout>.size + (n - 1) * MemoryLayout<AudioChannelDescription>.stride
        let raw = UnsafeMutableRawPointer.allocate(byteCount: size, alignment: MemoryLayout<AudioChannelLayout>.alignment)
        defer { raw.deallocate() }
        let lp = raw.bindMemory(to: AudioChannelLayout.self, capacity: 1)
        lp.pointee.mChannelLayoutTag = kAudioChannelLayoutTag_UseChannelDescriptions
        lp.pointee.mChannelBitmap = []
        lp.pointee.mNumberChannelDescriptions = UInt32(n)
        withUnsafeMutablePointer(to: &lp.pointee.mChannelDescriptions) { first in
            let d = UnsafeMutableRawPointer(first).bindMemory(to: AudioChannelDescription.self, capacity: n)
            for i in 0..<n {
                let label = i < labels.count ? labels[i] : kAudioChannelLabel_Unknown
                d[i] = AudioChannelDescription(mChannelLabel: label == 0xFFFF_FFFF ? kAudioChannelLabel_Discrete_0 + AudioChannelLabel(i) : label,
                                               mChannelFlags: [], mCoordinates: (0, 0, 0))
            }
        }
        return AVAudioChannelLayout(layout: lp)
    }

    /// Dolby room cube → direction around the listener (AVAudio3D: -z forward,
    /// +x right, +y up). Front corners sit at ±30°, side walls at ±100°, rear
    /// corners at ±140°; the ceiling edge at 45° elevation, its centre overhead.
    static func point(_ s: SourcePosition) -> AVAudio3DPoint {
        let x = Double(max(-1, min(1, s.x))), y = Double(max(-1, min(1, s.y))), z = Double(max(0, min(1, s.z)))
        let cubeAz = atan2(x, y) * 180 / .pi // 0 front, +90 right
        let a = abs(cubeAz)
        let warped: Double
        switch a {
        case ..<45: warped = a / 45 * 30
        case ..<90: warped = 30 + (a - 45) / 45 * 70
        case ..<135: warped = 100 + (a - 90) / 45 * 40
        default: warped = 140 + (a - 135) / 45 * 40
        }
        let az = (cubeAz < 0 ? -warped : warped) * .pi / 180
        let r = max(abs(x), abs(y))
        let el = z * (90 - 45 * r) * .pi / 180
        let d = 2.0
        return AVAudio3DPoint(x: Float(d * sin(az) * cos(el)), y: Float(d * sin(el)), z: Float(-d * cos(az) * cos(el)))
    }

    private func startPositionUpdates(nodes: [(index: Int, node: AVAudioSourceNode)], spatial: Bool) {
        let t = DispatchSource.makeTimerSource(queue: posQueue)
        t.schedule(deadline: .now(), repeating: .milliseconds(10), leeway: .milliseconds(2))
        t.setEventHandler { [weak core = self.core] in
            guard let core else { return }
            let src = core.sources()
            guard !src.isEmpty else { return }
            for (i, node) in nodes where i < src.count {
                if spatial {
                    node.position = Self.point(src[i])
                } else {
                    node.pan = max(-1, min(1, src[i].x))
                }
            }
        }
        t.resume()
        posTimer = t
    }

    func start() throws {
        guard let engine else { return }
        if !engine.isRunning {
            try engine.start()
        }
        let pl = engine.outputNode.presentationLatency
        let hwLat = pl.isFinite && pl > 0 && pl < 1 ? pl : OutputDevice.current().latency
        // Include internal DSP latency (AVAudioUnitTimePitch, PeakLimiter, HRTF) for accurate lip-sync.
        var dspLat = 0.0
        for node in chainNodes {
            if let au = node as? AVAudioUnit {
                let l = au.auAudioUnit.latency
                if l.isFinite && l > 0 && l < 1 { dspLat += l }
            }
        }
        if let env {
            let l = env.auAudioUnit.latency
            if l.isFinite && l > 0 && l < 1 { dspLat += l }
        }
        latency = hwLat + dspLat
    }

    func pause() {
        engine?.pause()
    }

    func setSerial(_ s: UInt64, gateOpen: Bool) {
        feed?.serial.store(s, ordering: .releasing)
        feed?.gate.store(gateOpen, ordering: .releasing)
        feed?.eos.store(false, ordering: .releasing)
    }

    func openGate() {
        feed?.gate.store(true, ordering: .releasing)
    }

    /// Stop consuming audio (silence) without losing the queued samples.
    func closeGate() {
        feed?.gate.store(false, ordering: .releasing)
    }

    /// Change room reverb live (no graph rebuild, no glitch).
    func setRoom(_ room: Float) {
        settings?.room = room
        env?.reverbParameters.enable = room > 0.001
        let blend = room * 0.5
        for n in spatialMixNodes {
            n.reverbBlend = blend
        }
    }

    /// Toggle headphone correction EQ live (no graph rebuild, no glitch).
    func setHeadphoneEQ(_ enabled: Bool) {
        settings?.eq = enabled
        guard var h = headphoneEQ else { return }
        h.enabled = enabled
        headphoneEQ = h
        for i in 0..<h.correction.count {
            h.unit.bands[i].bypass = !enabled
        }
        let bass = settings?.bass ?? 0
        let active = (enabled ? h.correction : []) + [EQBand.bass(bass)]
        h.unit.globalGain = EQBand.loudnessMakeup(active)
        if !h.correction.isEmpty {
            let base = renderDescription.replacingOccurrences(of: " · EQ", with: "")
            renderDescription = enabled ? base + " · EQ" : base
        }
    }

    /// Change the bass shelf live (no graph rebuild, no glitch).
    func setBass(_ db: Float) {
        settings?.bass = db
        guard let h = headphoneEQ else { return }
        h.unit.bands[h.bassIndex].gain = db
        let active = (h.enabled ? h.correction : []) + [EQBand.bass(db)]
        h.unit.globalGain = EQBand.loudnessMakeup(active)
    }

    func setVolume(_ v: Float, muted: Bool) {
        settings?.volume = v
        settings?.muted = muted
        engine?.mainMixerNode.outputVolume = muted ? 0 : v
    }
}
