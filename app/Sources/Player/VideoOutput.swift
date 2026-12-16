import AppKit
import AVFoundation
import CoreMedia
import os
import QuartzCore

/// Media clock: a CMTimebase driving the display layer, anchored to the audio
/// output whenever there is audio.
final class PlaybackClock {
    let timebase: CMTimebase

    init() {
        var tb: CMTimebase?
        CMTimebaseCreateWithSourceClock(allocator: kCFAllocatorDefault, sourceClock: CMClockGetHostTimeClock(), timebaseOut: &tb)
        timebase = tb!
        CMTimebaseSetRate(timebase, rate: 0)
    }

    var rate: Double { CMTimebaseGetRate(timebase) }

    var time: Double {
        let t = CMTimebaseGetTime(timebase)
        return t.isValid ? t.seconds : 0
    }

    func set(time: Double, rate: Double) {
        CMTimebaseSetRateAndAnchorTime(timebase, rate: rate,
                                       anchorTime: CMTime(seconds: time, preferredTimescale: 1_000_000_000),
                                       immediateSourceTime: CMClockGetTime(CMClockGetHostTimeClock()))
    }

    /// Media time `media` is (or will be) presented at host time `hostTicks`.
    func anchor(media: Double, hostTicks: UInt64, rate: Double) {
        CMTimebaseSetRateAndAnchorTime(timebase, rate: rate,
                                       anchorTime: CMTime(seconds: media, preferredTimescale: 1_000_000_000),
                                       immediateSourceTime: CMClockMakeHostTimeFromSystemUnits(hostTicks))
    }

    /// Media time at host time `hostTicks` according to the timebase.
    func time(atHost hostTicks: UInt64) -> Double {
        let host = CMClockMakeHostTimeFromSystemUnits(hostTicks)
        let t = CMSyncConvertTime(host, from: CMClockGetHostTimeClock(), to: timebase)
        return t.isValid ? t.seconds : time
    }
}

/// NSView hosting the video layer, letterboxed by display aspect and rotated.
final class VideoLayerView: NSView {
    let displayLayer = AVSampleBufferDisplayLayer()
    var displaySize = CGSize(width: 16, height: 9) { didSet { needsLayout = true } }
    var rotation: Double = 0 { didSet { needsLayout = true } }
    var aspectOverride: Double? { didSet { needsLayout = true } }
    /// While Picture in Picture shows the layer, leave its geometry alone.
    var pipActive = false { didSet { if !pipActive { needsLayout = true } } }
    /// Called with the video rect (view coordinates, y-down for SwiftUI) after layout.
    var onVideoRect: ((CGRect) -> Void)?

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        displayLayer.videoGravity = .resize
        displayLayer.backgroundColor = NSColor.black.cgColor
        displayLayer.preventsDisplaySleepDuringVideoPlayback = true
        layer?.addSublayer(displayLayer)
    }

    required init?(coder: NSCoder) { fatalError() }

    override var isFlipped: Bool { true }

    var videoAspect: Double {
        let base = (displaySize.width > 0 && displaySize.height > 0)
            ? Double(displaySize.width / displaySize.height)
            : 16 / 9
        let raw = aspectOverride ?? base
        let a = (raw.isFinite && raw > 0) ? raw : 16 / 9
        let quarter = Int((rotation / 90).rounded()) % 2 != 0
        return quarter ? 1 / a : a
    }

    override func layout() {
        super.layout()
        let b = bounds
        guard b.width > 0, b.height > 0 else { return }
        let a = videoAspect
        guard a > 0, a.isFinite else { return }
        var w = b.width, h = b.width / a
        if h > b.height {
            h = b.height
            w = h * a
        }
        let rect = CGRect(x: (b.width - w) / 2, y: (b.height - h) / 2, width: w, height: h)
        guard !pipActive else { return }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        let quarter = Int((rotation / 90).rounded()) % 2 != 0
        displayLayer.bounds = CGRect(origin: .zero, size: quarter ? CGSize(width: h, height: w) : rect.size)
        displayLayer.position = CGPoint(x: rect.midX, y: rect.midY)
        displayLayer.setAffineTransform(CGAffineTransform(rotationAngle: CGFloat(rotation * .pi / 180)))
        CATransaction.commit()
        onVideoRect?(rect)
    }
}

/// Pulls decoded frames from the core and keeps the display layer fed a
/// little ahead of the clock.
final class VideoFeeder {
    private struct Snapshot {
        var firstFrame: Double?
        var eos = false
        var lastEnd = -Double.infinity
    }

