import Combine
import Foundation

/// Stereo → 3D spatial upmix mode.
enum StereoUpmixMode: String, CaseIterable, Identifiable {
    case off
    case dsp
    case cinema
    case music

    var id: String { rawValue }

    var title: String {
        switch self {
        case .off: "Выкл (нативное стерео)"
        case .dsp: "Лёгкий · 3D DSP"
        case .cinema: "AI Кино · 6 стемов"
        case .music: "AI Музыка · 6 стемов"
        }
    }

    var shortTitle: String {
        switch self {
        case .off: "Выкл"
        case .dsp: "3D DSP"
        case .cinema: "AI Кино"
        case .music: "AI Музыка"
        }
    }

    var detail: String {
        switch self {
        case .off:
            "Стерео играет без изменений."
        case .dsp:
            "Мгновенный STFT Direct/Diffuse + Velvet Noise → 12 объектов HRTF (задержка ~40 мс, <1% CPU)."
        case .cinema:
            "HTDemucs 6 стемов: диалоги фиксированы по центру, саундтрек и эффекты вокруг, атмосфера над головой."
        case .music:
            "HTDemucs 6 стемов: вокал, ударные, бас/LFE, гитара, пиано и зал — каждый инструмент в своей 3D-точке."
        }
    }

    var isAI: Bool { self == .cinema || self == .music }
}

/// Manages on-demand download & storage of the HTDemucs 6-stem ONNX model
/// (`~/Library/Application Support/Epidaurus/Models/htdemucs_6s_fp16weights.onnx`).
final class SpatialModelManager: NSObject, ObservableObject, URLSessionDownloadDelegate {
    static let modelFileName = "htdemucs_6s_fp16weights.onnx"
    static let downloadURL = URL(string: "https://huggingface.co/StemSplitio/htdemucs-6s-onnx/resolve/main/htdemucs_6s_fp16weights.onnx")!
    static let minValidBytes: Int64 = 100_000_000

    @Published private(set) var isDownloaded = false
    @Published private(set) var isDownloading = false
    @Published private(set) var progress: Double = 0
    @Published private(set) var downloadedBytes: Int64 = 0
    @Published private(set) var totalBytes: Int64 = 136_400_000
    @Published private(set) var error: String?

    var onModelReady: (() -> Void)?
    var onModelDeleted: (() -> Void)?

    private var session: URLSession?
    private var task: URLSessionDownloadTask?
    private let delegateQueue: OperationQueue = {
        let q = OperationQueue()
        q.name = "ep.models.download"
        q.maxConcurrentOperationCount = 1
        return q
    }()

    static var modelsDirectory: URL {
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        return appSupport.appendingPathComponent("Epidaurus/Models", isDirectory: true)
    }

    static var modelURL: URL {
        modelsDirectory.appendingPathComponent(modelFileName)
    }

    var modelPath: String {
        isDownloaded ? Self.modelURL.path : ""
    }

    var runtimeSupported: Bool {
        MediaCore.upmixAIAvailable
    }

    override init() {
        super.init()
        refreshStatus()
    }

    func refreshStatus() {
        let path = Self.modelURL.path
        if let attrs = try? FileManager.default.attributesOfItem(atPath: path),
           let size = attrs[.size] as? Int64, size >= Self.minValidBytes {
            isDownloaded = true
        } else {
            isDownloaded = false
        }
    }

    func startDownload() {
        guard !isDownloading else { return }
        error = nil
        progress = 0
        downloadedBytes = 0
        isDownloading = true
        try? FileManager.default.createDirectory(at: Self.modelsDirectory, withIntermediateDirectories: true)
        let cfg = URLSessionConfiguration.default
        cfg.timeoutIntervalForRequest = 60
        cfg.timeoutIntervalForResource = 3600
        let s = URLSession(configuration: cfg, delegate: self, delegateQueue: delegateQueue)
        session = s
        let t = s.downloadTask(with: Self.downloadURL)
        task = t
        t.resume()
    }

    func cancelDownload() {
        let oldTask = task
        let oldSession = session
        task = nil
        session = nil
        oldTask?.cancel()
        oldSession?.invalidateAndCancel()
        isDownloading = false
        progress = 0
    }

    func deleteModel() {
        cancelDownload()
        try? FileManager.default.removeItem(at: Self.modelURL)
        isDownloaded = false
        onModelDeleted?()
    }

    // MARK: URLSessionDownloadDelegate

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask,
                    didWriteData bytesWritten: Int64, totalBytesWritten: Int64,
                    totalBytesExpectedToWrite: Int64) {
        DispatchQueue.main.async {
            guard downloadTask === self.task else { return }
            self.downloadedBytes = totalBytesWritten
            if totalBytesExpectedToWrite > 0 {
                self.totalBytes = totalBytesExpectedToWrite
                self.progress = min(1, Double(totalBytesWritten) / Double(totalBytesExpectedToWrite))
            }
        }
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask,
                    didFinishDownloadingTo location: URL) {
        // Runs on background `delegateQueue` so moving/verifying the 136 MB file
        // never blocks the main thread and `location` stays valid until this returns.
        let dst = Self.modelURL
        let staging = Self.modelsDirectory.appendingPathComponent(".\(Self.modelFileName).\(UUID().uuidString).tmp")
        var result: Result<Void, Error>
        do {
            if let http = downloadTask.response as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
                throw NSError(domain: "Epidaurus", code: http.statusCode,
                              userInfo: [NSLocalizedDescriptionKey: "Ошибка сервера при загрузке модели (HTTP \(http.statusCode))"])
            }
            try FileManager.default.createDirectory(at: Self.modelsDirectory, withIntermediateDirectories: true)
            let attrs = try FileManager.default.attributesOfItem(atPath: location.path)
            let size = (attrs[.size] as? Int64) ?? 0
            let expected = downloadTask.countOfBytesExpectedToReceive
            guard size >= Self.minValidBytes, (expected <= 0 || size == expected) else {
                throw NSError(domain: "Epidaurus", code: 10,
                              userInfo: [NSLocalizedDescriptionKey: "Файл модели загружен не полностью (\(size) байт)"])
            }
            // Move into target directory first, then atomically swap with `replaceItemAt`
            // so an existing valid model is never lost on partial copy/crash.
            try FileManager.default.moveItem(at: location, to: staging)
            if FileManager.default.fileExists(atPath: dst.path) {
                _ = try FileManager.default.replaceItemAt(dst, withItemAt: staging)
            } else {
                try FileManager.default.moveItem(at: staging, to: dst)
            }
            result = .success(())
        } catch {
            try? FileManager.default.removeItem(at: staging)
            result = .failure(error)
        }
        DispatchQueue.main.async {
            guard downloadTask === self.task else {
                // Download was cancelled/superseded while finalizing.
                session.invalidateAndCancel()
                return
            }
            switch result {
            case .success:
                self.isDownloading = false
                self.progress = 1
                self.error = nil
                self.isDownloaded = true
                self.onModelReady?()
            case .failure(let err):
                self.isDownloading = false
                self.error = err.localizedDescription
            }
            self.task = nil
            self.session?.finishTasksAndInvalidate()
            self.session = nil
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError err: Error?) {
        guard let err else { return }
        DispatchQueue.main.async {
            guard task === self.task else { return }
            if (err as NSError).code != NSURLErrorCancelled {
                self.error = err.localizedDescription
            }
            self.isDownloading = false
            self.task = nil
            self.session?.invalidateAndCancel()
            self.session = nil
        }
    }
}
