import AVFoundation
import Foundation

/// One parametric EQ band (AutoEQ notation).
struct EQBand {
    enum Kind { case lowShelf, peak, highShelf }
    let kind: Kind
    let freq: Float
    let gain: Float
    let q: Float

    static func pk(_ f: Float, _ g: Float, _ q: Float) -> EQBand { EQBand(kind: .peak, freq: f, gain: g, q: q) }
    static func ls(_ f: Float, _ g: Float, _ q: Float) -> EQBand { EQBand(kind: .lowShelf, freq: f, gain: g, q: q) }
    static func hs(_ f: Float, _ g: Float, _ q: Float) -> EQBand { EQBand(kind: .highShelf, freq: f, gain: g, q: q) }

    /// AVAudioUnitEQ wants bandwidth in octaves (RBJ digital definition), so
    /// the analogue Q → octaves conversion is corrected by sin(w0)/w0 — without
    /// it wide bands near Nyquist come out up to 2 dB off the AutoEQ curve.
    func octaves(sampleRate: Double) -> Float {
        let w0 = 2 * Double.pi * Double(freq) / sampleRate
        let warp = w0 > 0 && w0 < .pi ? sin(w0) / w0 : 1
        return Float(2 * asinh(1 / (2 * Double(q))) / log(2) * warp)
    }

    /// Magnitude (dB) of the RBJ biquad AutoEQ designs this band as.
    func response(at f: Double, sampleRate: Double = 48000) -> Double {
        let A = pow(10, Double(gain) / 40), w0 = 2 * Double.pi * Double(freq) / sampleRate
        let al = sin(w0) / (2 * Double(q)), c = cos(w0), sA = sqrt(A)
        let (b0, b1, b2, a0, a1, a2): (Double, Double, Double, Double, Double, Double)
        switch kind {
        case .peak:
            (b0, b1, b2, a0, a1, a2) = (1 + al * A, -2 * c, 1 - al * A, 1 + al / A, -2 * c, 1 - al / A)
        case .lowShelf:
            (b0, b1, b2) = (A * ((A + 1) - (A - 1) * c + 2 * sA * al), 2 * A * ((A - 1) - (A + 1) * c), A * ((A + 1) - (A - 1) * c - 2 * sA * al))
            (a0, a1, a2) = ((A + 1) + (A - 1) * c + 2 * sA * al, -2 * ((A - 1) + (A + 1) * c), (A + 1) + (A - 1) * c - 2 * sA * al)
        case .highShelf:
            (b0, b1, b2) = (A * ((A + 1) + (A - 1) * c + 2 * sA * al), -2 * A * ((A - 1) + (A + 1) * c), A * ((A + 1) + (A - 1) * c - 2 * sA * al))
            (a0, a1, a2) = ((A + 1) - (A - 1) * c + 2 * sA * al, 2 * ((A - 1) - (A + 1) * c), (A + 1) - (A - 1) * c - 2 * sA * al)
        }
        let w = 2 * Double.pi * f / sampleRate
        func mag(_ x0: Double, _ x1: Double, _ x2: Double) -> Double {
            let re = x0 + x1 * cos(w) + x2 * cos(2 * w), im = -(x1 * sin(w) + x2 * sin(2 * w))
            return (re * re + im * im).squareRoot()
        }
        return 20 * log10(mag(b0, b1, b2) / mag(a0, a1, a2))
    }

    /// Gain that keeps a correction curve as loud as no correction: minus its
    /// mean level over the band the ear judges loudness by (200 Hz–5 kHz).
    /// Peaks above 0 dBFS are left to the output limiter.
    static func loudnessMakeup(_ bands: [EQBand]) -> Float {
        guard !bands.isEmpty else { return 0 }
        let n = 40
        var sum = 0.0
        for i in 0..<n {
            let f = 200 * pow(25.0, Double(i) / Double(n - 1))
            sum += bands.reduce(0) { $0 + $1.response(at: f) }
        }
        return Float(max(-8, min(8, -sum / Double(n))))
    }

    /// User bass adjustment on top of a profile (Harman-style low shelf).
    static func bass(_ db: Float) -> EQBand { .ls(105, db, 0.7) }

    func apply(to b: AVAudioUnitEQFilterParameters, sampleRate: Double) {
        let nyquist = Float(sampleRate * 0.48)
        if nyquist <= 20 || freq >= nyquist {
            b.bypass = true
            return
        }
        b.bypass = false
        b.frequency = min(freq, nyquist)
        b.gain = gain
        switch kind {
        case .lowShelf: b.filterType = .lowShelf
        case .highShelf: b.filterType = .highShelf
        case .peak:
            b.filterType = .parametric
            b.bandwidth = octaves(sampleRate: sampleRate)
        }
    }
}

enum OutputKind: String, Codable {
    /// Headphones: objects and surround are rendered binaurally (HRTF).
    case headphones
    /// MacBook speakers: Apple's built-in-speaker spatialiser.
    case builtInSpeakers
    /// External speakers: channels go out as they are (or downmixed).
    case speakers
}

