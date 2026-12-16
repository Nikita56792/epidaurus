import CoreAudio
import Foundation

/// The system default output device.
struct OutputDevice: Equatable {
    enum Transport { case builtIn, bluetooth, usb, hdmi, displayPort, airPlay, virtual, other }

    var id: AudioDeviceID = 0
    var uid = ""
    var name = ""
    var transport = Transport.other
    var channels = 2
    var sampleRate = 48000.0
    /// Built-in output currently routed to the headphone jack.
    var isHeadphoneJack = false
    /// Latency macOS reports for this device (seconds).
    var latency = 0.0

    var transportLabel: String {
        switch transport {
        case .builtIn: isHeadphoneJack ? "разъём 3,5 мм" : "встроенный"
        case .bluetooth: "Bluetooth"
        case .usb: "USB"
        case .hdmi: "HDMI"
        case .displayPort: "DisplayPort"
        case .airPlay: "AirPlay"
        case .virtual: "виртуальный"
        case .other: ""
        }
    }

    static func current() -> OutputDevice {
        var d = OutputDevice()
        var id = AudioDeviceID(0)
        guard get(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultOutputDevice, &id), id != 0 else {
            return d
        }
        d.id = id
        d.name = string(id, kAudioObjectPropertyName) ?? ""
        d.uid = string(id, kAudioDevicePropertyDeviceUID) ?? d.name
        var transport: UInt32 = 0
        _ = get(id, kAudioDevicePropertyTransportType, &transport)
        switch transport {
        case kAudioDeviceTransportTypeBuiltIn: d.transport = .builtIn
        case kAudioDeviceTransportTypeBluetooth, kAudioDeviceTransportTypeBluetoothLE: d.transport = .bluetooth
        case kAudioDeviceTransportTypeUSB: d.transport = .usb
        case kAudioDeviceTransportTypeHDMI: d.transport = .hdmi
        case kAudioDeviceTransportTypeDisplayPort: d.transport = .displayPort
        case kAudioDeviceTransportTypeAirPlay: d.transport = .airPlay
        case kAudioDeviceTransportTypeVirtual, kAudioDeviceTransportTypeAggregate: d.transport = .virtual
        default: d.transport = .other
        }
        if d.transport == .builtIn {
            var source: UInt32 = 0
            if get(id, kAudioDevicePropertyDataSource, &source, scope: kAudioObjectPropertyScopeOutput) {
                d.isHeadphoneJack = source == 0x6864_706E // 'hdpn'
            }
            let lower = d.name.lowercased()
            if lower.contains("headphone") || lower.contains("наушник") {
                d.isHeadphoneJack = true
            }
        }
        var rate = 0.0
        if get(id, kAudioDevicePropertyNominalSampleRate, &rate), rate > 0 { d.sampleRate = rate }
        d.channels = outputChannels(id)
        var lat: UInt32 = 0, safety: UInt32 = 0, bufFrames: UInt32 = 0
        _ = get(id, kAudioDevicePropertyLatency, &lat, scope: kAudioObjectPropertyScopeOutput)
        _ = get(id, kAudioDevicePropertySafetyOffset, &safety, scope: kAudioObjectPropertyScopeOutput)
        _ = get(id, kAudioDevicePropertyBufferFrameSize, &bufFrames, scope: kAudioObjectPropertyScopeOutput)
        let streamLat = outputStreamLatency(id)
        d.latency = Double(lat + safety + bufFrames + streamLat) / max(d.sampleRate, 1)
        return d
    }

