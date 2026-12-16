import AppKit
import Combine
import SwiftUI
import UniformTypeIdentifiers

@main
enum Main {
    static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        app.delegate = delegate
        app.setActivationPolicy(.regular)
        app.run()
    }
}

final class PlayerWindow: NSWindow {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let player = PlayerController()
    private var playerWindow: PlayerWindow?
    private var welcomeWindow: NSWindow?
    private var settingsWindow: NSWindow?
    private var bag = Set<AnyCancellable>()
    private var keyMonitor: Any?
    private var scrollMonitor: Any?
    private var mouseMonitor: Any?
    private var pendingOpen: [URL] = []
    private var launched = false
    private var terminating = false

    // MARK: lifecycle

    func applicationWillFinishLaunching(_ notification: Notification) {
        NSWindow.allowsAutomaticWindowTabbing = false
        buildMenu()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        launched = true
        installMonitors()
        player.$controlsVisible.sink { [weak self] v in self?.setTitlebar(visible: v) }.store(in: &bag)
        player.$videoSize.removeDuplicates().sink { [weak self] s in
            DispatchQueue.main.async { self?.videoSizeChanged(s) }
        }.store(in: &bag)
        player.$aspectOverride.removeDuplicates().sink { [weak self] _ in
            DispatchQueue.main.async { self?.updateWindowAspect() }
        }.store(in: &bag)
        player.$title.sink { [weak self] t in self?.playerWindow?.title = t.isEmpty ? "Epidaurus" : t }.store(in: &bag)
        let args = CommandLine.arguments.dropFirst().filter { !$0.hasPrefix("-") }
        let urls = args.map { arg -> URL in
            if arg.contains("://"), let u = URL(string: arg) { return u }
            return URL(fileURLWithPath: arg)
        }
        if !urls.isEmpty || !pendingOpen.isEmpty {
            openMedia(pendingOpen + urls)
        } else {
            showWelcome()
        }
        NSApp.activate(ignoringOtherApps: true)
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        if launched { openMedia(urls) } else { pendingOpen += urls }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag { showWelcome() }
        return true
    }

    func applicationWillTerminate(_ notification: Notification) {
        terminating = true
        player.applicationWillTerminate()
    }

    // MARK: windows

    private func showWelcome() {
        if welcomeWindow == nil {
            let host = NSHostingController(rootView: WelcomeView(
                open: { [weak self] in self?.openDocument(nil) },
                openURL: { [weak self] in self?.openURLPanel(nil) },
                openTorrent: { [weak self] in self?.openTorrentPanel(nil) },
                openMedia: { [weak self] in self?.openMedia($0) }))
            let w = NSWindow(contentViewController: host)
            w.styleMask = [.titled, .closable, .fullSizeContentView]
            w.titlebarAppearsTransparent = true
            w.titleVisibility = .hidden
            w.isMovableByWindowBackground = true
            w.isReleasedWhenClosed = false
            w.center()
            welcomeWindow = w
        }
        welcomeWindow?.makeKeyAndOrderFront(nil)
    }

