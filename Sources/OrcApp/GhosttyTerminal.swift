import AppKit
import SwiftUI
import CGhostty
import OrcKit

/// The embedded Ghostty app. Terminals use the user's Ghostty settings when Ghostty is installed, and
/// Orc's own defaults otherwise, then Orc's terminal settings file; the settings Orc's terminals depend on
/// come last.
@MainActor final class GhosttyEngine: ObservableObject {
    static let shared = GhosttyEngine()
    private(set) var app: ghostty_app_t?
    private var config: ghostty_config_t?
    private var appearanceObservation: NSKeyValueObservation?
    /// The configured `background-opacity`; below 1, a window showing a terminal must be translucent.
    @Published private(set) var backgroundOpacity: Double = 1
    /// The terminals' colors for the current appearance, which the window's colors follow.
    @Published private(set) var theme = TerminalTheme.ghosttyDefault

    /// Settings Orc's terminals depend on, applied over any user configuration. Terminals are replaced
    /// as sessions are selected, so closing one must not ask for confirmation, and a session's terminal
    /// runs `orc attach` rather than a shell.
    static let requiredSettings = "confirm-close-surface = false\nshell-integration = none\n"

    /// The user's Ghostty configuration files that exist, in the order Ghostty loads them; later
    /// files override earlier ones. Orc loads them itself because libghostty's default-file loader
    /// writes a template configuration into the user's Ghostty folder when there is none.
    nonisolated static func userConfigFiles() -> [URL] {
        let environment = ProcessInfo.processInfo.environment
        let home = environment["HOME"].flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0) } ?? FileManager.default.homeDirectoryForCurrentUser
        let xdg = environment["XDG_CONFIG_HOME"].flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0) }
            ?? home.appendingPathComponent(".config")
        let appSupport = home.appendingPathComponent("Library/Application Support/com.mitchellh.ghostty")
        return [xdg.appendingPathComponent("ghostty/config"), xdg.appendingPathComponent("ghostty/config.ghostty"),
                appSupport.appendingPathComponent("config"), appSupport.appendingPathComponent("config.ghostty")]
            .filter { FileManager.default.fileExists(atPath: $0.path) }
    }

    /// Whether the user has Ghostty, as an installed app or a configuration file.
    nonisolated static var usesGhosttySettings: Bool {
        NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.mitchellh.ghostty") != nil || !userConfigFiles().isEmpty
    }

    /// Orc's own terminal settings, in Ghostty's format, which apply over Ghostty's so Orc's terminals can
    /// differ from Ghostty's.
    nonisolated static var orcConfigFile: URL { Pairing.directory.appendingPathComponent("terminal.conf") }

    /// A finalized configuration: Ghostty's defaults and the user's Ghostty files, or Orc's bundled
    /// defaults, then Orc's terminal settings file, followed by `requiredSettings`.
    static func makeConfig(usingGhosttySettings: Bool = usesGhosttySettings) -> ghostty_config_t? {
        guard let config = ghostty_config_new() else { return nil }
        if usingGhosttySettings {
            for file in userConfigFiles() { file.path.withCString { ghostty_config_load_file(config, $0) } }
        } else if let url = Bundle.main.url(forResource: "terminal", withExtension: "conf") {
            url.path.withCString { ghostty_config_load_file(config, $0) }
        }
        ghostty_config_load_recursive_files(config)
        if FileManager.default.fileExists(atPath: orcConfigFile.path) {
            orcConfigFile.path.withCString { ghostty_config_load_file(config, $0) }
        }
        let required = FileManager.default.temporaryDirectory.appendingPathComponent("orc-ghostty-required-\(getpid()).conf")
        if (try? requiredSettings.write(to: required, atomically: true, encoding: .utf8)) != nil {
            required.path.withCString { ghostty_config_load_file(config, $0) }
            try? FileManager.default.removeItem(at: required)
        }
        ghostty_config_finalize(config)
        return config
    }

    private init() {
        if let resources = Bundle.main.resourceURL?.appendingPathComponent("ghostty"), FileManager.default.fileExists(atPath: resources.path) {
            setenv("GHOSTTY_RESOURCES_DIR", resources.path, 1)
        }
        guard ghostty_init(0, nil) == 0, let config = Self.makeConfig() else { return }
        self.config = config
        read(config)
        var runtime = ghostty_runtime_config_s()
        runtime.userdata = Unmanaged.passUnretained(self).toOpaque()
        runtime.wakeup_cb = { pointer in
            guard let pointer else { return }
            DispatchQueue.main.async {
                let engine = Unmanaged<GhosttyEngine>.fromOpaque(pointer).takeUnretainedValue()
                if let app = engine.app { ghostty_app_tick(app) }
            }
        }
        runtime.action_cb = { _, target, action in
            if action.tag == GHOSTTY_ACTION_MOUSE_OVER_LINK, target.tag == GHOSTTY_TARGET_SURFACE,
               let surface = target.target.surface, let pointer = ghostty_surface_userdata(surface) {
                let view = Unmanaged<GhosttyView>.fromOpaque(pointer).takeUnretainedValue()
                let link = action.action.mouse_over_link
                view.hoveredLink = link.len > 0 && link.url != nil
                    ? String(data: Data(bytes: link.url!, count: Int(link.len)), encoding: .utf8) : nil
                return true
            }
            if action.tag == GHOSTTY_ACTION_OPEN_URL, target.tag == GHOSTTY_TARGET_SURFACE,
               let surface = target.target.surface, let pointer = ghostty_surface_userdata(surface),
               let bytes = action.action.open_url.url,
               let value = String(data: Data(bytes: bytes, count: Int(action.action.open_url.len)), encoding: .utf8) {
                let view = Unmanaged<GhosttyView>.fromOpaque(pointer).takeUnretainedValue()
                return view.openMarkdownLink(value)
            }
            // The configuration resolved for the app's light or dark appearance, valid only during this call.
            if action.tag == GHOSTTY_ACTION_CONFIG_CHANGE, target.tag == GHOSTTY_TARGET_APP, let changed = action.action.config_change.config {
                let settings = GhosttyEngine.settings(of: changed)
                DispatchQueue.main.async { GhosttyEngine.shared.apply(settings) }
                return true
            }
            if action.tag == GHOSTTY_ACTION_RELOAD_CONFIG {
                // A soft reload follows a color scheme change; a full one rereads the configuration files.
                let soft = action.action.reload_config.soft
                DispatchQueue.main.async { if soft { GhosttyEngine.shared.applyConfig() } else { GhosttyEngine.shared.reload() } }
                return true
            }
            // Ghostty still notes in the terminal that its program exited.
            if action.tag == GHOSTTY_ACTION_SHOW_CHILD_EXITED, target.tag == GHOSTTY_TARGET_SURFACE,
               let surface = target.target.surface, let pointer = ghostty_surface_userdata(surface) {
                let view = Unmanaged<GhosttyView>.fromOpaque(pointer).takeUnretainedValue()
                let ran = action.action.child_exited.timetime_ms
                DispatchQueue.main.async { [weak view] in view?.onExit?(ran) }
                return false
            }
            // Window-management actions belong to the session manager; the surface handles terminal actions.
            return action.tag == GHOSTTY_ACTION_SET_TITLE || action.tag == GHOSTTY_ACTION_PWD || action.tag == GHOSTTY_ACTION_CELL_SIZE
        }
        runtime.read_clipboard_cb = { pointer, _, state in
            guard let pointer else { return false }
            let view = Unmanaged<GhosttyView>.fromOpaque(pointer).takeUnretainedValue()
            guard let surface = view.surface else { return false }
            let text = NSPasteboard.general.string(forType: .string) ?? ""
            text.withCString { ghostty_surface_complete_clipboard_request(surface, $0, state, false) }
            return true
        }
        runtime.confirm_read_clipboard_cb = { pointer, text, state, _ in
            guard let pointer, let text else { return }
            let view = Unmanaged<GhosttyView>.fromOpaque(pointer).takeUnretainedValue()
            guard let surface = view.surface else { return }
            // Confirm requested terminal pastes through AppKit's normal alert.
            let alert = NSAlert(); alert.messageText = "Paste into this session?"
            alert.informativeText = "The terminal requested clipboard text."
            alert.addButton(withTitle: "Paste"); alert.addButton(withTitle: "Cancel")
            if alert.runModal() == .alertFirstButtonReturn { ghostty_surface_complete_clipboard_request(surface, text, state, true) }
            else { "".withCString { ghostty_surface_complete_clipboard_request(surface, $0, state, true) } }
        }
        runtime.write_clipboard_cb = { _, _, contents, count, _ in
            guard let contents, count > 0, let text = contents[0].data else { return }
            NSPasteboard.general.clearContents(); NSPasteboard.general.setString(String(cString: text), forType: .string)
        }
        runtime.close_surface_cb = { pointer, _ in
            guard let pointer else { return }
            let view = Unmanaged<GhosttyView>.fromOpaque(pointer).takeUnretainedValue()
            DispatchQueue.main.async { [weak view] in view?.detach(); view?.onClose?() }
        }
        app = ghostty_app_new(&runtime, config)
        applyColorScheme()
        appearanceObservation = NSApplication.shared.observe(\.effectiveAppearance) { _, _ in
            DispatchQueue.main.async { GhosttyEngine.shared.applyColorScheme() }
        }
    }

    /// Follows the system appearance, for a theme with light and dark variants.
    func applyColorScheme() {
        guard let app else { return }
        let dark = NSApplication.shared.effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
        ghostty_app_set_color_scheme(app, dark ? GHOSTTY_COLOR_SCHEME_DARK : GHOSTTY_COLOR_SCHEME_LIGHT)
        applyConfig()
    }

    /// Gives the app its configuration resolved for the current appearance. A terminal created from an
    /// unresolved light/dark configuration rebuilds it from the files and loses the command it was
    /// given (Ghostty 1.3.1), so new terminals must start from the resolved one.
    func applyConfig() {
        guard let app, let config else { return }
        ghostty_app_update_config(app, config)
    }

    /// The settings the window follows.
    struct WindowSettings { var backgroundOpacity: Double; var theme: TerminalTheme }

    nonisolated static func settings(of config: ghostty_config_t) -> WindowSettings {
        var opacity: Double = 1
        if !ghostty_config_get(config, &opacity, "background-opacity", UInt("background-opacity".utf8.count)) { opacity = 1 }
        var background = ghostty_config_color_s(), foreground = ghostty_config_color_s()
        let theme = ghostty_config_get(config, &background, "background", UInt("background".utf8.count))
            && ghostty_config_get(config, &foreground, "foreground", UInt("foreground".utf8.count))
            ? TerminalTheme(background: .init(background), foreground: .init(foreground)) : .ghosttyDefault
        return WindowSettings(backgroundOpacity: opacity, theme: theme)
    }

    private func read(_ config: ghostty_config_t) { apply(Self.settings(of: config)) }

    private func apply(_ settings: WindowSettings) {
        if backgroundOpacity != settings.backgroundOpacity { backgroundOpacity = settings.backgroundOpacity }
        if theme != settings.theme { theme = settings.theme }
    }

    /// Gives `window` the terminal theme's appearance and background. The window is translucent, with the
    /// configured background blur, while it shows a terminal and the background opacity is below 1; otherwise
    /// opaque. libghostty draws the terminal's translucent background itself, so the rest of the window must
    /// draw its own.
    func applyWindowBackground(_ window: NSWindow, showingTerminal: Bool) {
        let appearance = NSAppearance(named: theme.isDark ? .darkAqua : .aqua)
        if window.appearance?.name != appearance?.name { window.appearance = appearance }
        let translucent = showingTerminal && backgroundOpacity < 1
        // A fully clear window stops receiving clicks in its clear areas.
        let color = translucent ? NSColor.white.withAlphaComponent(0.001) : theme.background.nsColor
        if window.isOpaque == translucent { window.isOpaque = !translucent }
        if window.backgroundColor != color { window.backgroundColor = color }
        if translucent, let app { ghostty_set_window_background_blur(app, Unmanaged.passUnretained(window).toOpaque()) }
    }

    /// Reads the configuration again, from the user's Ghostty files or Orc's defaults and Orc's terminal settings.
    func reload(using replacement: ghostty_config_t? = nil) {
        guard let next = replacement ?? Self.makeConfig() else { return }
        let previous = config
        config = next
        read(next)
        applyConfig()
        applyColorScheme()
        if let previous { ghostty_config_free(previous) }
    }
}