    private static func get<T>(_ obj: AudioObjectID, _ sel: AudioObjectPropertySelector, _ value: inout T,
                               scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> Bool {
        var addr = AudioObjectPropertyAddress(mSelector: sel, mScope: scope, mElement: kAudioObjectPropertyElementMain)
        var size = UInt32(MemoryLayout<T>.size)
        return withUnsafeMutableBytes(of: &value) { buf in
            guard let base = buf.baseAddress else { return false }
            return AudioObjectGetPropertyData(obj, &addr, 0, nil, &size, base) == noErr
        }
    }

    private static func outputStreamLatency(_ id: AudioDeviceID) -> UInt32 {
        var addr = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyStreams,
                                              mScope: kAudioObjectPropertyScopeOutput, mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(id, &addr, 0, nil, &size) == noErr,
              size >= UInt32(MemoryLayout<AudioStreamID>.size) else { return 0 }
        let count = Int(size) / MemoryLayout<AudioStreamID>.size
        var streams = [AudioStreamID](repeating: 0, count: count)
        guard streams.withUnsafeMutableBytes({ buf in
            AudioObjectGetPropertyData(id, &addr, 0, nil, &size, buf.baseAddress!) == noErr
        }) else { return 0 }
        var maxLat: UInt32 = 0
        for s in streams {
            var sl: UInt32 = 0
            if get(s, kAudioStreamPropertyLatency, &sl) {
                maxLat = max(maxLat, sl)
            }
        }
        return maxLat
    }

    private static func string(_ obj: AudioObjectID, _ sel: AudioObjectPropertySelector) -> String? {
        var addr = AudioObjectPropertyAddress(mSelector: sel, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var value: Unmanaged<CFString>?
        var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        guard AudioObjectGetPropertyData(obj, &addr, 0, nil, &size, &value) == noErr, let v = value else { return nil }
        return v.takeRetainedValue() as String
    }

    private static func outputChannels(_ id: AudioDeviceID) -> Int {
        var addr = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyStreamConfiguration,
                                              mScope: kAudioObjectPropertyScopeOutput, mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(id, &addr, 0, nil, &size) == noErr,
              Int(size) >= MemoryLayout<AudioBufferList>.size else { return 2 }
        let raw = UnsafeMutableRawPointer.allocate(byteCount: Int(size), alignment: 16)
        defer { raw.deallocate() }
        guard AudioObjectGetPropertyData(id, &addr, 0, nil, &size, raw) == noErr else { return 2 }
        let list = UnsafeMutableAudioBufferListPointer(raw.bindMemory(to: AudioBufferList.self, capacity: 1))
        let n = list.reduce(0) { $0 + Int($1.mNumberChannels) }
        return n > 0 ? n : 2
    }
}

/// Calls `onChange` (main queue) when the default output device, routing,
/// sample rate, or channel layout changes.
final class OutputDeviceMonitor {
    var onChange: ((OutputDevice) -> Void)?
    private(set) var device = OutputDevice.current()
    private var deviceListener: AudioObjectPropertyListenerBlock?
    private var propListeners: [(AudioObjectPropertyAddress, AudioObjectPropertyListenerBlock)] = []
    private var watchedDevice: AudioDeviceID = 0
    private var pendingRefresh: DispatchWorkItem?

    init() {
        var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                                              mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in self?.refresh() }
        deviceListener = block
        AudioObjectAddPropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &addr, .main, block)
        watchDeviceProperties()
    }

    deinit {
        pendingRefresh?.cancel()
        if let l = deviceListener {
            var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                                                  mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
            AudioObjectRemovePropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &addr, .main, l)
        }
        removeDeviceListeners()
    }

    private func removeDeviceListeners() {
        guard watchedDevice != 0 else { return }
        for (var addr, block) in propListeners {
            AudioObjectRemovePropertyListenerBlock(watchedDevice, &addr, .main, block)
        }
        propListeners.removeAll()
        watchedDevice = 0
    }

    private func watchDeviceProperties() {
        removeDeviceListeners()
        guard device.id != 0 else { return }
        watchedDevice = device.id
        let selectors: [(AudioObjectPropertySelector, AudioObjectPropertyScope)] = [
            (kAudioDevicePropertyDataSource, kAudioObjectPropertyScopeOutput),
            (kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal),
            (kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyScopeOutput),
        ]
        for (sel, scope) in selectors {
            var addr = AudioObjectPropertyAddress(mSelector: sel, mScope: scope, mElement: kAudioObjectPropertyElementMain)
            let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in self?.refresh() }
            if AudioObjectAddPropertyListenerBlock(device.id, &addr, .main, block) == noErr {
                propListeners.append((addr, block))
            }
        }
    }

    /// Force an immediate refresh (e.g. on AVAudioEngineConfigurationChange).
    func refreshNow() {
        pendingRefresh?.cancel()
        pendingRefresh = nil
        let d = OutputDevice.current()
        guard d != device else { return }
        device = d
        watchDeviceProperties()
        onChange?(d)
    }

    private func refresh() {
        pendingRefresh?.cancel()
        let item = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.pendingRefresh = nil
            let d = OutputDevice.current()
            guard d != self.device else { return }
            self.device = d
            self.watchDeviceProperties()
            self.onChange?(d)
        }
        pendingRefresh = item
        // Bluetooth devices settle their format a moment after switching.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.3, execute: item)
    }
}
