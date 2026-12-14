import SwiftUI
import AppKit
import OrcKit

@main struct OrcApplication: App {
    @NSApplicationDelegateAdaptor(OrcApplicationDelegate.self) private var appDelegate
    @StateObject private var model = SessionModel()
    @StateObject private var sidebarOrder = SessionSidebarModel()
    @StateObject private var usage = UsageModel()
    @StateObject private var briefs = BriefModel()
    @StateObject private var overviewAgents = OverviewAgents()
    @AppStorage("sidebarHidden") private var sidebarHidden = false
    @Environment(\.openWindow) private var openWindow
    init() { HostSelection.apply() }
    var body: some Scene {
        Window("Orc", id: "sessions") { SessionWindow(model: model, sidebarOrder: sidebarOrder, usage: usage, briefs: briefs) }
            // The sidebar and the terminal run to the top of the window, beside the window's buttons.
            .windowStyle(.hiddenTitleBar)
            .defaultSize(width: 1440, height: 936)
            .windowResizability(.contentMinSize)
            .commands {
                CommandGroup(replacing: .newItem) {
                    Button("New Session…") { model.revealWindow?(); model.showCreate = true }.keyboardShortcut("n")
                }
                CommandGroup(after: .newItem) {
                    Button("Quick Terminal") { model.revealWindow?(); model.quickTerminalRequest = UUID() }
                        .keyboardShortcut("j")
                        // A quick terminal runs on this Mac, in the folder of a session of this Mac.
                        .disabled(HostSelection.current != nil)
                    Button("Open…") { model.revealWindow?(); model.showOpen = true }.keyboardShortcut("k")
                    Button("Session Overview") { openWindow(id: "overview") }
                        .keyboardShortcut("o", modifiers: [.command, .shift])
                    Button("Add Project…") { model.revealWindow?(); model.showProject = true }
                    Button("Devices…") { model.revealWindow?(); model.devicesPane = .list }
                    Button("Refresh Sessions") { Task { await model.refresh() } }.keyboardShortcut("r")
                    Button("Reopen Closed Session") { model.revealWindow?(); Task { try? await model.reopenLatest() } }
                        .keyboardShortcut("t", modifiers: [.command, .shift]).disabled(model.closed.isEmpty)
                }
                CommandGroup(before: .sidebar) {
                    Button(sidebarHidden ? "Show Sidebar" : "Hide Sidebar") { sidebarHidden.toggle() }
                        .keyboardShortcut("s", modifiers: [.control, .command])
                }
                CommandMenu("Host") {
                    Picker("Host", selection: Binding(get: { HostSelection.current?.id ?? "" }, set: { id in
                        guard id != (HostSelection.current?.id ?? "") else { return }
                        HostSelection.switchTo(id.isEmpty ? nil : try? RemoteHosts.load(id))
                    })) {
                        Text("This Mac").tag("")
                        ForEach((try? RemoteHosts.list()) ?? []) { Text($0.name).tag($0.id) }
                    }
                    .pickerStyle(.inline)
                    Divider()
                    Button("Connect to a Mac…") { model.revealWindow?(); model.devicesPane = .connect }
                }
            }
        Window("Session Overview", id: "overview") { SessionOverviewView(model: model, briefs: briefs, usage: usage, agents: overviewAgents) }
            .defaultSize(width: 1120, height: 780)
            .windowResizability(.contentMinSize)
        Settings { SettingsView(model: model) }
    }
}

@MainActor final class OrcApplicationDelegate: NSObject, NSApplicationDelegate {
    override init() {
        super.init()
        _ = IdleNotifications.shared
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }
    func applicationDidFinishLaunching(_ notification: Notification) {
        IdleNotifications.shared.start()
    }
}

@MainActor final class SessionModel: ObservableObject {
    @Published var sessions: [Session] = [] {
        didSet { hierarchy = SessionHierarchy(sessions: sessions); regroup() }
    }
    private(set) var hierarchy = SessionHierarchy(sessions: [])
    @Published var workspaces: [Workspace] = [] { didSet { regroup() } }
    /// The other hosts' projects, for placing their sessions in this host's projects of the same name.
    @Published var hostProjects: [HostProject] = [] { didSet { regroup() } }
    /// Which project each session is in.
    @Published private(set) var projects = SessionProjects(sessions: [], workspaces: [])
    private func regroup() { projects = SessionProjects(sessions: sessions, workspaces: workspaces, hostProjects: hostProjects) }
    @Published var activities: [String: AgentActivity] = [:]
    @Published private(set) var unreadKeys: Set<String> = []
    @Published var selected: String?
    @Published var error: String?
    @Published var reviewError: String?
    @Published private(set) var mutes = SessionMutes()
    @Published var showCreate = false
    @Published var showProject = false
    /// The Devices sheet, open on this pane.
    @Published var devicesPane: DevicesView.Pane?
    @Published var showOpen = false
    @Published var connected = false
    @Published var loading = false
    @Published private(set) var notificationNavigation = UUID()
    struct AttachmentRequest: Equatable {
        let id = UUID()
        let handle: String
        let incarnation: String?
    }
    @Published var attachmentRequest: AttachmentRequest?
    /// Asks the session window to open the selected session's quick terminal, or to move the keyboard to or from it.
    @Published var quickTerminalRequest = UUID()
    /// Agent sessions closed in the last week, newest first.
    @Published private(set) var closed: [ClosedSession] = []
    @Published var reopeningAs: ClosedSession?
    let service = SessionService()
    private var closedListedFor: [String]?
    /// Whether the closed sessions have been listed, so names that are neither running nor recently closed are known.
    private var closedLoaded = false
    private var closedListedAt = Date.distantPast
    var revealWindow: (() -> Void)?
    private var reviewState = AgentReviewState()
    private var monitor: Task<Void, Never>?
    private var badgeCount: Int?
    private var badgeTask: Task<Void, Never>?
    /// The notifications already shown, kept across launches so reopening Orc shows only the ones that came while it was closed.
    private var notificationCursor: NotificationCursor? = UserDefaults.standard.data(forKey: HostSelection.defaultsKey("notificationCursor"))
        .flatMap { try? JSONDecoder().decode(NotificationCursor.self, from: $0) } {
        didSet {
            guard notificationCursor != oldValue else { return }
            UserDefaults.standard.set(try? JSONEncoder().encode(notificationCursor), forKey: HostSelection.defaultsKey("notificationCursor"))
        }
    }