/// The terminals of the most recently shown sessions, kept attached so switching back to one is
/// immediate and keeps its scrollback, scroll position and selection. Only the shown terminal draws.
@MainActor final class TerminalCache {
    static let limit = 10
    /// An `orc attach` that exits sooner did not connect, and would fail again if started again.
    static let reattachAfterMilliseconds: UInt64 = 1000
    let container = TerminalContainerView()
    private let makeTerminal: @MainActor (Session) -> GhosttyView
    private let isRunning: @MainActor (Session) async -> Bool
    private var terminals: [String: GhosttyView] = [:]
    /// Session handles, most recently shown first.
    private var recent: [String] = []

    var handles: [String] { recent }

    init(makeTerminal: @escaping @MainActor (Session) -> GhosttyView = { GhosttyView(session: $0) },
         isRunning: @escaping @MainActor (Session) async -> Bool = TerminalCache.runs) {
        self.makeTerminal = makeTerminal
        self.isRunning = isRunning
    }

    /// Whether the runtime still runs the process `session` was attached to.
    static func runs(_ session: Session) async -> Bool {
        guard let listing = try? await SessionService().list(hosts: session.host != nil) else { return false }
        return listing.terminals.contains {
            $0.handle == session.handle && $0.isReachable && (session.incarnationId == nil || $0.incarnationId == session.incarnationId)
        }
    }