    private let renderer: AVSampleBufferVideoRenderer
    private let clock: PlaybackClock
    private let queue = DispatchQueue(label: "rp.video.feed", qos: .userInteractive)
    private let snapshotLock = OSAllocatedUnfairLock(initialState: Snapshot())
    private var timer: DispatchSourceTimer?
    private var handle: OpaquePointer?
    private var serial: UInt64 = 0
    private var generation: UInt64 = 0
    private var formatDesc: CMVideoFormatDescription?
    private var lastPTS = -Double.infinity
    private var lastEnd = -Double.infinity
    private var queuedPTS: [Double] = []
    private var eos = false
    private var firstFrame: Double?
    private var lookahead = 0.35

    /// Main-thread callbacks.
    var onFirstFrame: ((Double, UInt64, UInt64) -> Void)?
    var onFrameInfo: ((CGSize, HDRKind, UInt64) -> Void)?
    var onNeedsRefresh: (() -> Void)?
    private var lastSize = CGSize.zero
    private var lastHDR = HDRKind.sdr

    init(layer: AVSampleBufferDisplayLayer, clock: PlaybackClock) {
        renderer = layer.sampleBufferRenderer
        self.clock = clock
        layer.controlTimebase = clock.timebase
    }

    deinit {
        timer?.cancel()
        timer = nil
    }

    private func publishSnapshot() {
        let ff = firstFrame
        let e = eos
        let le = lastEnd
        snapshotLock.withLock {
            $0.firstFrame = ff
            $0.eos = e
            $0.lastEnd = le
        }
    }

    func attach(_ core: MediaCore?, serial: UInt64, generation: UInt64 = 0) {
        queue.sync {
            self.handle = core?.handle
            self.generation = generation
            self.formatDesc = nil
            self.lastSize = .zero
            self.lastHDR = .sdr
            self.resetLocked(serial: serial)
        }
        if core != nil, timer == nil {
            let t = DispatchSource.makeTimerSource(queue: queue)
            t.schedule(deadline: .now(), repeating: .milliseconds(4), leeway: .milliseconds(1))
            t.setEventHandler { [weak self] in self?.tick() }
            t.resume()
            timer = t
        }
    }

    func detach() {
        if let t = timer {
            timer = nil
            t.cancel()
        }
        queue.sync {
            self.handle = nil
            self.formatDesc = nil
            self.lastSize = .zero
            self.lastHDR = .sdr
            self.lastPTS = -.infinity
            self.lastEnd = -.infinity
            self.queuedPTS.removeAll(keepingCapacity: true)
            self.eos = false
            self.firstFrame = nil
            self.publishSnapshot()
            self.renderer.flush(removingDisplayedImage: true, completionHandler: nil)
        }
    }

    /// After a seek: drop everything queued and wait for the new serial.
    func reset(serial: UInt64) {
        queue.sync { resetLocked(serial: serial) }
    }

    private func resetLocked(serial: UInt64) {
        self.serial = serial
        renderer.flush()
        formatDesc = nil
        lastPTS = -.infinity
        lastEnd = -.infinity
        queuedPTS.removeAll(keepingCapacity: true)
        eos = false
        firstFrame = nil
        publishSnapshot()
    }

    var firstFramePTS: Double? { snapshotLock.withLock { $0.firstFrame } }

    /// True once the last frame has been shown.
    var finished: Bool {
        let s = snapshotLock.withLock { $0 }
        return s.eos && clock.time >= s.lastEnd - 0.01
    }

    var endOfStream: Bool { snapshotLock.withLock { $0.eos } }

    /// The last queued frame is already over: video is starved for data.
    var waitingForFrame: Bool {
        let s = snapshotLock.withLock { $0 }
        return !s.eos && s.firstFrame != nil && s.lastEnd < clock.time
    }

    /// Paused frame stepping: show the next frame and move the clock to it.
    func stepForward() -> Double? {
        queue.sync {
            let now = clock.time
            queuedPTS.removeAll { $0 <= now + 0.0005 }
            if let next = queuedPTS.first {
                queuedPTS.removeFirst()
                return next
            }
            guard let h = handle else { return nil }
            var f = rp_video_frame()
            guard rp_read_video(h, serial, &f) == 1 else { return nil }
            enqueue(&f)
            queuedPTS.removeAll { $0 <= f.pts + 0.0005 }
            return f.pts
        }
    }

