import AVKit
import CoreMedia

/// System Picture in Picture for the sample-buffer display layer.
final class PictureInPicture: NSObject, AVPictureInPictureSampleBufferPlaybackDelegate, AVPictureInPictureControllerDelegate {
    private var controller: AVPictureInPictureController?
    private weak var player: PlayerController?
    private var possibleObservation: NSKeyValueObservation?
    var onActiveChange: ((Bool) -> Void)?
    var onPossibleChange: ((Bool) -> Void)?

    init(layer: AVSampleBufferDisplayLayer, player: PlayerController) {
        self.player = player
        super.init()
        guard AVPictureInPictureController.isPictureInPictureSupported() else { return }
        let source = AVPictureInPictureController.ContentSource(sampleBufferDisplayLayer: layer, playbackDelegate: self)
        let c = AVPictureInPictureController(contentSource: source)
        c.delegate = self
        possibleObservation = c.observe(\.isPictureInPicturePossible, options: [.initial, .new]) { [weak self] c, _ in
            let possible = c.isPictureInPicturePossible
            DispatchQueue.main.async { self?.onPossibleChange?(possible) }
        }
        controller = c
    }

    var isActive: Bool { controller?.isPictureInPictureActive ?? false }

    func toggle() {
        guard let c = controller else { return }
        if c.isPictureInPictureActive {
            c.stopPictureInPicture()
        } else if c.isPictureInPicturePossible {
            c.startPictureInPicture()
        }
    }

    func stop() {
        if controller?.isPictureInPictureActive == true { controller?.stopPictureInPicture() }
    }

    /// Call when play/pause or the duration changes.
    func invalidate() {
        controller?.invalidatePlaybackState()
    }

    // MARK: AVPictureInPictureSampleBufferPlaybackDelegate

    func pictureInPictureController(_ c: AVPictureInPictureController, setPlaying playing: Bool) {
        DispatchQueue.main.async {
            guard let p = self.player else { return }
            if playing != p.isPlaying { p.togglePlay() }
            self.invalidate()
        }
    }

    func pictureInPictureControllerTimeRangeForPlayback(_ c: AVPictureInPictureController) -> CMTimeRange {
        guard let p = player, p.hasMedia else { return .invalid }
        let d = p.duration
        guard d > 0 else {
            return CMTimeRange(start: .zero, duration: .positiveInfinity)
        }
        let dur = max(d, p.clock.time)
        return CMTimeRange(start: .zero, duration: CMTime(seconds: dur, preferredTimescale: 1000))
    }

    func pictureInPictureControllerIsPlaybackPaused(_ c: AVPictureInPictureController) -> Bool {
        !(player?.isPlaying ?? false)
    }

    func pictureInPictureController(_ c: AVPictureInPictureController, didTransitionToRenderSize newRenderSize: CMVideoDimensions) {}

    func pictureInPictureController(_ c: AVPictureInPictureController, skipByInterval skipInterval: CMTime, completion completionHandler: @escaping () -> Void) {
        DispatchQueue.main.async {
            self.player?.seek(by: skipInterval.seconds)
            self.invalidate()
            completionHandler()
        }
    }

    // MARK: AVPictureInPictureControllerDelegate

    func pictureInPictureControllerWillStartPictureInPicture(_ c: AVPictureInPictureController) {
        DispatchQueue.main.async { self.onActiveChange?(true) }
    }

    func pictureInPictureController(_ c: AVPictureInPictureController, failedToStartPictureInPictureWithError error: Error) {
        DispatchQueue.main.async { self.onActiveChange?(false) }
    }

    func pictureInPictureControllerDidStopPictureInPicture(_ c: AVPictureInPictureController) {
        DispatchQueue.main.async { self.onActiveChange?(false) }
    }

    func pictureInPictureController(_ c: AVPictureInPictureController,
                                    restoreUserInterfaceForPictureInPictureStopWithCompletionHandler completionHandler: @escaping (Bool) -> Void) {
        DispatchQueue.main.async {
            guard let w = self.player?.window else {
                completionHandler(false)
                return
            }
            if w.isMiniaturized { w.deminiaturize(nil) }
            NSApp.activate(ignoringOtherApps: true)
            w.makeKeyAndOrderFront(nil)
            completionHandler(true)
        }
    }
}
