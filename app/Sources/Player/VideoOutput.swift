import AppKit
import AVFoundation
import CoreMedia
import QuartzCore

/// Media clock: a CMTimebase driving the display layer, anchored to the audio
/// output whenever there is audio.
final class PlaybackClock {
    let timebase: CMTimebase
    private(set) var rate: Double = 0

    init() {
        var tb: CMTimebase?
        CMTimebaseCreateWithSourceClock(allocator: kCFAllocatorDefault, sourceClock: CMClockGetHostTimeClock(), timebaseOut: &tb)
        timebase = tb!
        CMTimebaseSetRate(timebase, rate: 0)
    }

    var time: Double {
        let t = CMTimebaseGetTime(timebase)
        return t.isValid ? t.seconds : 0
    }

    func set(time: Double, rate: Double) {
        self.rate = rate
        CMTimebaseSetRateAndAnchorTime(timebase, rate: rate,
                                       anchorTime: CMTime(seconds: time, preferredTimescale: 1_000_000_000),
                                       immediateSourceTime: CMClockGetTime(CMClockGetHostTimeClock()))
    }

    /// Media time `media` is (or will be) presented at host time `hostTicks`.
    func anchor(media: Double, hostTicks: UInt64, rate: Double) {
        self.rate = rate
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
        let base = displaySize.height > 0 ? Double(displaySize.width / displaySize.height) : 16 / 9
        let a = aspectOverride ?? base
        let quarter = Int((rotation / 90).rounded()) % 2 != 0
        return quarter ? 1 / a : a
    }

    override func layout() {
        super.layout()
        let b = bounds
        guard b.width > 0, b.height > 0 else { return }
        let a = videoAspect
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
    private let renderer: AVSampleBufferVideoRenderer
    private let clock: PlaybackClock
    private let queue = DispatchQueue(label: "rp.video.feed", qos: .userInteractive)
    private var timer: DispatchSourceTimer?
    private var handle: OpaquePointer?
    private var serial: UInt64 = 0
    private var formatDesc: CMVideoFormatDescription?
    private var lastPTS = -Double.infinity
    private var lastEnd = -Double.infinity
    private var queuedPTS: [Double] = []
    private var eos = false
    private var firstFrame: Double?
    private var lookahead = 0.35

    /// Main-thread callbacks.
    var onFirstFrame: ((Double) -> Void)?
    var onFrameInfo: ((CGSize, HDRKind) -> Void)?
    private var lastSize = CGSize.zero
    private var lastHDR = HDRKind.sdr

    init(layer: AVSampleBufferDisplayLayer, clock: PlaybackClock) {
        renderer = layer.sampleBufferRenderer
        self.clock = clock
        layer.controlTimebase = clock.timebase
    }

    func attach(_ core: MediaCore?, serial: UInt64) {
        queue.sync {
            self.handle = core?.handle
            self.resetLocked(serial: serial)
        }
        if timer == nil {
            let t = DispatchSource.makeTimerSource(queue: queue)
            t.schedule(deadline: .now(), repeating: .milliseconds(4), leeway: .milliseconds(1))
            t.setEventHandler { [weak self] in self?.tick() }
            t.resume()
            timer = t
        }
    }

    func detach() {
        queue.sync {
            self.handle = nil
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
        lastPTS = -.infinity
        lastEnd = -.infinity
        queuedPTS.removeAll(keepingCapacity: true)
        eos = false
        firstFrame = nil
    }

    var firstFramePTS: Double? { queue.sync { firstFrame } }

    /// True once the last frame has been shown.
    var finished: Bool {
        queue.sync { eos && clock.time >= lastEnd - 0.01 }
    }

    var endOfStream: Bool { queue.sync { eos } }

    /// The last queued frame is already over: video is starved for data.
    var waitingForFrame: Bool { queue.sync { !eos && firstFrame != nil && lastEnd < clock.time } }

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
        if renderer.status == .failed {
            renderer.flush()
            formatDesc = nil
        }
        let now = clock.time
        let playing = clock.rate != 0
        while renderer.isReadyForMoreMediaData {
            if firstFrame != nil, lastPTS > now + lookahead { break }
            var f = rp_video_frame()
            let r = rp_read_video(h, serial, &f)
            if r == -1 { eos = true; break }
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
        if firstFrame == nil {
            firstFrame = f.pts
            let pts = f.pts
            DispatchQueue.main.async { self.onFirstFrame?(pts) }
        }
        if size != lastSize || hdr != lastHDR {
            lastSize = size
            lastHDR = hdr
            DispatchQueue.main.async { self.onFrameInfo?(size, hdr) }
        }
    }
}

/// Asks the display (ProMotion / Adaptive-Sync VRR) for a refresh rate that is
/// an exact multiple of the video frame rate, so every frame is shown for the
/// same number of refreshes (25 fps → 100 Hz, 23.976 → 119.88 Hz).
final class RefreshMatcher: NSObject {
    private var link: CADisplayLink?
    private(set) var summary = ""

    func update(view: NSView, fps: Double, active: Bool) {
        link?.invalidate()
        link = nil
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
        let k = max(1, (maxHz / fps + 0.001).rounded(.down))
        var target = fps * k
        if target < minHz { target = fps * (minHz / fps).rounded(.up) }
        summary = String(format: "%@ · %@ к/с → %.2f Гц (×%.0f)", range, fpsString(fps), target, target / fps)
        guard active else { return }
        let l = view.displayLink(target: self, selector: #selector(step))
        l.preferredFrameRateRange = CAFrameRateRange(minimum: Float(target), maximum: Float(target), preferred: Float(target))
        l.add(to: .main, forMode: .common)
        link = l
    }

    func stop() {
        link?.invalidate()
        link = nil
    }

    @objc private func step(_ l: CADisplayLink) {}
}