    private func tick() {
        guard let h = handle else { return }
        let now = clock.time
        let rate = clock.rate
        let playing = rate != 0
        if renderer.status == .failed || renderer.requiresFlushToResumeDecoding {
            renderer.flush()
            formatDesc = nil
            lastPTS = -.infinity
            lastEnd = -.infinity
            queuedPTS.removeAll(keepingCapacity: true)
            publishSnapshot()
            if !playing && firstFrame != nil {
                DispatchQueue.main.async { [weak self] in self?.onNeedsRefresh?() }
            }
        }
        let effectiveLookahead = lookahead * max(1.0, abs(rate))
        var pushed = 0
        while renderer.isReadyForMoreMediaData && pushed < 8 {
            if firstFrame != nil, lastPTS > now + effectiveLookahead { break }
            // Cap ahead frames when paused/catching up so 4K buffers never pile up unboundedly.
            if !playing, firstFrame != nil, queuedPTS.count >= 4 { break }
            var f = rp_video_frame()
            let r = rp_read_video(h, serial, &f)
            if r == -1 {
                eos = true
                publishSnapshot()
                break
            }
            if r != 1 { break }
            // Behind the clock (decoder could not keep up): skip frames that are
            // already over, as long as a newer one is waiting.
            if playing, firstFrame != nil, f.pts + f.duration < now {
                var next = 0.0
                if rp_peek_video(h, serial, &next) == 1, next <= now {
                    rp_video_frame_release(&f)
                    continue
                }
            }
            enqueue(&f)
            pushed += 1
        }
    }

    private func enqueue(_ f: inout rp_video_frame) {
        defer { rp_video_frame_release(&f) }
        guard let pb = f.pixel_buffer?.takeUnretainedValue() else { return }
        if formatDesc == nil || !CMVideoFormatDescriptionMatchesImageBuffer(formatDesc!, imageBuffer: pb) {
            var fd: CMVideoFormatDescription?
            CMVideoFormatDescriptionCreateForImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: pb, formatDescriptionOut: &fd)
            formatDesc = fd
        }
        guard let fd = formatDesc else { return }
        var timing = CMSampleTimingInfo(
            duration: CMTime(seconds: max(f.duration, 0.001), preferredTimescale: 1_000_000_000),
            presentationTimeStamp: CMTime(seconds: f.pts, preferredTimescale: 1_000_000_000),
            decodeTimeStamp: .invalid)
        var sb: CMSampleBuffer?
        CMSampleBufferCreateReadyWithImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: pb,
                                                 formatDescription: fd, sampleTiming: &timing, sampleBufferOut: &sb)
        guard let sb else { return }
        renderer.enqueue(sb)
        lastPTS = f.pts
        lastEnd = f.pts + f.duration
        queuedPTS.append(f.pts)
        let cutoff = clock.time - 1.0
        if queuedPTS.count > 64 {
            queuedPTS.removeAll { $0 < cutoff }
        }
        let sar = f.sar_den > 0 && f.sar_num > 0 ? Double(f.sar_num) / Double(f.sar_den) : 1
        let size = CGSize(width: Double(f.width) * sar, height: Double(f.height))
        let hdr = HDRKind(rawValue: f.hdr) ?? .sdr
        // Big frames: keep fewer queued in the layer.
        lookahead = f.width >= 3000 ? 0.25 : 0.4
        let gen = generation
        let ser = serial
        if firstFrame == nil {
            firstFrame = f.pts
            let pts = f.pts
            DispatchQueue.main.async { self.onFirstFrame?(pts, ser, gen) }
        }
        publishSnapshot()
        if size != lastSize || hdr != lastHDR {
            lastSize = size
            lastHDR = hdr
            DispatchQueue.main.async { self.onFrameInfo?(size, hdr, gen) }
        }
    }
}

/// Weak proxy target so `CADisplayLink` does not retain `RefreshMatcher`.
private final class DisplayLinkProxy: NSObject {
    @objc func step(_ link: CADisplayLink) {}
}

/// Asks the display (ProMotion / Adaptive-Sync VRR) for a refresh rate that is
/// an exact multiple of the video frame rate, so every frame is shown for the
/// same number of refreshes (25 fps → 100 Hz, 23.976 → 119.88 Hz).
final class RefreshMatcher: NSObject {
    private var link: CADisplayLink?
    private let proxy = DisplayLinkProxy()
    private(set) var summary = "" {
        didSet { if summary != oldValue { onSummaryChange?(summary) } }
    }
    var onSummaryChange: ((String) -> Void)?
    private weak var lastView: NSView?
    private var lastFPS: Double = 0
    private var lastActive = false
    private var wsObservers: [NSObjectProtocol] = []
    private var ncObservers: [NSObjectProtocol] = []