struct AudioProfile: Identifiable, Equatable {
    let id: String
    let name: String
    let detail: String
    let kind: OutputKind
    /// Headphone correction (AutoEQ, Harman over-ear target).
    let eq: [EQBand]
    /// AutoEQ's clipping-safe preamp (kept for reference; the player
    /// loudness-matches instead and relies on its limiter).
    let preamp: Float
    /// Extra output delay to compensate (seconds) on top of what macOS reports.
    let extraLatency: Double
    /// Default bass adjustment for this profile (dB, low shelf at 105 Hz).
    var defaultBass: Float = 0

    static func == (a: AudioProfile, b: AudioProfile) -> Bool { a.id == b.id }
}

enum Profiles {
    /// Sony WH-1000XM6 over Bluetooth. AutoEQ result for the Super Review
    /// measurement (Bluetooth connection), Harman over-ear target.
    static let xm6Bluetooth = AudioProfile(
        id: "xm6-bt",
        name: "Sony WH-1000XM6 · Bluetooth",
        detail: "HRTF для объектов Atmos + коррекция АЧХ по замеру XM6 (Bluetooth)",
        kind: .headphones,
        eq: [
            .ls(105, -8.3, 0.70), .pk(171, -4.9, 0.99), .pk(648, 2.5, 0.63), .pk(2499, -5.2, 1.50),
            .pk(5689, 4.1, 0.40), .hs(10000, 3.3, 0.70), .pk(4137, 1.3, 3.44), .pk(6747, -2.2, 3.84),
            .pk(1496, -1.5, 3.88), .pk(1151, 1.4, 4.07),
        ],
        preamp: -4.6,
        extraLatency: 0,
        // Super Review measured ~4.5 dB more bass than Kuulokenurkka; +4 dB
        // lands between the two labs instead of the most aggressive cut.
        defaultBass: 4)

    /// Sony WH-1000XM6 on the 3.5 mm cable (headphones powered on). AutoEQ
    /// result for the Super Review "analog cable" measurement.
    static let xm6Cable = AudioProfile(
        id: "xm6-aux",
        name: "Sony WH-1000XM6 · кабель (AUX)",
        detail: "HRTF для объектов Atmos + коррекция АЧХ по замеру XM6 через кабель",
        kind: .headphones,
        eq: [
            .ls(105, -1.5, 0.70), .pk(161, -7.5, 0.69), .pk(2143, 4.3, 3.66), .pk(1019, -5.3, 1.74),
            .pk(8308, 5.3, 0.21), .hs(10000, -1.5, 0.70), .pk(57, -2.0, 2.27), .pk(463, 1.5, 2.87),
            .pk(103, 1.7, 2.95), .pk(4339, 0.9, 3.49),
        ],
        preamp: -6.7,
        extraLatency: 0,
        defaultBass: 4)

    static let headphones = AudioProfile(
        id: "headphones", name: "Наушники", detail: "HRTF для объектов и многоканального звука, без коррекции",
        kind: .headphones, eq: [], preamp: 0, extraLatency: 0)

    static let builtIn = AudioProfile(
        id: "builtin", name: "Динамики Mac", detail: "Пространственный звук встроенных динамиков",
        kind: .builtInSpeakers, eq: [], preamp: 0, extraLatency: 0)

    static let speakers = AudioProfile(
        id: "speakers", name: "Колонки / ресивер", detail: "Каналы как есть; Atmos рендерится в 7.1.4",
        kind: .speakers, eq: [], preamp: 0, extraLatency: 0)

    static let all = [xm6Bluetooth, xm6Cable, headphones, builtIn, speakers]

    static func byID(_ id: String) -> AudioProfile? { all.first { $0.id == id } }

    /// Light correction for Apple's HRTF: measured diffuse-field response
    /// (36 directions, HRTFHQ) dips ~1.3 dB around 1.25 kHz and ~2.3 dB at
    /// 10 kHz; compensating keeps the timbre close to the stereo mix.
    static let hrtfCompensation: [EQBand] = [.pk(1250, 1.2, 1.4), .pk(10000, 2.0, 2.5), .hs(13000, 1.0, 0.7)]

    /// Pick a profile for an output device when the user has not chosen one.
    static func automatic(for d: OutputDevice) -> AudioProfile {
        let name = d.name.lowercased()
        if name.contains("wh-1000xm6") || name.contains("wh1000xm6") || name.contains("1000xm6") {
            return d.transport == .bluetooth ? xm6Bluetooth : xm6Cable
        }
        if d.transport == .builtIn {
            return d.isHeadphoneJack ? headphones : builtIn
        }
        if d.channels > 2 || d.transport == .hdmi || d.transport == .displayPort {
            return speakers
        }
        if d.transport == .bluetooth || d.transport == .usb {
            // Bluetooth/USB stereo devices are nearly always headphones.
            return headphones
        }
        return speakers
    }
}