    func terminal(for handle: String) -> GhosttyView? { terminals[handle] }

    func show(_ session: Session) {
        if let existing = terminals[session.handle], existing.isDetached { evict(session.handle) }
        let terminal = terminals[session.handle] ?? {
            let terminal = makeTerminal(session)
            terminal.onExit = { [weak self, weak terminal] ran in
                guard let self, let terminal else { return }
                Task { await self.reattach(session, replacing: terminal, ran: ran) }
            }
            terminals[session.handle] = terminal
            container.addSubview(terminal)
            return terminal
        }()
        terminal.setAccessibilityLabel("Terminal — \(session.name)")
        recent.removeAll { $0 == session.handle }
        recent.insert(session.handle, at: 0)
        container.show(terminal, of: session.handle)
        while recent.count > Self.limit, let oldest = recent.last { evict(oldest) }
    }

    /// Drops the terminals of sessions that no longer exist.
    func keep(_ sessions: [Session]) {
        let handles = Set(sessions.map(\.handle))
        for handle in recent where !handles.contains(handle) { evict(handle) }
    }

    /// Starts a session's terminal again when its `orc attach` exited while the session still runs, as when
    /// something killed it. A hidden terminal starts again when it is next shown.
    private func reattach(_ session: Session, replacing terminal: GhosttyView, ran: UInt64) async {
        guard ran >= Self.reattachAfterMilliseconds, terminals[session.handle] === terminal,
              await isRunning(session), terminals[session.handle] === terminal else { return }
        let shown = !terminal.isHidden
        evict(session.handle)
        if shown { show(session) }
    }