    override init() {
        super.init()
        let ws = NSWorkspace.shared.notificationCenter
        wsObservers.append(ws.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { [weak self] _ in
            self?.pauseLink()
        })
        wsObservers.append(ws.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
            self?.resumeLink()
        })
        wsObservers.append(ws.addObserver(forName: NSWorkspace.screensDidSleepNotification, object: nil, queue: .main) { [weak self] _ in
            self?.pauseLink()
        })
        wsObservers.append(ws.addObserver(forName: NSWorkspace.screensDidWakeNotification, object: nil, queue: .main) { [weak self] _ in
            self?.resumeLink()
        })
        let nc = NotificationCenter.default
        ncObservers.append(nc.addObserver(forName: NSApplication.didResignActiveNotification, object: nil, queue: .main) { [weak self] _ in
            self?.pauseLink()
        })
        ncObservers.append(nc.addObserver(forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main) { [weak self] _ in
            self?.resumeLink()
        })
        ncObservers.append(nc.addObserver(forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main) { [weak self] _ in
            self?.resumeLink()
        })
    }

    deinit {
        pauseLink()
        for o in wsObservers { NSWorkspace.shared.notificationCenter.removeObserver(o) }
        for o in ncObservers { NotificationCenter.default.removeObserver(o) }
    }

    func update(view: NSView, fps: Double, active: Bool) {
        lastView = view
        lastFPS = fps
        lastActive = active
        apply(view: view, fps: fps, active: active)
    }

    private func apply(view: NSView, fps: Double, active: Bool) {
        pauseLink()
        guard let screen = view.window?.screen else { summary = ""; return }
        let maxHz = screen.minimumRefreshInterval > 0 ? 1 / screen.minimumRefreshInterval : Double(screen.maximumFramesPerSecond)
        let minHz = screen.maximumRefreshInterval > 0 ? 1 / screen.maximumRefreshInterval : maxHz
        let variable = maxHz - minHz > 1
        let range = variable ? String(format: "VRR %.0f–%.0f Гц", minHz, maxHz) : String(format: "%.0f Гц", maxHz)
        guard fps > 1 else { summary = range; return }
        if !variable {
            let ratio = maxHz / fps
            let even = abs(ratio - ratio.rounded()) < 0.01
            summary = "\(range) · \(even ? "равномерно" : "неравномерная каденция")"
            return
        }
        // Pick the highest integer multiple of `fps` inside [minHz, maxHz].
        // If no multiple fits (e.g. 240 fps on 120 Hz or 40 fps on 48–60 Hz), fall back to maxHz.
        let kMax = (maxHz / fps + 0.001).rounded(.down)
        var target = kMax >= 1 ? fps * kMax : maxHz
        if target < minHz {
            let kMin = (minHz / fps).rounded(.up)
            let cand = fps * kMin
            target = cand <= maxHz + 0.05 ? min(cand, maxHz) : maxHz
        }
        target = min(max(target, minHz), maxHz)
        let mult = target / fps
        if abs(mult - mult.rounded()) < 0.02 && mult >= 1 {
            summary = String(format: "%@ · %@ к/с → %.2f Гц (×%.0f)", range, fpsString(fps), target, mult.rounded())
        } else {
            summary = String(format: "%@ · %@ к/с → %.0f Гц", range, fpsString(fps), target)
        }
        guard active, NSApp.isActive, !(view.window?.isMiniaturized ?? false) else { return }
        let l = view.displayLink(target: proxy, selector: #selector(DisplayLinkProxy.step))
        // Keep min/max flexible (not rigid minimum == maximum) so macOS ProMotion
        // WindowServer can step down or recover cleanly during transitions/EDR.
        l.preferredFrameRateRange = CAFrameRateRange(minimum: Float(minHz), maximum: Float(maxHz), preferred: Float(target))
        l.add(to: .main, forMode: .common)
        link = l
    }

    private func pauseLink() {
        link?.invalidate()
        link = nil
    }

    private func resumeLink() {
        guard let v = lastView else { return }
        apply(view: v, fps: lastFPS, active: lastActive)
    }

    func stop() {
        lastActive = false
        lastView = nil
        pauseLink()
    }
}