    private func ensurePlayerWindow() -> PlayerWindow {
        if let w = playerWindow { return w }
        let w = PlayerWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 540),
                             styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
                             backing: .buffered, defer: false)
        w.titlebarAppearsTransparent = true
        w.titleVisibility = .hidden
        w.backgroundColor = .black
        w.isReleasedWhenClosed = false
        w.collectionBehavior = [.fullScreenPrimary, .managed]
        w.minSize = NSSize(width: 480, height: 270)
        w.delegate = self
        w.acceptsMouseMovedEvents = true
        w.contentView = NSHostingView(rootView: PlayerView(player: player))
        w.center()
        w.setFrameAutosaveName("EpidaurusWindow")
        player.window = w
        playerWindow = w
        return w
    }

    func openMedia(_ urls: [URL]) {
        guard !urls.isEmpty else { return }
        // If only subtitle files were passed while no media is open, don't trap
        // the user on a blank player window.
        let allSubs = urls.allSatisfy { !TorrentSession.isTorrent($0) && PlayerController.subtitleExtensions.contains($0.pathExtension.lowercased()) }
        if allSubs && !player.hasMedia {
            return
        }
        let w = ensurePlayerWindow()
        welcomeWindow?.orderOut(nil)
        w.makeKeyAndOrderFront(nil)
        player.open(urls)
    }

    private func updateWindowAspect() {
        guard let w = playerWindow, let size = player.videoSize, size.width > 0, size.height > 0 else { return }
        let a = player.videoView.videoAspect
        guard a > 0, a.isFinite else { return }
        w.contentAspectRatio = NSSize(width: a * 1000, height: 1000)
    }

    private func setTitlebar(visible: Bool) {
        guard let w = playerWindow, let bar = w.standardWindowButton(.closeButton)?.superview?.superview else { return }
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = visible ? 0.15 : 0.35
            bar.animator().alphaValue = visible ? 1 : 0
        }
    }

    /// Fit the window to the video (IINA-like), keeping it on screen.
    private func videoSizeChanged(_ size: CGSize?) {
        guard let w = playerWindow, let size, size.width > 0, size.height > 0 else {
            playerWindow?.contentAspectRatio = .zero
            playerWindow?.resizeIncrements = NSSize(width: 1, height: 1)
            return
        }
        let rot = Int((player.rotation / 90).rounded()) % 2 != 0
        let video = rot ? CGSize(width: size.height, height: size.width) : size
        w.contentAspectRatio = video
        guard !w.styleMask.contains(.fullScreen) else { return }
        let screen = (w.screen ?? NSScreen.main)?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        var target = video
        if Prefs.resizeWindowToVideo {
            let maxW = screen.width * 0.8, maxH = screen.height * 0.8
            let scale = min(1, maxW / target.width, maxH / target.height)
            target = CGSize(width: target.width * scale, height: target.height * scale)
            if target.width < 640 {
                let candidateH = 640 * video.height / video.width
                if candidateH <= maxH {
                    target = CGSize(width: 640, height: candidateH)
                } else {
                    let s2 = min(maxW / video.width, maxH / video.height)
                    target = CGSize(width: video.width * s2, height: video.height * s2)
                }
            }
        } else {
            let cur = w.contentRect(forFrameRect: w.frame).size
            target = CGSize(width: cur.width, height: cur.width * video.height / video.width)
            if target.height > screen.height || target.width > screen.width {
                let scale = min(screen.width / target.width, screen.height / target.height)
                target = CGSize(width: target.width * scale, height: target.height * scale)
            }
        }
        var frame = w.frameRect(forContentRect: NSRect(origin: .zero, size: target))
        frame.origin = NSPoint(x: w.frame.midX - frame.width / 2, y: w.frame.midY - frame.height / 2)
        frame.origin.x = max(screen.minX, min(frame.origin.x, screen.maxX - frame.width))
        frame.origin.y = max(screen.minY, min(frame.origin.y, screen.maxY - frame.height))
        w.setFrame(frame, display: true, animate: true)
    }

    func windowWillClose(_ notification: Notification) {
        guard notification.object as? NSWindow === playerWindow else { return }
        NSCursor.setHiddenUntilMouseMoves(false)
        playerWindow = nil
        // Closing the player window / file exits the app completely instead of
        // keeping it alive in the background or reopening the welcome window.
        // Dispatch to the next runloop tick so AppKit finishes unwinding window close,
        // then `applicationWillTerminate` performs synchronous resume save + teardown.
        if !terminating {
            terminating = true
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }
    }

    func windowDidResignKey(_ notification: Notification) {
        guard notification.object as? NSWindow === playerWindow else { return }
        player.windowDidResignKey()
    }

    func windowDidMiniaturize(_ notification: Notification) {
        guard notification.object as? NSWindow === playerWindow else { return }
        player.updateRefresh()
    }

    func windowDidDeminiaturize(_ notification: Notification) {
        guard notification.object as? NSWindow === playerWindow else { return }
        player.updateRefresh()
    }

    func windowDidEnterFullScreen(_ notification: Notification) { player.setFullscreen(true) }
    func windowDidExitFullScreen(_ notification: Notification) { player.setFullscreen(false) }

    // MARK: input

    private func installMonitors() {
        keyMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] e in
            guard let self, NSApp.keyWindow === self.playerWindow else { return e }
            return self.handleKey(e) ? nil : e
        }
        mouseMonitor = NSEvent.addLocalMonitorForEvents(matching: .mouseMoved) { [weak self] e in
            guard let self, let w = self.playerWindow, e.window === w, self.player.hasMedia else { return e }
            let p = e.locationInWindow
            if w.contentView?.bounds.contains(p) == true {
                self.player.handleMouseMoved(at: p)
            }
            return e
        }
        scrollMonitor = NSEvent.addLocalMonitorForEvents(matching: .scrollWheel) { [weak self] e in
            guard let self, let w = self.playerWindow, e.window === w, self.player.hasMedia else { return e }
            let p = e.locationInWindow
            let content = w.contentView?.bounds ?? .zero
            if self.player.sidebar != nil, p.x > content.width - 320 { return e }
            if e.phase == .ended || e.phase == .cancelled {
                self.accumulatedSeek = 0
            }
            // Ignore trackpad inertial momentum so lifting fingers doesn't fire
            // a burst of redundant FFmpeg seeks or coasting volume.
            guard e.momentumPhase.isEmpty else { return nil }
            let dx = e.scrollingDeltaX, dy = e.scrollingDeltaY
            let k = e.hasPreciseScrollingDeltas ? 1.0 : 10.0
            if abs(dx) > abs(dy) {
                self.accumulatedSeek += dx * k * 0.1
                if abs(self.accumulatedSeek) >= 1 {
                    let step = self.accumulatedSeek.rounded(.towardZero)
                    self.accumulatedSeek -= step
                    self.player.seek(by: -step)
                }
            } else if dy != 0 {
                self.player.adjustVolume(dy * k * 0.002)
            }
            return nil
        }
    }

    private var accumulatedSeek = 0.0

    private func handleKey(_ e: NSEvent) -> Bool {
        let flags = e.modifierFlags.intersection([.command, .option, .control, .shift])
        // Never hijack Cmd / Ctrl / Option shortcuts.
        if flags.contains(.command) || flags.contains(.control) || flags.contains(.option) { return false }
        let shift = flags.contains(.shift)
        if e.keyCode == 53, player.errorMessage != nil {
            playerWindow?.performClose(nil)
            return true
        }
        guard player.hasMedia else { return false }
        // Match physical ANSI keyCodes so ALL shortcuts work identically on
        // Russian, English, and any other keyboard layout.
        switch e.keyCode {
        case 49: player.togglePlay() // Space
        case 123: player.seek(by: shift ? -1 : -5) // ←
        case 124: player.seek(by: shift ? 1 : 5) // →
        case 126: player.adjustVolume(0.05) // ↑
        case 125: player.adjustVolume(-0.05) // ↓
        case 53: // Esc
            if player.isFullscreen { playerWindow?.toggleFullScreen(nil) } else if player.sidebar != nil { player.sidebar = nil } else { return false }
        case 36: playerWindow?.toggleFullScreen(nil) // Return
        case 3: playerWindow?.toggleFullScreen(nil) // F / А
        case 46: player.toggleMute() // M / Ь
        case 1, 9: player.cycle(.subtitle) // S / Ы, V / М
        case 0: player.cycle(.audio) // A / Ф
        case 20 where shift: player.cycle(.audio) // # (Shift+3)
        case 47: player.stepFrame() // . / Ю
        case 43: player.stepBack() // , / Б
        case 33: player.setSpeed(player.speed - 0.1) // [ / Х
        case 30: player.setSpeed(player.speed + 0.1) // ] / Ъ
        case 42: player.setSpeed(1) // \
        case 34: player.sidebar = player.sidebar == .video ? nil : .video // I / Ш
        case 35: player.sidebar = player.sidebar == .playlist ? nil : .playlist // P / З
        case 4: player.setSpatial(!player.spatial) // H / Р
        case 32: player.cycleUpmixMode() // U / Г
        case 6: player.setSubDelay(player.subDelay - 0.1) // Z / Я
        case 7: player.setSubDelay(player.subDelay + 0.1) // X / Ч
        case 27: player.setAudioDelay(player.audioDelay - 0.02) // -
        case 24: player.setAudioDelay(player.audioDelay + 0.02) // = / +
        case 45: player.next() // N / Т
        case 11: player.previous() // B / И
        default: return false
        }
        player.revealControls()
        return true
    }

    // MARK: actions

    @objc func openDocument(_ sender: Any?) {
        let p = NSOpenPanel()
        p.allowsMultipleSelection = true
        p.canChooseDirectories = true
        p.allowedContentTypes = [.movie, .video, .audio, .audiovisualContent] +
            (PlayerController.mediaExtensions + ["torrent"]).compactMap { UTType(filenameExtension: $0) }
        p.allowsOtherFileTypes = true
        guard p.runModal() == .OK else { return }
        var urls: [URL] = []
        for u in p.urls {
            var dir: ObjCBool = false
            if FileManager.default.fileExists(atPath: u.path, isDirectory: &dir), dir.boolValue {
                let items = (try? FileManager.default.contentsOfDirectory(at: u, includingPropertiesForKeys: nil)) ?? []
                urls += items.filter { PlayerController.mediaExtensions.contains($0.pathExtension.lowercased()) }
                    .sorted { $0.lastPathComponent.localizedStandardCompare($1.lastPathComponent) == .orderedAscending }
            } else {
                urls.append(u)
            }
        }
        openMedia(urls)
    }

    @objc func openURLPanel(_ sender: Any?) {
        let a = NSAlert()
        a.messageText = "Открыть URL"
        a.informativeText = "HTTP(S), HLS (.m3u8), RTSP и другие потоки FFmpeg, а также magnet-ссылки и ссылки на .torrent."
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 380, height: 24))
        field.placeholderString = "https://…"
        if let raw = NSPasteboard.general.string(forType: .string)?.trimmingCharacters(in: .whitespacesAndNewlines),
           raw.contains("://") || raw.lowercased().hasPrefix("magnet:") { field.stringValue = raw }
        a.accessoryView = field
        a.addButton(withTitle: "Открыть")
        a.addButton(withTitle: "Отмена")
        a.window.initialFirstResponder = field
        guard a.runModal() == .alertFirstButtonReturn,
              let u = URL(string: field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)),
              u.scheme != nil else { return }
        openMedia([u])
    }

    /// Magnet link / .torrent URL (prefilled from the clipboard) or a .torrent file.
    @objc func openTorrentPanel(_ sender: Any?) {
        let a = NSAlert()
        a.messageText = "Открыть торрент"
        a.informativeText = "Вставьте magnet-ссылку или ссылку на .torrent либо выберите файл. Фильм начнёт играть, пока скачивается."
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 380, height: 24))
        field.placeholderString = "magnet:?xt=urn:btih:…"
        if let s = NSPasteboard.general.string(forType: .string)?.trimmingCharacters(in: .whitespacesAndNewlines),
           s.lowercased().hasPrefix("magnet:") || (s.lowercased().hasPrefix("http") && s.lowercased().contains(".torrent")) {
            field.stringValue = s
        }
        a.accessoryView = field
        a.addButton(withTitle: "Открыть")
        a.addButton(withTitle: "Файл .torrent…")
        a.addButton(withTitle: "Отмена")
        a.window.initialFirstResponder = field
        switch a.runModal() {
        case .alertFirstButtonReturn:
            let text = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            guard let u = URL(string: text), u.scheme != nil else { return }
            openMedia([u])
        case .alertSecondButtonReturn:
            let p = NSOpenPanel()
            p.allowedContentTypes = [UTType(filenameExtension: "torrent")].compactMap { $0 }
            p.allowsOtherFileTypes = true
            if p.runModal() == .OK, let u = p.url { openMedia([u]) }
        default:
            break
        }
    }

    @objc func loadSubtitles(_ sender: Any?) {
        let p = NSOpenPanel()
        p.allowedContentTypes = PlayerController.subtitleExtensions.compactMap { UTType(filenameExtension: $0) }
        p.allowsOtherFileTypes = true
        if p.runModal() == .OK, let u = p.url { player.addSubtitle(u) }
    }

    @objc func showSettings(_ sender: Any?) {
        if settingsWindow == nil {
            let w = NSWindow(contentViewController: NSHostingController(rootView: SettingsView()))
            w.title = "Настройки"
            w.styleMask = [.titled, .closable]
            w.isReleasedWhenClosed = false
            w.center()
            settingsWindow = w
        }
        settingsWindow?.makeKeyAndOrderFront(nil)
    }

    @objc func showWelcomeWindow(_ sender: Any?) { showWelcome() }

    // MARK: menu

    private func item(_ title: String, _ key: String = "", _ mods: NSEvent.ModifierFlags = [.command], _ block: @escaping () -> Void) -> NSMenuItem {
        let i = ClosureMenuItem(title: title, keyEquivalent: key, action: block)
        i.keyEquivalentModifierMask = mods
        // Player commands only work (and only claim their keys) while the
        // player window is in front, so plain-key shortcuts never steal typing.
        i.isEnabledCheck = { [weak self] in
            guard let self else { return false }
            return NSApp.keyWindow === self.playerWindow && self.player.hasMedia
        }
        return i
    }

    private func buildMenu() {
        let main = NSMenu()
        func top(_ title: String, _ items: [NSMenuItem]) -> NSMenu {
            let m = NSMenu(title: title)
            items.forEach { m.addItem($0) }
            let i = NSMenuItem()
            i.submenu = m
            main.addItem(i)
            return m
        }
        let p = player
        _ = top("Epidaurus", [
            NSMenuItem(title: "О программе Epidaurus", action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)), keyEquivalent: ""),
            .separator(),
            NSMenuItem(title: "Настройки…", action: #selector(showSettings(_:)), keyEquivalent: ","),
            .separator(),
            NSMenuItem(title: "Скрыть Epidaurus", action: #selector(NSApplication.hide(_:)), keyEquivalent: "h"),
            NSMenuItem(title: "Завершить Epidaurus", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q"),
        ])
        let recent = NSMenu(title: "Открыть недавние")
        recent.perform(NSSelectorFromString("_setMenuName:"), with: "NSRecentDocumentsMenu")
        let recentItem = NSMenuItem(title: "Открыть недавние", action: nil, keyEquivalent: "")
        recentItem.submenu = recent
        recent.addItem(NSMenuItem(title: "Очистить меню", action: #selector(NSDocumentController.clearRecentDocuments(_:)), keyEquivalent: ""))
        let openURL = NSMenuItem(title: "Открыть URL…", action: #selector(openURLPanel(_:)), keyEquivalent: "o")
        openURL.keyEquivalentModifierMask = [.command, .shift]
        _ = top("Файл", [
            NSMenuItem(title: "Открыть…", action: #selector(openDocument(_:)), keyEquivalent: "o"),
            openURL,
            NSMenuItem(title: "Открыть торрент…", action: #selector(openTorrentPanel(_:)), keyEquivalent: "t"),
            recentItem,
            .separator(),
            item("Загрузить субтитры…", "", []) { self.loadSubtitles(nil) },
            .separator(),
            NSMenuItem(title: "Окно приветствия", action: #selector(showWelcomeWindow(_:)), keyEquivalent: "1"),
            NSMenuItem(title: "Закрыть", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w"),
        ])
        _ = top("Правка", [
            NSMenuItem(title: "Копировать", action: #selector(NSText.copy(_:)), keyEquivalent: "c"),
            NSMenuItem(title: "Вставить", action: #selector(NSText.paste(_:)), keyEquivalent: "v"),
            NSMenuItem(title: "Выделить всё", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a"),
        ])
        _ = top("Воспроизведение", [
            item("Пауза / воспроизведение", " ", []) { p.togglePlay() },
            item("Следующий кадр", ".", []) { p.stepFrame() },
            item("Предыдущий кадр", ",", []) { p.stepBack() },
            .separator(),
            item("Вперёд 5 с", String(UnicodeScalar(NSRightArrowFunctionKey)!), []) { p.seek(by: 5) },
            item("Назад 5 с", String(UnicodeScalar(NSLeftArrowFunctionKey)!), []) { p.seek(by: -5) },
            item("В начало", String(UnicodeScalar(NSLeftArrowFunctionKey)!), [.command]) { p.seek(to: 0) },
            .separator(),
            item("Быстрее", "]", []) { p.setSpeed(p.speed + 0.1) },
            item("Медленнее", "[", []) { p.setSpeed(p.speed - 0.1) },
            item("Обычная скорость", "\\", []) { p.setSpeed(1) },
            .separator(),
            item("Следующий файл", "n", []) { p.next() },
            item("Предыдущий файл", "b", []) { p.previous() },
            item("Плейлист", "p", []) { p.sidebar = p.sidebar == .playlist ? nil : .playlist },
        ])
        _ = top("Видео", [
            item("Полноэкранный режим", "f", [.command, .control]) { p.window?.toggleFullScreen(nil) },
            item("Картинка в картинке", "p", [.command, .control]) { p.togglePictureInPicture() },
            item("Поверх всех окон", "t", [.command, .option]) {
                guard let w = p.window else { return }
                w.level = w.level == .floating ? .normal : .floating
                p.showOSD(w.level == .floating ? "Поверх всех окон" : "Обычное окно")
            },
            .separator(),
            item("Половинный размер", "0", [.command]) { self.scaleWindow(0.5) },
            item("Исходный размер", "1", [.command, .option]) { self.scaleWindow(1) },
            item("Двойной размер", "2", [.command]) { self.scaleWindow(2) },
            .separator(),
            item("Информация о видео", "i", []) { p.sidebar = p.sidebar == .video ? nil : .video },
        ])
        _ = top("Аудио", [
            item("Следующая аудиодорожка", "a", []) { p.cycle(.audio) },
            .separator(),
            item("Громче", String(UnicodeScalar(NSUpArrowFunctionKey)!), []) { p.adjustVolume(0.05) },
            item("Тише", String(UnicodeScalar(NSDownArrowFunctionKey)!), []) { p.adjustVolume(-0.05) },
            item("Без звука", "m", []) { p.toggleMute() },
            .separator(),
            item("Пространственный звук вкл/выкл", "h", []) { p.setSpatial(!p.spatial) },
            item("Стерео → 3D (цикл режимов)", "u", []) { p.cycleUpmixMode() },
            item("Звук раньше на 20 мс", "-", []) { p.setAudioDelay(p.audioDelay - 0.02) },
            item("Звук позже на 20 мс", "=", []) { p.setAudioDelay(p.audioDelay + 0.02) },
            .separator(),
            item("Наушники и звук…", "", []) { p.sidebar = .audio },
        ])
        _ = top("Субтитры", [
            item("Следующие субтитры", "s", []) { p.cycle(.subtitle) },
            item("Выключить субтитры", "", []) { p.disableSubtitles() },
            item("Загрузить файл…", "", []) { self.loadSubtitles(nil) },
            .separator(),
            item("Субтитры раньше на 0,1 с", "z", []) { p.setSubDelay(p.subDelay - 0.1) },
            item("Субтитры позже на 0,1 с", "x", []) { p.setSubDelay(p.subDelay + 0.1) },
            item("Крупнее", "=", [.command, .shift]) { p.subScale = min(2, p.subScale + 0.1) },
            item("Мельче", "-", [.command, .shift]) { p.subScale = max(0.5, p.subScale - 0.1) },
        ])
        let window = top("Окно", [
            NSMenuItem(title: "Свернуть", action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m"),
            NSMenuItem(title: "Масштаб", action: #selector(NSWindow.performZoom(_:)), keyEquivalent: ""),
        ])
        NSApp.windowsMenu = window
        NSApp.mainMenu = main
    }

    private func scaleWindow(_ k: Double) {
        guard let w = playerWindow, let s = player.videoSize, !w.styleMask.contains(.fullScreen) else { return }
        let rot = Int((player.rotation / 90).rounded()) % 2 != 0
        let video = rot ? CGSize(width: s.height, height: s.width) : s
        let scale = (w.screen?.backingScaleFactor ?? 2)
        var size = NSSize(width: video.width * k / scale, height: video.height * k / scale)
        let screen = (w.screen ?? NSScreen.main)?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        if size.width > screen.width || size.height > screen.height {
            let fit = min(screen.width / size.width, screen.height / size.height)
            size = NSSize(width: size.width * fit, height: size.height * fit)
        }
        var f = w.frameRect(forContentRect: NSRect(origin: .zero, size: size))
        f.origin = NSPoint(x: w.frame.midX - f.width / 2, y: w.frame.midY - f.height / 2)
        f.origin.x = max(screen.minX, min(f.origin.x, screen.maxX - f.width))
        f.origin.y = max(screen.minY, min(f.origin.y, screen.maxY - f.height))
        w.setFrame(f, display: true, animate: true)
    }
}

/// Menu item that runs a closure (keys shown in menus are handled by the
/// key monitor while the player window is key).
final class ClosureMenuItem: NSMenuItem, NSMenuItemValidation {
    private let block: () -> Void
    var isEnabledCheck: () -> Bool = { true }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool { isEnabledCheck() }

    init(title: String, keyEquivalent: String, action block: @escaping () -> Void) {
        self.block = block
        super.init(title: title, action: #selector(run), keyEquivalent: keyEquivalent)
        target = self
    }

    required init(coder: NSCoder) { fatalError() }

    @objc private func run() { block() }
}