    init(monitorSessions: Bool = true) {
        guard monitorSessions else { return }
        do { reviewState = try AgentReviewStore.load(); unreadKeys = reviewState.unreadKeys }
        catch { reviewError = "Could not load agent review state: \(error.localizedDescription)" }
        do { mutes = try SessionMuteStore.load() }
        catch { reviewError = "Could not load muted sessions: \(error.localizedDescription)" }
        IdleNotifications.shared.onSelect = { [weak self] target in
            Task { await self?.openNotification(target) }
        }
        monitor = Task { [weak self] in
            while !Task.isCancelled {
                await self?.refresh()
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }
    deinit { monitor?.cancel() }

    func requestAttachment(to session: Session) {
        attachmentRequest = AttachmentRequest(handle: session.handle, incarnation: session.incarnationId)
    }
    func takeAttachmentRequest() -> Session? {
        guard let request = attachmentRequest else { return nil }
        attachmentRequest = nil
        guard let session = sessions.first(where: { $0.id == request.handle }), session.connected,
              session.incarnationId == request.incarnation else {
            error = "This session is no longer available to attach."
            return nil
        }
        return session
    }

    private func openNotification(_ target: IdleNotifications.Target) async {
        notificationNavigation = UUID()
        let navigation = notificationNavigation
        revealWindow?()
        NSApplication.shared.activate(ignoringOtherApps: true)
        while loading { try? await Task.sleep(for: .milliseconds(50)) }
        await refresh()
        guard navigation == notificationNavigation else { return }
        guard let session = sessions.first(where: { $0.handle == target.handle }),
              target.incarnation == nil || session.incarnationId == target.incarnation else {
            error = "The session from that notification is no longer available."
            return
        }
        selected = session.handle
        revealWindow?()
    }
    func activity(for session: Session) -> AgentActivity {
        reviewState.activity(for: session, base: session.isReachable ? activities[session.handle] ?? .unknown : .offline)
    }
    func markRead(_ session: Session) {
        let previous = reviewState
        reviewState.markRead(session)
        if reviewState != previous { updateReviewState() }
    }
    private func updateReviewState() {
        unreadKeys = reviewState.unreadKeys
        updateDockBadge()
        do { try AgentReviewStore.save(reviewState); reviewError = nil }
        catch { reviewError = "Could not save agent review state: \(error.localizedDescription)" }
    }
    func isMuted(_ session: Session) -> Bool { mutes.isMuted(session.key) }
    func statusLabel(for session: Session) -> String {
        ([session.isMarkedWaiting ? "Waiting" : nil, isMuted(session) ? "Notifications muted" : nil].compactMap { $0 }
            + [activity(for: session).label]).joined(separator: " · ")
    }
    /// Marks an agent as waiting on something, or clears the mark. Marking it also marks its new output read: its
    /// person knows where it stands.
    func setWaiting(_ waiting: Bool, for session: Session) async throws {
        try await service.markWaiting(handle: session.address, waiting)
        if waiting { markRead(session) }
        // A listing already under way may have been made before the mark.
        while loading { try? await Task.sleep(for: .milliseconds(50)) }
        await refresh()
    }
    func setMuted(_ muted: Bool, for session: Session) {
        var updated = mutes
        updated.set(muted, for: session.key)
        saveMutes(updated)
    }
    /// Renames a session; its notes and its mute follow it.
    func rename(_ session: Session, to name: String) async throws {
        try await service.rename(handle: session.address, name: name)
        var updated = mutes
        updated.rename(session.key, to: Session.key(name: name.trimmingCharacters(in: .whitespacesAndNewlines), host: session.host))
        saveMutes(updated)
    }
    private func saveMutes(_ updated: SessionMutes) {
        guard updated != mutes else { return }
        mutes = updated
        updateDockBadge()
        do { try SessionMuteStore.save(mutes); reviewError = nil }
        catch { reviewError = "Could not save muted sessions: \(error.localizedDescription)" }
    }
    private func updateDockBadge() {
        // A muted session counts only while it shows a notification.
        let count = sessions.filter { activity(for: $0) == .notified || !isMuted($0) && activity(for: $0) == .unread }.count
        guard badgeCount != count else { return }
        badgeCount = count
        let previous = badgeTask
        badgeTask = Task {
            await previous?.value
            await IdleNotifications.shared.setBadgeCount(count)
        }
    }
    func refreshDockBadge() {
        badgeCount = nil
        updateDockBadge()
    }
    func refresh() async {
        guard !loading else { return }; loading = true; defer { loading = false }
        do {
            async let listing = service.list(hosts: true)
            async let spaces = service.workspaces()
            async let others = service.hostProjects()
            let result = try await listing
            async let activity = service.activities(for: result.terminals)
            workspaces = try await spaces
            hostProjects = (try? await others) ?? []
            connected = true
            sessions = result.terminals
            activities = await activity
            let previous = reviewState
            let completed = reviewState.update(sessions: sessions, activities: activities, pruneMissing: !result.truncated)
            if reviewState != previous { updateReviewState() }
            updateDockBadge()
            for session in mutes.unmuted(completed) {
                Task { await IdleNotifications.shared.postIdle(session) }
            }
            let pending = try? await service.notifications(after: notificationCursor)
            if let pending { notificationCursor = pending.cursor }
            for notification in pending?.notifications ?? [] {
                let session = sessions.first { $0.handle == notification.handle }
                if let session {
                    let previous = reviewState
                    reviewState.markNotified(session)
                    if reviewState != previous { updateReviewState() }
                }
                Task { await IdleNotifications.shared.postMessage(notification, from: session) }
            }
            await refreshClosed()
            if !result.truncated, closedLoaded {
                var pruned = mutes
                pruned.prune(keeping: Set(sessions.map(\.name) + closed.map(\.name)))
                saveMutes(pruned)
            }
            error = result.truncated ? "The runtime returned \(sessions.count) of \(result.totalCount) sessions." : nil
            if let selected, !sessions.contains(where: { $0.id == selected }) { self.selected = nil }
        } catch {
            connected = false
            self.error = error.localizedDescription
            activities = [:]
            let previous = reviewState
            reviewState.resetCycles()
            if reviewState != previous { updateReviewState() }
            updateDockBadge()
        }
    }
}

extension SessionModel {
    /// Lists closed sessions again when the running sessions change, and every 30 seconds for their ages.
    fileprivate func refreshClosed() async {
        let names = sessions.map(\.name).sorted()
        guard names != closedListedFor || Date().timeIntervalSince(closedListedAt) > 30 else { return }
        closedListedFor = names; closedListedAt = Date()
        if let listed = try? await service.closedSessions() { closed = listed; closedLoaded = true }
    }
    /// Reopens a closed agent session, resuming its conversation, and attaches to it.
    func reopen(_ session: ClosedSession, as name: String? = nil) async throws {
        let reopened = try await service.reopen(entry: session.entry, as: name)
        closedListedFor = nil
        await refresh()
        if let session = sessions.first(where: { $0.handle == reopened.handle }) { requestAttachment(to: session) }
    }
    /// Opens an agent conversation in a new session, or switches to the session that has it open, and attaches.
    func open(_ conversation: AgentConversation, as name: String? = nil) async throws {
        let opened = try await service.open(conversation: conversation.id, as: name)
        closedListedFor = nil
        await refresh()
        if let session = sessions.first(where: { $0.handle == opened.handle }) { requestAttachment(to: session) }
    }
    /// Ends the session and starts it again under its name, so its agent starts on its current version and continues
    /// its conversation. The restarted session stays selected if it was.
    func restart(_ session: Session) async throws {
        let handle = try await service.restart(handle: session.address)
        let wasSelected = selected == session.id
        await refresh()
        if wasSelected, let restarted = sessions.first(where: { $0.handle == handle }) {
            selected = restarted.id
            requestAttachment(to: restarted)
        }
    }
    /// Ends the session; an agent session joins the recently closed sessions.
    func close(_ session: Session) async throws {
        try await service.close(handle: session.address)
        closedListedFor = nil
        await refresh()
    }
    func reopenLatest() async throws {
        guard let latest = closed.first else { return }
        do { try await reopen(latest) } catch { reopeningAs = latest; throw error }
    }
}

/// What the session window shows in place of a terminal.
enum SessionPlaceholder: Equatable {
    /// Nothing until the first listing, so the window does not flash a state that the listing replaces.
    case loading
    case runtimeNotConnected, offline(Session), noProjects, noSessions, noSelection
}

struct SessionWindow: View {
    @ObservedObject var model: SessionModel
    @ObservedObject var sidebarOrder: SessionSidebarModel
    @ObservedObject var usage: UsageModel
    @ObservedObject var briefs: BriefModel
    @ObservedObject private var notifications = IdleNotifications.shared
    @ObservedObject private var ghostty = GhosttyEngine.shared
    @Environment(\.openWindow) private var openWindow
    @Environment(\.controlActiveState) private var controlActiveState
    @StateObject private var durableChat = DurableChatModel()
    /// Projects whose sidebar sections are collapsed, by project id, one per line.
    @AppStorage(HostSelection.defaultsKey("collapsedSidebarProjects")) private var collapsedProjectsStorage = ""
    @State private var renamingSession: Session?
    @State private var closingSession: Session?
    @State private var closeError: String?
    /// A working agent's session waiting on confirmation to restart.
    @State private var restartingSession: Session?
    @State private var restartError: String?
    @State private var waitingError: String?
    @State private var creatingChildOf: Session?
    @State private var collapsedParents: Set<String> = []
    @State private var terminals = TerminalCache()
    @StateObject private var quickTerminals = QuickTerminals()
    @AppStorage("sidebarHidden") private var sidebarHidden = false
    /// Whether the sidebar is in place rather than slid out to the left; it slides when `sidebarHidden` changes.
    @State private var sidebarShown = !UserDefaults.standard.bool(forKey: "sidebarHidden")
    /// Whether the terminal sits beside the sidebar. The terminal resizes once per slide, never during it: it widens
    /// before the sidebar slides out and narrows after the sidebar has slid in over it.
    @State private var terminalBesideSidebar = !UserDefaults.standard.bool(forKey: "sidebarHidden")
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    static let sidebarWidth: CGFloat = 260
    /// The height of the row at the top of the sidebar and of the terminal: the title bar's, so the row's buttons
    /// are level with the window's buttons.
    static let headerHeight: CGFloat = 28
    /// The room the window's close, minimize and zoom buttons take at the start of the top row.
    static let windowButtonsWidth: CGFloat = 72
    private var theme: TerminalTheme { ghostty.theme }
    var selected: Session? { model.sessions.first { $0.id == model.selected } }
    /// Whether the selected session is a durable agent, which shows a chat view unless the terminal is chosen.
    var selectedIsDurable: Bool { selected?.agentIdentity == "durable" }
    /// Whether the selected session's terminal is showing.
    var showsTerminal: Bool { selected.map { model.connected && $0.isReachable } ?? false }
    /// What shows in place of the terminal, or nil while the selected session's terminal shows.
    var placeholder: SessionPlaceholder? {
        if showsTerminal { return nil }
        if !model.connected { return selected != nil || model.error != nil ? .runtimeNotConnected : .loading }
        if let selected { return .offline(selected) }
        if model.workspaces.isEmpty { return .noProjects }
        return model.sessions.isEmpty ? .noSessions : .noSelection
    }
    var hierarchy: SessionHierarchy { model.hierarchy }
    var sections: [SessionSidebarSection] {
        sidebarOrder.order.sections(of: model.sessions, projects: model.projects, collapsed: collapsedParents)
    }
    private var collapsedProjects: Binding<Set<String>> {
        Binding(get: { Set(collapsedProjectsStorage.split(separator: "\n").map(String.init)) },
                set: { collapsedProjectsStorage = $0.sorted().joined(separator: "\n") })
    }
    var body: some View {
        VStack(spacing: 0) {
            ZStack(alignment: .topLeading) {
                VStack(spacing: 0) {
                    detailHeader
                    detail.frame(maxWidth: .infinity, maxHeight: .infinity)
                        .overlay { if showsTerminal { quickTerminal } }
                }
                .background(theme.background.color)
                .padding(.leading, terminalBesideSidebar ? Self.sidebarWidth + 1 : 0)
                HStack(spacing: 0) {
                    sidebar.frame(width: Self.sidebarWidth)
                    theme.line.color.frame(width: 1)
                }
                .offset(x: sidebarShown ? 0 : -(Self.sidebarWidth + 1))
                .allowsHitTesting(sidebarShown)
                .accessibilityHidden(!sidebarShown)
            }
            if let error = sidebarOrder.error ?? model.reviewError ?? model.error ?? notifications.warning {
                theme.line.color.frame(height: 1)
                HStack { Image(systemName: "exclamationmark.triangle"); Text(error).textSelection(.enabled); Spacer() }
                    .font(.callout).foregroundStyle(.orange).padding(12)
                    .background(theme.sidebar.color)
            }
        }
        .ignoresSafeArea(.container, edges: .top)
        .frame(minWidth: 900, minHeight: 440)
        .navigationTitle(HostSelection.current.map { "Orc — \($0.name)" } ?? "Orc")
        .background(TerminalWindowBackground(engine: ghostty, showingTerminal: showsTerminal).allowsHitTesting(false).accessibilityHidden(true))
        .sheet(isPresented: $model.showCreate) { CreateSessionView(model: model) }
        .sheet(isPresented: $model.showProject) { AddProjectView(model: model) }
        .sheet(item: $model.devicesPane) { pane in
            DevicesView(pane: pane, theme: GhosttyEngine.shared.theme, run: HostSelection.current == nil ? { command in
                let orc = Bundle.main.resourceURL?.appendingPathComponent("orc").path ?? "orc"
                let handle = try await model.service.run(name: command.sessionName, command: command.shellCommand(orc: orc))
                await model.refresh(); model.selected = handle; model.devicesPane = nil
            } : nil)
        }
        .sheet(item: $creatingChildOf) { CreateSessionView(model: model, parent: $0) }
        .sheet(item: $renamingSession) { RenameSessionView(model: model, session: $0) }
        .alert("Close “\(closingSession?.name ?? "")”?", isPresented: Binding(get: { closingSession != nil }, set: { if !$0 { closingSession = nil } }),
               presenting: closingSession) { session in
            Button("Close Session", role: .destructive) {
                Task {
                    do { try await model.close(session) }
                    catch { closeError = "Could not close \(session.name): \(error.localizedDescription)" }
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { session in
            Text(session.agentIdentity == nil ? "The terminal and everything running in it stop."
                                              : "The agent stops. You can reopen it from Recently Closed.")
        }
        .alert("Restart “\(restartingSession?.name ?? "")”?", isPresented: Binding(get: { restartingSession != nil }, set: { if !$0 { restartingSession = nil } }),
               presenting: restartingSession) { session in
            Button("Restart Session") { restart(session) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("The agent is working. Restarting stops its current turn; it then continues its conversation.")
        }
        .alert("Could Not Restart Session", isPresented: Binding(get: { restartError != nil }, set: { if !$0 { restartError = nil } })) {
            Button("OK") {}
        } message: { Text(restartError ?? "") }
        .alert("Could Not Close Session", isPresented: Binding(get: { closeError != nil }, set: { if !$0 { closeError = nil } })) {
            Button("OK") {}
        } message: { Text(closeError ?? "") }
        .alert("Could Not Change the Waiting Label", isPresented: Binding(get: { waitingError != nil }, set: { if !$0 { waitingError = nil } })) {
            Button("OK") {}
        } message: { Text(waitingError ?? "") }
        .sheet(item: $model.reopeningAs) { ReopenSessionView(model: model, closed: $0) }
        .sheet(isPresented: $model.showOpen) { OpenConversationView(model: model) }
        .onChange(of: model.selected) { _, _ in
            if let selected, let project = model.projects.project(of: selected), collapsedProjects.wrappedValue.contains(project.id) {
                collapsedProjects.wrappedValue.remove(project.id)
            }
            if let selected, let parent = hierarchy.parent(of: selected) { collapsedParents.remove(parent.id) }
            markVisibleOutputRead()
        }
        .onAppear {
            model.revealWindow = { openWindow(id: "sessions") }
            openRequestedAttachment()
        }
        .onChange(of: model.attachmentRequest) { _, _ in openRequestedAttachment() }
        .onChange(of: sidebarHidden) { _, hidden in slideSidebar(hidden: hidden) }
        .onChange(of: controlActiveState) { _, _ in markVisibleOutputRead() }
        .onChange(of: model.unreadKeys) { _, _ in markVisibleOutputRead() }
        .onChange(of: showsTerminal) { _, _ in markVisibleOutputRead() }
        .onChange(of: model.sessions) { _, sessions in terminals.keep(sessions); quickTerminals.keep(sessions) }
        .onChange(of: model.quickTerminalRequest) { _, _ in openQuickTerminal(toggle: true) }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            markVisibleOutputRead()
            Task { await notifications.refreshSettings(); model.refreshDockBadge() }
        }
        .onReceive(NSWorkspace.shared.notificationCenter.publisher(for: NSWorkspace.didActivateApplicationNotification)) { _ in markVisibleOutputRead() }
    }
    private var sidebar: some View {
        VStack(spacing: 0) {
            HStack(spacing: 4) {
                sidebarToggle
                Spacer(minLength: 0)
                ChromeButton(title: "Session Overview", systemImage: "square.grid.2x2", shortcut: "⇧⌘O") { openWindow(id: "overview") }
                    .accessibilityIdentifier("session-overview")
                ChromeButton(title: "New Session", systemImage: "plus", shortcut: "⌘N") { model.showCreate = true }
            }
            .padding(.leading, Self.windowButtonsWidth).padding(.trailing, 10)
            .frame(height: Self.headerHeight)
            SessionSidebarList(organization: sidebarOrder, sections: sections, collapsedProjects: collapsedProjects,
                               selection: $model.selected) { section, row in
                sessionRow(row.session, name: section.hierarchy.displayName(for: row.session),
                           hasChildren: row.hasChildren, isChild: row.parentID != nil)
            }
            // A list whose top meets the title bar's edge extends up under the title bar, over the row above, and
            // takes its buttons' clicks.
            .padding(.top, 1)
            HStack(spacing: 8) {
                UsageRings(model: usage)
                // The count is left out when the usage rings leave no room for it.
                ViewThatFits(in: .horizontal) {
                    Text("\(model.sessions.count) session\(model.sessions.count == 1 ? "" : "s")" + (HostSelection.current.map { " on \($0.name)" } ?? ""))
                        .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    Color.clear.frame(width: 0, height: 0)
                }
                Spacer(minLength: 0)
                if !model.closed.isEmpty { RecentlyClosedButton(model: model) }
                ChromeButton(title: "Devices", systemImage: "laptopcomputer.and.iphone") { model.devicesPane = .list }
            }.padding(.horizontal, 12).padding(.vertical, 8)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        // A translucent terminal makes the window clear; the sidebar keeps its own background.
        .background(theme.sidebar.color)
    }
    /// Hides or shows the sidebar, as View › Hide Sidebar (⌃⌘S) does; while it is hidden, the button is at the start of
    /// the terminal's top row.
    private var sidebarToggle: some View {
        ChromeButton(title: sidebarHidden ? "Show Sidebar" : "Hide Sidebar", systemImage: "sidebar.left", shortcut: "⌃⌘S") { sidebarHidden.toggle() }
    }
    private func slideSidebar(hidden: Bool) {
        let animation: Animation? = reduceMotion ? nil : .easeInOut(duration: 0.25)
        if hidden {
            terminalBesideSidebar = false
            withAnimation(animation) { sidebarShown = false }
        } else {
            withAnimation(animation) { sidebarShown = true } completion: {
                // A hide that started during the slide keeps the terminal wide.
                if !sidebarHidden { terminalBesideSidebar = true }
            }
        }
    }
    /// The selected session's program, name and status headline above its terminal.
    private var detailHeader: some View {
        HStack(spacing: 8) {
            if !terminalBesideSidebar { sidebarToggle }
            if let selected {
                ProgramTile(session: selected, size: 16)
                Text(selected.name).font(.system(size: 13, weight: .semibold)).lineLimit(1).truncationMode(.middle)
                    .layoutPriority(1)
                    .accessibilityAddTraits(.isHeader)
                if let headline = briefs.briefs[selected.key]?.brief?.headline ?? selected.programStatus?.text {
                    Text(headline).font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(1).help(headline)
                }
            }
            Spacer(minLength: 0)
            if let selected, HostSelection.current == nil {
                // A quick terminal is a shell on this Mac, in the session's folder.
                ChromeButton(title: "Quick Terminal", systemImage: "terminal", shortcut: "⌘J") { openQuickTerminal(toggle: false) }
                    .disabled(!showsTerminal || selected.host != nil)
                    .accessibilityIdentifier("quick-terminal")
            }
        }
        // While the sidebar is hidden, its toggle sits where the sidebar's own row has it.
        .padding(.leading, terminalBesideSidebar ? 14 : Self.windowButtonsWidth).padding(.trailing, 10)
        .frame(height: Self.headerHeight)
    }
    private func sessionRow(_ session: Session, name: String, hasChildren: Bool, isChild: Bool) -> some View {
        let row = SessionSidebarRow(session: session, name: name, activity: model.activity(for: session), muted: model.isMuted(session),
                                    waiting: session.isMarkedWaiting, headline: briefs.briefs[session.key]?.brief?.headline,
                                    isChild: isChild, childrenCollapsed: hasChildren ? collapsedParents.contains(session.id) : nil) {
            if !collapsedParents.insert(session.id).inserted { collapsedParents.remove(session.id) }
        }
        return row
        .accessibilityElement(children: hasChildren ? .contain : .combine)
        .accessibilityValue(model.statusLabel(for: session))
        .help("\(row.detail)\n\(model.statusLabel(for: session)) · Drag to reorder")
        .contextMenu {
            if session.agentIdentity != nil {
                let waiting = session.isMarkedWaiting
                Button(waiting ? "Clear Waiting" : "Mark as Waiting", systemImage: "hourglass") { setWaiting(!waiting, for: session) }
                    .help("Show that the agent waits on something to happen, until it next starts working")
            }
            if !isChild, session.host == nil, hierarchy.canCreateChild(of: session) {
                Button("Create Child…", systemImage: "plus") { creatingChildOf = session }
            }
            Button("Rename Session…", systemImage: "pencil") { renamingSession = session }
            if session.agentIdentity != nil {
                let muted = model.isMuted(session)
                Button(muted ? "Unmute Notifications" : "Mute Notifications", systemImage: muted ? "bell" : "bell.slash") {
                    model.setMuted(!muted, for: session)
                }
            }
            Button("Restart Session", systemImage: "arrow.clockwise") {
                if model.activity(for: session) == .active { restartingSession = session } else { restart(session) }
            }
            .help("End the session and start it again, so its agent starts on its current version and continues its conversation")
            Divider()
            Button("Close Session…", systemImage: "xmark.circle", role: .destructive) { closingSession = session }
        }
    }
    private func setWaiting(_ waiting: Bool, for session: Session) {
        Task {
            do { try await model.setWaiting(waiting, for: session) }
            catch { waitingError = "Could not \(waiting ? "mark" : "clear") \(session.name): \(error.localizedDescription)" }
        }
    }
    private func restart(_ session: Session) {
        Task {
            do { try await model.restart(session) }
            catch { restartError = "Could not restart \(session.name): \(error.localizedDescription)" }
        }
    }
    /// The selected session's terminal, or a placeholder in its place.
    private var detail: some View {
        Group {
            if let selected, showsTerminal {
                if selectedIsDurable {
                    DurableChatHost(session: selected, model: durableChat)
                } else {
                    TerminalHost(cache: terminals, session: selected)
                }
            } else {
                // Kept out of the title bar, where it would cover the row above.
                emptyState.frame(maxWidth: .infinity, maxHeight: .infinity).background(theme.background.color, ignoresSafeAreaEdges: [])
            }
        }
    }
    /// The selected session's quick terminal, over its terminal.
    @ViewBuilder private var quickTerminal: some View {
        if let selected, let panel = quickTerminals.panels[selected.handle] {
            GeometryReader { pane in
                QuickTerminalPanel(terminal: panel.terminal, frame: panel.frame, pane: pane.size, theme: theme,
                                   place: { quickTerminals.place(selected.handle, at: $0) },
                                   close: { quickTerminals.close(selected.handle) })
            }
            .id(selected.handle)
            // Closing it, or showing another session, gives the keyboard to the shown session's own terminal.
            .onDisappear { focusAgent() }
        }
    }
    /// Opens the selected session's quick terminal, or gives it the keyboard; with `toggle`, a quick terminal that has
    /// the keyboard gives it back to the session's own terminal.
    private func openQuickTerminal(toggle: Bool) {
        guard let selected, showsTerminal, HostSelection.current == nil else { return }
        guard let terminal = quickTerminals.terminal(for: selected.handle) else { quickTerminals.open(selected); return }
        if toggle, terminal.window?.firstResponder === terminal { focusAgent() } else { terminal.window?.makeFirstResponder(terminal) }
    }
    /// Gives the keyboard to the selected session's own terminal, or its Workbench.
    private func focusAgent() {
        guard let selected else { return }
        let view: NSView? = selectedIsDurable ? durableChat.webView : terminals.terminal(for: selected.handle)
        guard let view, !view.isHidden, let window = view.window else { return }
        window.makeFirstResponder(view)
    }
    @ViewBuilder private var emptyState: some View {
        switch placeholder {
        case .runtimeNotConnected:
            if let host = HostSelection.current {
                ContentUnavailableView("Can't Reach \(host.name)", systemImage: "bolt.horizontal.circle",
                                       description: Text("Orc keeps trying. \(host.name) must be awake, running Orc, and reachable at \(host.endpoint)."))
            } else {
                ContentUnavailableView("Runtime Not Connected", systemImage: "bolt.horizontal.circle",
                                       description: Text("Orc is reconnecting to the session runtime."))
            }
        case .offline(let session):
            if let host = session.host, session.hostOnline == false {
                ContentUnavailableView("\(host) Is Offline", systemImage: "bolt.horizontal.circle",
                                       description: Text("\(session.name) runs on \(host), which this Mac last heard from \(session.hostLastSeen.map { $0.formatted(.relative(presentation: .named)) } ?? "a while ago"). Orc shows it again when \(host) is back."))
            } else {
                ContentUnavailableView("Session Offline", systemImage: "bolt.horizontal.circle",
                                       description: Text("\(session.name) is not connected. Orc reconnects when it is available."))
            }
        case .noProjects:
            ContentUnavailableView {
                Label("No Projects", systemImage: "folder")
            } description: {
                Text("Add a project to start agents and terminals in it.")
            } actions: {
                Button("Add Project…") { model.showProject = true }
            }
        case .noSessions, .noSelection:
            ContentUnavailableView {
                Label(placeholder == .noSessions ? "No Sessions" : "No Session Selected", systemImage: "terminal")
            } description: {
                Text(placeholder == .noSessions ? "Start an agent or terminal in one of your projects, or open a previous conversation."
                                                : "Choose a session from the list, start a new one, or open a previous conversation.")
            } actions: {
                Button("New Session") { model.showCreate = true }
                Button("Open…") { model.showOpen = true }
            }
        case .loading, nil:
            Color.clear
        }
    }
    private func openRequestedAttachment() {
        guard let session = model.takeAttachmentRequest() else { return }
        model.selected = session.id
    }
    private func markVisibleOutputRead() {
        guard NSApplication.shared.isActive,
              NSWorkspace.shared.frontmostApplication?.processIdentifier == ProcessInfo.processInfo.processIdentifier,
              controlActiveState == .key, let session = selected, showsTerminal,
              model.unreadKeys.contains(session.handle) else { return }
        model.markRead(session)
    }
}

/// Makes the window translucent while it shows a terminal whose Ghostty settings ask for it.
struct TerminalWindowBackground: NSViewRepresentable {
    @ObservedObject var engine: GhosttyEngine
    let showingTerminal: Bool
    func makeNSView(context: Context) -> ApplyingView { ApplyingView() }
    func updateNSView(_ view: ApplyingView, context: Context) {
        view.showingTerminal = showingTerminal
        view.apply()
    }
    final class ApplyingView: NSView {
        var showingTerminal = false
        override func viewDidMoveToWindow() { super.viewDidMoveToWindow(); apply() }
        func apply() {
            guard let window else { return }
            GhosttyEngine.shared.applyWindowBackground(window, showingTerminal: showingTerminal)
        }
    }
}

struct CreateSessionView: View {
    @ObservedObject var model: SessionModel
    var parent: Session? = nil
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    /// `id:ID` for one of this Mac's projects, or `name:NAME` for a project only other hosts have.
    @State private var workspace = ""
    /// Where the session runs: empty for this Mac, or another host of its group that has the project.
    @State private var host = ""
    @State private var agent = "codex"
    @State private var customCommand = ""
    /// The project's optional MCP configs, and those turned on for this agent.
    @State private var mcpConfigs: [McpConfig] = []
    @State private var mcp: Set<String> = []
    @State private var creating = false
    @State private var showProject = false
    @State private var error: String?
    /// Codex, Claude and Pi can add a project's MCP servers; durable agents, Antigravity, terminals and custom commands cannot.
    private var takesMcp: Bool { ["codex", "claude", "pi"].contains(agent) }
    private var fullName: String {
        guard let parent else { return name.trimmingCharacters(in: .whitespacesAndNewlines) }
        return parent.name + "-" + name.trimmingCharacters(in: .whitespacesAndNewlines)
    }
    private var projectName: String? {
        if workspace.hasPrefix("name:") { return String(workspace.dropFirst(5)) }
        return model.workspaces.first { "id:" + $0.id == workspace }?.name
    }
    /// The other hosts' checkouts of the chosen project, which share its name.
    private var checkouts: [HostProject] {
        guard let projectName else { return [] }
        return model.hostProjects.filter { $0.displayName == projectName && $0.host != nil }
    }
    /// Projects only other hosts have.
    private var elsewhere: [String] {
        Set(model.hostProjects.compactMap(\.displayName)).subtracting(model.workspaces.map(\.name)).sorted { $0.localizedStandardCompare($1) == .orderedAscending }
    }
    /// The project folder and host the session starts in, once both are chosen.
    private var target: (worktree: String, host: String?)? {
        if host.isEmpty { return workspace.hasPrefix("id:") ? (workspace, nil) : nil }
        return checkouts.first { $0.host == host }.map { ($0.path, host) }
    }
    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text(parent == nil ? "New Session" : "New Child Session").font(.title2.bold())
            if let parent {
                Text("Create a session grouped under \(parent.name).").foregroundStyle(.secondary)
            } else {
                Text("Start an agent or terminal in a registered project.").foregroundStyle(.secondary)
            }
            Form {
                TextField(parent == nil ? "Name" : "Child name", text: $name).accessibilityIdentifier("session-name")
                if parent != nil, !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    LabeledContent("Full name", value: fullName).textSelection(.enabled)
                }
                Picker("Project", selection: $workspace) {
                    Text("Choose a project").tag("")
                    ForEach(model.workspaces) { Text("\($0.name) — \($0.path)").tag("id:" + $0.id) }
                    ForEach(elsewhere, id: \.self) { Text($0).tag("name:" + $0) }
                }
                .disabled(parent != nil)
                Button("Add Project…") { showProject = true }.disabled(creating || parent != nil)
                if !checkouts.isEmpty {
                    Picker("Host", selection: $host) {
                        if workspace.hasPrefix("id:") { Text("This Mac").tag("") }
                        ForEach(checkouts, id: \.host) { project in
                            Text(project.host! + (project.hostOnline == false ? " — offline" : "")).tag(project.host!)
                        }
                    }
                    .disabled(parent != nil)
                    .help("Hosts with a checkout of the project")
                }
                Picker("Run", selection: $agent) {
                    Text("Pi").tag("pi"); Text("Codex").tag("codex"); Text("Claude Code").tag("claude"); Text("Antigravity").tag("agy")
                    Text("Durable (experimental)").tag("durable")
                    Text("Terminal").tag("terminal"); Text("Custom command").tag("custom")
                }
                if agent == "custom" { TextField("Command", text: $customCommand) }
                if takesMcp, !mcpConfigs.isEmpty {
                    LabeledContent("MCP servers") {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(mcpConfigs) { config in
                                Toggle(isOn: Binding(get: { mcp.contains(config.name) }, set: { on in
                                    if on { mcp.insert(config.name) } else { mcp.remove(config.name) }
                                })) {
                                    Text(config.name)
                                    Text(config.error ?? config.servers.joined(separator: ", ")).foregroundStyle(config.error == nil ? Color.secondary : .orange)
                                }
                                .disabled(config.error != nil)
                            }
                        }
                    }
                    .help("Servers from the project's .mcp folder, added to the agent's own")
                }
            }
            if let error { Text(error).foregroundStyle(.red).textSelection(.enabled) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction).disabled(creating)
                Button(creating ? "Creating…" : parent == nil ? "Create Session" : "Create Child") { Task { await create() } }
                    .keyboardShortcut(.defaultAction).buttonStyle(.borderedProminent)
                    .disabled(creating || name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ||
                              fullName.utf8.count > 200 || target == nil || (agent == "custom" && customCommand.isEmpty))
            }
        }.padding(24).frame(width: 550)
        .sheet(isPresented: $showProject) {
            AddProjectView(model: model) { project in workspace = "id:" + project.id }
        }
        .task {
            do {
                let config = try await HostData.configuration()
                agent = config.defaultSessionType.rawValue
                let project: Workspace
                if let parent {
                    guard let matching = model.workspaces.first(where: { $0.id == parent.worktreeId }) else {
                        throw OrcError("The parent session's project is no longer available. Choose another project.")
                    }
                    project = matching
                } else {
                    project = try SessionCreationDefaults.project(config.defaultProject, in: model.workspaces)
                }
                workspace = "id:" + project.id
            } catch { self.error = error.localizedDescription }
        }
        .onChange(of: workspace) { _, project in
            if !project.isEmpty { error = nil }
            // This Mac when it has the project; otherwise the first host that does.
            host = project.hasPrefix("id:") ? "" : checkouts.first?.host ?? ""
        }
        .task(id: "\(workspace) \(host)") {
            mcp = []
            guard let target else { mcpConfigs = []; return }
            mcpConfigs = (try? await model.service.mcpConfigs(worktree: target.worktree, host: target.host)) ?? []
        }
    }
    func create() async {
        creating = true; defer { creating = false }
        do {
            let sessionName: String
            if let parent {
                let liveSessions = try await model.service.list().terminals
                guard let current = liveSessions.first(where: { $0.handle == parent.handle }),
                      SessionHierarchy(sessions: liveSessions).canCreateChild(of: current) else {
                    throw OrcError("This session can no longer be a parent or its name is ambiguous. Refresh or rename it first.")
                }
                sessionName = try SessionHierarchy.childName(parent: current, suffix: name)
            } else {
                sessionName = name
            }
            guard let target else { throw OrcError("Choose a project and a host.") }
            let handle = try await model.service.create(name: sessionName, worktree: target.worktree,
                command: agent == "custom" ? customCommand : SessionType(rawValue: agent)?.command, mcp: takesMcp ? mcp.sorted() : [], host: target.host)
            await model.refresh(); model.selected = handle; dismiss()
        } catch { self.error = error.localizedDescription }
    }
}

struct RenameSessionView: View {
    @ObservedObject var model: SessionModel
    let session: Session
    @Environment(\.dismiss) private var dismiss
    @FocusState private var focused: Bool
    @State private var name: String
    @State private var saving = false
    @State private var error: String?
    init(model: SessionModel, session: Session) {
        self.model = model; self.session = session
        _name = State(initialValue: session.name)
    }
    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("Rename Session").font(.title2.bold())
            Text("Use the full name. A parent-name prefix groups this session in Orc's sidebar.")
                .font(.callout).foregroundStyle(.secondary)
            TextField("Name", text: $name).textFieldStyle(.roundedBorder)
                .accessibilityLabel("Session name").focused($focused).disabled(saving)
            if let error { Text(error).foregroundStyle(.red).textSelection(.enabled) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction).disabled(saving)
                Button(saving ? "Renaming…" : "Rename") { Task { await rename() } }
                    .keyboardShortcut(.defaultAction).buttonStyle(.borderedProminent)
                    .disabled(saving || name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }.padding(24).frame(width: 380).interactiveDismissDisabled(saving)
        .onAppear { focused = true }
    }
    private func rename() async {
        saving = true; defer { saving = false }
        do {
            try await model.rename(session, to: name)
            await model.refresh(); dismiss()
        } catch { self.error = error.localizedDescription }
    }
}