    private func evict(_ handle: String) {
        if let terminal = terminals.removeValue(forKey: handle) {
            terminal.detach()
            terminal.removeFromSuperview()
        }
        recent.removeAll { $0 == handle }
    }
}

/// Holds the cached terminals and sizes only the shown one, so a hidden terminal never resizes its
/// session, which another viewer may be sizing.
final class TerminalContainerView: NSView {
    private weak var shown: GhosttyView?
    private var shownHandle: String?

    /// Shows `terminal`, session `handle`'s. It takes the keyboard when it shows another session than before, or when
    /// nothing in the window has the keyboard, so it never takes it from the session's quick terminal.
    func show(_ terminal: GhosttyView, of handle: String) {
        for case let other as GhosttyView in subviews where other !== terminal { other.setShown(false) }
        let switched = shownHandle != handle
        shown = terminal
        shownHandle = handle
        terminal.frame = bounds
        terminal.setShown(true)
        if let window, switched || window.firstResponder == nil || window.firstResponder === window {
            window.makeFirstResponder(terminal)
        }
    }

    override func layout() {
        super.layout()
        shown?.frame = bounds
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if let shown, let window { window.makeFirstResponder(shown) }
    }
}

/// Shows the selected session's terminal from the cache. The cache outlives this view.
struct TerminalHost: NSViewRepresentable {
    let cache: TerminalCache
    let session: Session
    func makeNSView(context: Context) -> TerminalContainerView { cache.container }
    func updateNSView(_ view: TerminalContainerView, context: Context) { cache.show(session) }
    static func dismantleNSView(_ view: TerminalContainerView, coordinator: ()) {}
}

@MainActor final class GhosttyView: NSView, @preconcurrency NSTextInputClient {
    fileprivate var surface: ghostty_surface_t?
    private let session: Session
    private let commandOverride: String?
    /// The folder of a terminal that runs the user's shell rather than its session.
    private let shellDirectory: String?
    /// Called when the terminal's program has exited.
    var onClose: (() -> Void)?
    /// Called as soon as the terminal's program exits, with how long it ran in milliseconds.
    var onExit: ((UInt64) -> Void)?
    fileprivate var hoveredLink: String?
    private var markdownPress: (event: NSEvent, link: MarkdownFileLink)?
    private var marked = NSAttributedString(string: "")
    private var inputText: String?
    private var handlingKey = false
    private var tracking: NSTrackingArea?
    private var detached = false
    private var shown = true
    private var focused = false
    private var observers: [NSObjectProtocol] = []
    /// This terminal's viewer of its session, whose `orc attach` follows the runtime's viewport ownership.
    let viewerID = "orc-" + UUID().uuidString
    private lazy var viewReport = TerminalViewReport(handle: session.handle, viewer: viewerID) { [weak self] owner, device in
        self?.showOwner(owner ? nil : device)
    }
    private var presenceTimer: Timer?
    private var ownerNotice: NSButton?

    var isDetached: Bool { detached }

    /// A hidden terminal stays attached and keeps its scrollback, but stops drawing and loses focus.
    func setShown(_ shown: Bool) {
        let selected = shown && !self.shown
        self.shown = shown
        isHidden = !shown
        if !shown, let surface { ghostty_surface_set_focus(surface, false) }
        updateOcclusion()
        reportView(selected ? .strong : nil)
    }

    private func updateOcclusion() {
        guard let surface else { return }
        let visible = shown && (window?.occlusionState.contains(.visible) ?? false)
        ghostty_surface_set_occlusion(surface, visible)
        if visible { ghostty_surface_refresh(surface) }
    }

    /// On screen: selected, attached, and in a window that is not minimized, hidden or fully covered.
    private var onScreen: Bool {
        guard shown, !detached, surface != nil, let window else { return false }
        return window.occlusionState.contains(.visible) && !window.isMiniaturized && !NSApplication.shared.isHidden
    }

    /// Tells the runtime whether this terminal is on screen and what the person just did with it, so the session
    /// takes this terminal's size while the person is using it here.
    private func reportView(_ attention: TerminalViewReport.Attention? = nil) {
        // A terminal running another command than `orc attach` has no viewer.
        guard surface != nil, !detached, commandOverride == nil, shellDirectory == nil else { return }
        let onScreen = self.onScreen
        viewReport.report(shown: onScreen, attention: onScreen ? attention : nil)
        if !onScreen { showOwner(nil) }
    }

    /// Names the computer whose size the session has while this terminal shows it at that size.
    private func showOwner(_ device: String?) {
        guard let device, onScreen else { ownerNotice?.removeFromSuperview(); ownerNotice = nil; return }
        let title = "Sized for \(device) · click to fit here"
        if ownerNotice?.title == title { return }
        ownerNotice?.removeFromSuperview()
        let notice = NSButton(title: title, target: self, action: #selector(fitHere))
        notice.bezelStyle = .inline
        notice.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        notice.setAccessibilityLabel("This session is sized for \(device). Fit it to this window.")
        notice.sizeToFit()
        notice.frame.origin = NSPoint(x: max(8, bounds.width - notice.frame.width - 8), y: 8)
        notice.autoresizingMask = [.minXMargin, .maxYMargin]
        addSubview(notice)
        ownerNotice = notice
    }

    @objc private func fitHere() { reportView(.strong) }
    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    convenience init(session: Session, command: String? = nil) { self.init(session: session, command: command, shellDirectory: nil) }
    /// A terminal running the user's shell in `directory`, as Ghostty starts it, rather than attached to `session`.
    convenience init(session: Session, shellIn directory: String) { self.init(session: session, command: nil, shellDirectory: directory) }
    private init(session: Session, command: String?, shellDirectory: String?) {
        self.session = session; commandOverride = command; self.shellDirectory = shellDirectory
        super.init(frame: .zero)
        wantsLayer = true
        setAccessibilityElement(true)
        setAccessibilityRole(.textArea)
        setAccessibilityLabel("Terminal — \(session.name)")
        registerForDraggedTypes(TerminalFileDrop.types)
    }
    required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }
    func openMarkdownLink(_ value: String) -> Bool {
        guard let url = URL(string: value) else { return false }
        return MarkdownWindowController.open(url, relativeTo: URL(fileURLWithPath: session.worktreePath, isDirectory: true), host: session.host)
    }
    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        // A cached terminal leaves the window while no session is selected and returns with its surface.
        if surface != nil { updateOcclusion(); return }
        guard let window, !detached, let app = GhosttyEngine.shared.app else { return }
        var config = ghostty_surface_config_new()
        config.platform_tag = GHOSTTY_PLATFORM_MACOS
        config.platform.macos.nsview = Unmanaged.passUnretained(self).toOpaque()
        config.userdata = Unmanaged.passUnretained(self).toOpaque()
        config.scale_factor = window.backingScaleFactor
        // A shell closes as soon as it exits.
        config.wait_after_command = shellDirectory == nil
        let cli = Bundle.main.resourceURL?.appendingPathComponent("orc").path ?? "orc"
        // The native app owns navigation; its terminal stays bound to this session.
        // An embedded Ghostty PTY is not its parent process's Herdr pane.
        let command = shellDirectory != nil ? nil : commandOverride ?? ("/usr/bin/env -u HERDR_ENV -u HERDR_PANE_ID -u HERDR_BIN_PATH -u HERDR_SOCKET_PATH -u HERDR_AGENT "
            + shellQuote(cli) + " attach " + shellQuote(session.address) + " --no-session-switch --client-id " + shellQuote(viewerID) + " --viewport-ownership")
        (shellDirectory ?? FileManager.default.homeDirectoryForCurrentUser.path).withCString { directory in
            config.working_directory = directory
            if let command {
                command.withCString { config.command = $0; surface = ghostty_surface_new(app, &config) }
            } else {
                surface = ghostty_surface_new(app, &config)
            }
        }
        updateSize()
        updateAppearance()
        let center = NotificationCenter.default
        observers = [
            center.addObserver(forName: NSWindow.didChangeOcclusionStateNotification, object: window, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.updateOcclusion(); self?.reportView() }
            },
            // Bringing the window to the front, or Orc, is the person turning to this terminal.
            center.addObserver(forName: NSWindow.didBecomeKeyNotification, object: window, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.reportView(.strong) }
            },
            center.addObserver(forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.reportView(.strong) }
            }
        ] + [NSWindow.didMiniaturizeNotification, NSWindow.didDeminiaturizeNotification].map { name in
            center.addObserver(forName: name, object: window, queue: .main) { [weak self] _ in MainActor.assumeIsolated { self?.reportView() } }
        } + [NSApplication.didHideNotification, NSApplication.didUnhideNotification].map { name in
            center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in MainActor.assumeIsolated { self?.reportView() } }
        }
        // Using the Mac anywhere while this terminal is on screen is presence; an idle Mac reports nothing.
        presenceTimer = Timer.scheduledTimer(withTimeInterval: TerminalViewReport.presenceInterval, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.onScreen, TerminalViewReport.secondsSinceInput < TerminalViewReport.presenceInterval else { return }
                self.reportView(.presence)
            }
        }
        // A session's own terminal takes the keyboard when its container shows it.
        if shown, !(superview is TerminalContainerView) { window.makeFirstResponder(self) }
        reportView(shown ? .strong : nil)
    }
    func detach() {
        detached = true; markdownPress = nil; hoveredLink = nil
        observers.forEach { NotificationCenter.default.removeObserver($0) }; observers = []
        presenceTimer?.invalidate(); presenceTimer = nil
        showOwner(nil)
        if let surface { self.surface = nil; ghostty_surface_free(surface) }
    }
    override func layout() { super.layout(); updateSize() }
    override func viewDidEndLiveResize() { super.viewDidEndLiveResize(); reportView(.strong) }
    override func viewDidChangeBackingProperties() { super.viewDidChangeBackingProperties(); updateSize() }
    override func viewDidChangeEffectiveAppearance() { super.viewDidChangeEffectiveAppearance(); updateAppearance() }
    private func updateAppearance() {
        guard let surface else { return }
        ghostty_surface_set_color_scheme(surface, effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua ? GHOSTTY_COLOR_SCHEME_DARK : GHOSTTY_COLOR_SCHEME_LIGHT)
    }
    private func updateSize() {
        guard let surface else { return }
        let scale = window?.backingScaleFactor ?? 1
        ghostty_surface_set_content_scale(surface, scale, scale)
        ghostty_surface_set_size(surface, UInt32(max(1, bounds.width * scale)), UInt32(max(1, bounds.height * scale)))
        ghostty_surface_refresh(surface)
    }
    override func becomeFirstResponder() -> Bool {
        if let surface { ghostty_surface_set_focus(surface, true) }
        if let app = GhosttyEngine.shared.app { ghostty_app_set_focus(app, true) }
        if !focused, NSApplication.shared.isActive { reportView(.strong) }
        focused = true
        return true
    }
    override func resignFirstResponder() -> Bool {
        focused = false
        if let surface { ghostty_surface_set_focus(surface, false) }
        return true
    }
    private func mods(_ flags: NSEvent.ModifierFlags) -> ghostty_input_mods_e {
        var value: UInt32 = 0
        if flags.contains(.shift) { value |= GHOSTTY_MODS_SHIFT.rawValue }
        if flags.contains(.control) { value |= GHOSTTY_MODS_CTRL.rawValue }
        if flags.contains(.option) { value |= GHOSTTY_MODS_ALT.rawValue }
        if flags.contains(.command) { value |= GHOSTTY_MODS_SUPER.rawValue }
        if flags.contains(.capsLock) { value |= GHOSTTY_MODS_CAPS.rawValue }
        if flags.rawValue & UInt(NX_DEVICERSHIFTKEYMASK) != 0 { value |= GHOSTTY_MODS_SHIFT_RIGHT.rawValue }
        if flags.rawValue & UInt(NX_DEVICERCTLKEYMASK) != 0 { value |= GHOSTTY_MODS_CTRL_RIGHT.rawValue }
        if flags.rawValue & UInt(NX_DEVICERALTKEYMASK) != 0 { value |= GHOSTTY_MODS_ALT_RIGHT.rawValue }
        if flags.rawValue & UInt(NX_DEVICERCMDKEYMASK) != 0 { value |= GHOSTTY_MODS_SUPER_RIGHT.rawValue }
        return ghostty_input_mods_e(rawValue: value)
    }
    override func keyDown(with event: NSEvent) {
        guard let surface else { return }
        let translated = ghostty_surface_key_translation_mods(surface, mods(event.modifierFlags))
        var translationFlags = event.modifierFlags
        if translated.rawValue & GHOSTTY_MODS_ALT.rawValue == 0 { translationFlags.remove(.option) }
        let translationEvent: NSEvent
        if translationFlags == event.modifierFlags { translationEvent = event }
        else {
            translationEvent = NSEvent.keyEvent(with: event.type, location: event.locationInWindow,
                                                modifierFlags: translationFlags, timestamp: event.timestamp,
                                                windowNumber: event.windowNumber, context: nil,
                                                characters: event.characters(byApplyingModifiers: translationFlags) ?? "",
                                                charactersIgnoringModifiers: event.charactersIgnoringModifiers ?? "",
                                                isARepeat: event.isARepeat, keyCode: event.keyCode) ?? event
        }
        inputText = nil; handlingKey = true
        if !event.modifierFlags.contains(.control) && !event.modifierFlags.contains(.command) { interpretKeyEvents([translationEvent]) }
        handlingKey = false
        var key = ghostty_input_key_s()
        key.action = event.isARepeat ? GHOSTTY_ACTION_REPEAT : GHOSTTY_ACTION_PRESS
        key.mods = mods(event.modifierFlags)
        key.consumed_mods = mods(translationEvent.modifierFlags.subtracting([.control, .command]))
        key.keycode = UInt32(event.keyCode)
        key.composing = hasMarkedText()
        key.unshifted_codepoint = event.characters(byApplyingModifiers: [])?.unicodeScalars.first?.value ?? 0
        var text = inputText ?? (hasMarkedText() ? "" : translationEvent.characters ?? "")
        if text.unicodeScalars.count == 1, let scalar = text.unicodeScalars.first {
            if scalar.value < 0x20 { text = translationEvent.characters(byApplyingModifiers: translationEvent.modifierFlags.subtracting(.control)) ?? "" }
            else if (0xF700...0xF8FF).contains(scalar.value) { text = "" }
        }
        // Ghostty encodes control and function keys from the physical key and
        // modifiers. Text is only the printable result of layout/IME translation.
        if let first = text.utf8.first, first >= 0x20 {
            text.withCString { key.text = $0; _ = ghostty_surface_key(surface, key) }
        } else { _ = ghostty_surface_key(surface, key) }
    }
    override func keyUp(with event: NSEvent) {
        guard let surface else { return }; var key = ghostty_input_key_s()
        key.action = GHOSTTY_ACTION_RELEASE; key.mods = mods(event.modifierFlags); key.keycode = UInt32(event.keyCode)
        key.unshifted_codepoint = event.characters(byApplyingModifiers: [])?.unicodeScalars.first?.value ?? 0
        _ = ghostty_surface_key(surface, key)
    }
    override func flagsChanged(with event: NSEvent) {
        guard let surface, !hasMarkedText() else { return }
        let bit: UInt32
        let rightMask: UInt?
        switch event.keyCode {
        case 0x39: bit = GHOSTTY_MODS_CAPS.rawValue; rightMask = nil
        case 0x38: bit = GHOSTTY_MODS_SHIFT.rawValue; rightMask = nil
        case 0x3C: bit = GHOSTTY_MODS_SHIFT.rawValue; rightMask = UInt(NX_DEVICERSHIFTKEYMASK)
        case 0x3B: bit = GHOSTTY_MODS_CTRL.rawValue; rightMask = nil
        case 0x3E: bit = GHOSTTY_MODS_CTRL.rawValue; rightMask = UInt(NX_DEVICERCTLKEYMASK)
        case 0x3A: bit = GHOSTTY_MODS_ALT.rawValue; rightMask = nil
        case 0x3D: bit = GHOSTTY_MODS_ALT.rawValue; rightMask = UInt(NX_DEVICERALTKEYMASK)
        case 0x37: bit = GHOSTTY_MODS_SUPER.rawValue; rightMask = nil
        case 0x36: bit = GHOSTTY_MODS_SUPER.rawValue; rightMask = UInt(NX_DEVICERCMDKEYMASK)
        default: return
        }
        var key = ghostty_input_key_s()
        key.keycode = UInt32(event.keyCode)
        key.mods = mods(event.modifierFlags)
        let sidePressed = rightMask.map { event.modifierFlags.rawValue & $0 != 0 } ?? true
        let pressed = key.mods.rawValue & bit != 0 && sidePressed
        key.action = pressed ? GHOSTTY_ACTION_PRESS : GHOSTTY_ACTION_RELEASE
        _ = ghostty_surface_key(surface, key)
    }
    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard window?.firstResponder === self else { return super.performKeyEquivalent(with: event) }
        guard let surface, event.modifierFlags.contains(.command) else { return false }
        if event.charactersIgnoringModifiers == "c" { return binding("copy_to_clipboard", surface) }
        if event.charactersIgnoringModifiers == "v" { return binding("paste_from_clipboard", surface) }
        if event.charactersIgnoringModifiers == "a" { return binding("select_all", surface) }
        return false
    }
    private func binding(_ action: String, _ surface: ghostty_surface_t) -> Bool {
        action.withCString { ghostty_surface_binding_action(surface, $0, UInt(action.utf8.count)) }
    }
    @objc func copy(_ sender: Any?) { if let surface { _ = binding("copy_to_clipboard", surface) } }
    @objc func paste(_ sender: Any?) { if let surface { _ = binding("paste_from_clipboard", surface) } }
    override func selectAll(_ sender: Any?) { if let surface { _ = binding("select_all", surface) } }
    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        guard surface != nil, !detached, session.writable, TerminalFileDrop.accepts(sender.draggingPasteboard) else { return [] }
        return .copy
    }
    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        guard surface != nil, !detached, session.writable else { return false }
        let files: [DroppedFile]
        do { files = try TerminalFileDrop.load(sender.draggingPasteboard) } catch { showDropError(error); return false }
        window?.makeFirstResponder(self)
        // Another host's session gets copies saved there, which takes a moment.
        Task { @MainActor in
            do {
                for text in try await TerminalFileDrop.typed(files, host: session.host) {
                    if let surface { text.withCString { ghostty_surface_text(surface, $0, UInt(text.utf8.count)) } }
                }
            } catch { showDropError(error) }
        }
        return true
    }
    private func showDropError(_ error: Error) {
        let alert = NSAlert(); alert.messageText = "Could not drop files"
        alert.informativeText = error.localizedDescription
        if let window { alert.beginSheetModal(for: window) }
    }
    override func updateTrackingAreas() {
        super.updateTrackingAreas(); if let tracking { removeTrackingArea(tracking) }
        tracking = NSTrackingArea(rect: bounds, options: [.activeInKeyWindow, .mouseMoved, .mouseEnteredAndExited, .inVisibleRect], owner: self)
        addTrackingArea(tracking!)
    }
    override func mouseMoved(with event: NSEvent) {
        guard let surface else { return }; let point = convert(event.locationInWindow, from: nil)
        ghostty_surface_mouse_pos(surface, point.x, point.y, mods(event.modifierFlags))
    }
    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        reportView(.strong)
        markdownPress = nil
        if event.clickCount == 1, event.modifierFlags.intersection([.shift, .control, .option]).isEmpty,
           let link = markdownLink(at: event) {
            // Fullscreen applications can open links through their own mouse handler.
            // Hold the press until a click or drag determines who owns the gesture.
            markdownPress = (event, link)
            return
        }
        forwardMouseDown(event)
    }
    override func mouseUp(with event: NSEvent) {
        if let press = markdownPress {
            markdownPress = nil
            if markdownLink(at: event) == press.link {
                MarkdownWindowController.open(press.link)
            }
            return
        }
        mouseMoved(with: event)
        if let surface { _ = ghostty_surface_mouse_button(surface, GHOSTTY_MOUSE_RELEASE, GHOSTTY_MOUSE_LEFT, mods(event.modifierFlags)) }
    }
    override func mouseDragged(with event: NSEvent) {
        if let press = markdownPress {
            markdownPress = nil
            forwardMouseDown(press.event)
        }
        mouseMoved(with: event)
    }
    private func forwardMouseDown(_ event: NSEvent) {
        mouseMoved(with: event)
        if let surface { _ = ghostty_surface_mouse_button(surface, GHOSTTY_MOUSE_PRESS, GHOSTTY_MOUSE_LEFT, mods(event.modifierFlags)) }
    }
    private func markdownLink(at event: NSEvent) -> MarkdownFileLink? {
        guard let surface else { return nil }
        let point = convert(event.locationInWindow, from: nil)
        guard bounds.contains(point) else { return nil }
        // Shift bypasses application mouse capture; Command enables OSC 8 hit testing.
        // Restore the real modifiers before forwarding any terminal input.
        hoveredLink = nil
        // Leaving the viewport invalidates Ghostty's same-cell link cache.
        ghostty_surface_mouse_pos(surface, -1, -1, mods(event.modifierFlags))
        ghostty_surface_mouse_pos(surface, point.x, point.y, mods([.shift, .command]))
        let value = hoveredLink
        ghostty_surface_mouse_pos(surface, point.x, point.y, mods(event.modifierFlags))
        guard let value, let url = URL(string: value) else { return nil }
        return MarkdownFileLink(url, relativeTo: URL(fileURLWithPath: session.worktreePath, isDirectory: true), host: session.host)
    }
    override func scrollWheel(with event: NSEvent) {
        guard let surface else { return }
        reportView(.strong)
        ghostty_surface_mouse_scroll(surface, event.scrollingDeltaX, event.scrollingDeltaY, event.hasPreciseScrollingDeltas ? 1 : 0)
    }
    func hasMarkedText() -> Bool { marked.length > 0 }
    func markedRange() -> NSRange { NSRange(location: marked.length > 0 ? 0 : NSNotFound, length: marked.length) }
    func selectedRange() -> NSRange { NSRange(location: NSNotFound, length: 0) }
    func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {
        marked = (string as? NSAttributedString) ?? NSAttributedString(string: string as? String ?? "")
        if let surface { marked.string.withCString { ghostty_surface_preedit(surface, $0, UInt(marked.string.utf8.count)) } }
    }
    func unmarkText() { marked = NSAttributedString(string: ""); if let surface { ghostty_surface_preedit(surface, nil, 0) } }
    func validAttributesForMarkedText() -> [NSAttributedString.Key] { [] }
    func attributedSubstring(forProposedRange range: NSRange, actualRange: NSRangePointer?) -> NSAttributedString? { nil }
    func insertText(_ string: Any, replacementRange: NSRange) {
        let text = (string as? NSAttributedString)?.string ?? string as? String ?? ""
        unmarkText()
        if handlingKey { inputText = (inputText ?? "") + text }
        else if let surface { text.withCString { ghostty_surface_text(surface, $0, UInt(text.utf8.count)) } }
    }
    func characterIndex(for point: NSPoint) -> Int { 0 }
    func firstRect(forCharacterRange range: NSRange, actualRange: NSRangePointer?) -> NSRect {
        guard let surface, let window else { return .zero }
        var x = 0.0, y = 0.0, width = 0.0, height = 0.0
        ghostty_surface_ime_point(surface, &x, &y, &width, &height)
        return window.convertToScreen(convert(NSRect(x: x, y: y, width: width, height: height), to: nil))
    }
    override func doCommand(by selector: Selector) {}
}
