import SwiftUI
import AppKit
import OrcKit

private extension TerminalTheme {
    /// Secondary text: the text colour a third of the way to the background, rather than the system's grey.
    var secondaryText: Color { foreground.mixed(with: background, 0.35).color }
    /// Text that warns: orange, darkened on a light background to stay readable.
    var warning: Color { isDark ? .orange : Color(red: 0.69, green: 0.34, blue: 0) }
}

/// A device in the Devices sheet: a phone's or a computer's grant to use this Mac, or a Mac this one shows.
struct DeviceRow: Identifiable, Equatable {
    enum Kind: Equatable { case phone, computer, mac }
    let id: String
    let kind: Kind
    let name: String
    var pairedAt: Date? = nil
    /// When it last connected, which is when its connection began while it is connected; nil until it first connects.
    var lastSeen: Date? = nil
    var connected = false
    /// Where a Mac this one shows is reached.
    var endpoint: String? = nil
}

/// The sheet's groups of devices, in order: using this Mac now, used it this month, not for longer, links not used
/// yet, and the Macs this one shows.
enum DeviceBand: CaseIterable, Identifiable {
    case connected, recent, stale, waiting, macs
    var id: Self { self }

    /// A device unseen for longer than this is stale.
    static let staleAfter: TimeInterval = 30 * 24 * 60 * 60

    var title: String {
        switch self {
        case .connected: "Connected now"
        case .recent: "Seen this month"
        case .stale: "Not seen in 30 days"
        case .waiting: "Waiting to pair"
        case .macs: "Macs this Mac shows"
        }
    }

    static func groups(phones: [PhoneDevice], computers: [DesktopDevice], hosts: [RemoteHost], now: Date) -> [DeviceGroup] {
        let date = { (milliseconds: Double) in milliseconds > 0 ? Date(timeIntervalSince1970: milliseconds / 1000) : nil }
        let grants = phones.map { DeviceRow(id: $0.id, kind: .phone, name: $0.name, pairedAt: date($0.pairedAt), lastSeen: date($0.lastSeenAt), connected: $0.connected) }
            + computers.map { DeviceRow(id: $0.id, kind: .computer, name: $0.name, pairedAt: date($0.pairedAt), lastSeen: date($0.lastSeenAt), connected: $0.connected) }
        func band(of row: DeviceRow) -> DeviceBand {
            if row.connected { return .connected }
            guard let seen = row.lastSeen else { return .waiting }
            return now.timeIntervalSince(seen) > staleAfter ? .stale : .recent
        }
        var groups = [DeviceBand.connected, .recent, .stale, .waiting].compactMap { group -> DeviceGroup? in
            let rows = grants.filter { band(of: $0) == group }
                .sorted { ($0.lastSeen ?? $0.pairedAt ?? .distantPast) > ($1.lastSeen ?? $1.pairedAt ?? .distantPast) }
            return rows.isEmpty ? nil : DeviceGroup(band: group, rows: rows)
        }
        if !hosts.isEmpty {
            groups.append(DeviceGroup(band: .macs, rows: hosts.map { DeviceRow(id: $0.id, kind: .mac, name: $0.name, endpoint: $0.endpoint) }))
        }
        return groups
    }
}

struct DeviceGroup: Identifiable, Equatable {
    let band: DeviceBand
    let rows: [DeviceRow]
    var id: DeviceBand { band }
}

/// Phones and computers paired with this Mac and the Macs it shows, loaded from the runtime and Orc's saved hosts.
@MainActor final class DevicesModel: ObservableObject {
    @Published private(set) var phones: PhonePairingStatus?
    @Published private(set) var computers: DesktopPairingStatus?
    @Published private(set) var hosts: [RemoteHost] = []
    /// What other hosts of this Mac's group may start on it; nil on a runtime without a say over it.
    @Published private(set) var commands: HostCommandSettings?
    /// This Mac's group of hosts; nil when Orc shows another Mac.
    @Published private(set) var group: HostGroup?
    @Published private(set) var loaded = false
    @Published var error: String?
    /// The Mac Orc shows, when it is another one; phones and computers are paired on the Mac whose runtime it is.
    let shownMac: RemoteHost?

    init(shownMac: RemoteHost? = HostSelection.current) {
        self.shownMac = shownMac
        hosts = (try? RemoteHosts.list()) ?? []
    }

    func groups(now: Date) -> [DeviceGroup] {
        DeviceBand.groups(phones: phones?.devices ?? [], computers: computers?.devices ?? [], hosts: hosts, now: now)
    }

    /// Whether this Mac is in a group or another host has asked something of it.
    var hasHostCommands: Bool { commands.map { !$0.hosts.isEmpty || !$0.log.isEmpty } ?? false }

    var hasHosts: Bool { group.map { !$0.hosts.isEmpty } ?? false }

    var connectedCount: Int { (phones?.devices.filter(\.connected).count ?? 0) + (computers?.devices.filter(\.connected).count ?? 0) }
    var pairedCount: Int { (phones?.devices.filter(\.isPaired).count ?? 0) + (computers?.devices.filter(\.isPaired).count ?? 0) }

    func refresh(quiet: Bool = false) async {
        hosts = (try? RemoteHosts.list()) ?? []
        guard shownMac == nil else { loaded = true; return }
        do {
            async let phoneStatus = PhonePairingService.status()
            async let computerStatus = DesktopPairingService.status()
            let (phones, computers) = try await (phoneStatus, computerStatus)
            let commands = try? await HostCommandsService.settings()
            let group = try? await HostGroup.load()
            guard !Task.isCancelled else { return }
            self.phones = phones
            self.computers = computers
            self.commands = commands
            self.group = group
            if !quiet { error = nil }
        } catch {
            if !quiet { self.error = error.localizedDescription }
        }
        loaded = true
    }

    func setPolicy(_ policy: HostCommandPolicy, for host: String) async {
        do { commands = try await HostCommandsService.configure(host: host, policy: policy) } catch { self.error = error.localizedDescription }
    }

    func answer(_ approval: HostCommandSettings.Approval, allow: Bool) async {
        do { commands = try await HostCommandsService.answer(approval.id, allow: allow) } catch { self.error = error.localizedDescription }
    }

    /// Revokes phones' and computers' grants, and forgets Macs this one shows.
    func remove(_ rows: [DeviceRow]) async {
        error = nil
        do {
            for row in rows {
                switch row.kind {
                case .phone: try await PhonePairingService.revoke(deviceId: row.id)
                case .computer: try await DesktopPairingService.revoke(deviceId: row.id)
                case .mac: try RemoteHosts.remove(row.id)
                }
            }
        } catch { self.error = error.localizedDescription }
        await refresh(quiet: error != nil)
    }
}

/// The Devices sheet: what uses this Mac, ordered by when it last did, and pairing phones, computers and other Macs.
struct DevicesView: View {
    enum Pane: String, Identifiable { case list, phone, computer, connect, addHost; var id: Self { self } }

    let theme: TerminalTheme
    /// Runs an `orc host` command in a session of its own and shows it; nil where Orc cannot.
    let run: ((HostCommand) async throws -> Void)?
    @State private var pane: Pane
    /// Opened from a link waiting to pair: show its code or copy its link at once.
    @State private var resume: DeviceRow?
    @StateObject private var model: DevicesModel
    @Environment(\.dismiss) private var dismiss

    init(pane: Pane = .list, resume: DeviceRow? = nil, theme: TerminalTheme, model: DevicesModel? = nil,
         run: ((HostCommand) async throws -> Void)? = nil) {
        self.theme = theme
        self.run = run
        _pane = State(initialValue: pane)
        _resume = State(initialValue: resume)
        _model = StateObject(wrappedValue: model ?? DevicesModel())
    }

    var body: some View {
        VStack(spacing: 0) {
            switch pane {
            case .list: DeviceList(model: model, theme: theme, open: open, perform: run.map { _ in perform }, done: { dismiss() })
            case .phone: PairPhonePane(model: model, theme: theme, resume: resume != nil, back: showList, done: { dismiss() })
            case .computer: PairComputerPane(model: model, theme: theme, resume: resume, back: showList, done: { dismiss() })
            case .connect: ConnectMacPane(model: model, theme: theme, back: showList, done: { dismiss() })
            case .addHost: AddHostPane(model: model, theme: theme, perform: run.map { _ in perform }, back: showList, done: { dismiss() })
            }
        }
        .frame(width: 640, height: pane == .list ? 540 : nil)
        .background(theme.background.color)
        .task {
            await model.refresh()
            while !Task.isCancelled {
                do { try await Task.sleep(for: .seconds(3)) } catch { break }
                await model.refresh(quiet: true)
            }
        }
    }

    private func open(_ pane: Pane, resuming row: DeviceRow?) {
        resume = row
        self.pane = pane
    }

    private func showList() {
        resume = nil
        pane = .list
    }

    private func perform(_ command: HostCommand) {
        guard let run else { return }
        Task {
            do { try await run(command) } catch { model.error = error.localizedDescription; pane = .list }
        }
    }
}

/// The sheet's top row: a back button on a pane, its title and a line under it, and what it offers at the trailing edge.
private struct DevicesHeader<Trailing: View>: View {
    let theme: TerminalTheme
    let title: String
    var subtitle: String? = nil
    var back: (() -> Void)? = nil
    @ViewBuilder let trailing: Trailing

    var body: some View {
        HStack(spacing: 10) {
            if let back {
                Button(action: back) { Label("Devices", systemImage: "chevron.left") }
                    .buttonStyle(.borderless).keyboardShortcut("[", modifiers: .command)
                    .help("Back to Devices (⌘[)")
            }
            VStack(alignment: .leading, spacing: 1) {
                Text(title).font(.system(size: 15, weight: .semibold))
                if let subtitle, !subtitle.isEmpty { Text(subtitle).font(.system(size: 12)).foregroundStyle(theme.secondaryText).lineLimit(1) }
            }
            Spacer(minLength: 8)
            trailing
        }
        .padding(.horizontal, 20).frame(height: 56)
    }
}

/// Closes the sheet, on Esc too: the list's default button, and a plain one on a pane, whose own action is the default.
private struct DoneButton: View {
    var isDefault = false
    let done: () -> Void
    var body: some View {
        if isDefault {
            Button("Done", action: done).keyboardShortcut(.defaultAction).buttonStyle(.borderedProminent)
                // Esc closes the sheet as well.
                .background { Button("Close", action: done).keyboardShortcut(.cancelAction).opacity(0).accessibilityHidden(true) }
        } else {
            Button("Done", action: done).keyboardShortcut(.cancelAction).buttonStyle(.bordered)
        }
    }
}

/// A failure, in one style across the sheet.
private struct DeviceError: View {
    let theme: TerminalTheme
    let message: String
    var body: some View {
        Label(message, systemImage: "exclamationmark.triangle.fill").font(.callout).foregroundStyle(theme.warning)
            .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
    }
}

/// A hairline in the theme's line colour.
private struct Hairline: View {
    let theme: TerminalTheme
    var body: some View { Rectangle().fill(theme.line.color).frame(height: 1) }
}

/// What the sheet asks before taking access away.
private struct Removal: Identifiable {
    let rows: [DeviceRow]
    let title: String
    let message: String
    let action: String
    var id: String { rows.map(\.id).joined(separator: ",") }

    init(_ rows: [DeviceRow], allStale: Bool = false) {
        self.rows = rows
        let row = rows[0]
        if allStale {
            title = "Revoke \(rows.count) devices not seen in 30 days?"
            message = "They can't reach this Mac again until you pair them again."
            action = "Revoke \(rows.count)"
        } else if row.kind == .mac {
            title = "Forget \(row.name)?"
            message = "Orc removes its link from this Mac. Revoke this Mac's access on \(row.name) too, in its Devices sheet."
            action = "Forget"
        } else {
            title = row.kind == .phone ? "Revoke this phone?" : "Revoke \(row.name)?"
            message = "It disconnects now, and can't reach this Mac again until you pair it again."
            action = "Revoke"
        }
    }
}

private struct DeviceList: View {
    @ObservedObject var model: DevicesModel
    let theme: TerminalTheme
    let open: (DevicesView.Pane, DeviceRow?) -> Void
    let perform: ((HostCommand) -> Void)?
    let done: () -> Void
    @State private var removal: Removal?

    var body: some View {
        TimelineView(.periodic(from: .now, by: 30)) { context in
            let groups = model.groups(now: context.date)
            VStack(spacing: 0) {
                DevicesHeader(theme: theme, title: "Devices", subtitle: subtitle) {
                    pairMenu
                    DoneButton(isDefault: true, done: done)
                }
                Hairline(theme: theme)
                if let error = model.error {
                    DeviceError(theme: theme, message: error).frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, 20).padding(.top, 10)
                }
                if !model.loaded {
                    ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if groups.isEmpty && !model.hasHostCommands && !model.hasHosts {
                    empty
                } else {
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 0) {
                            if let group = model.group, model.hasHosts {
                                HostsSection(group: group, theme: theme, now: context.date, perform: perform)
                            }
                            ForEach(groups) { group in
                                band(group, now: context.date)
                            }
                            if let commands = model.commands, model.hasHostCommands {
                                HostCommandsSection(commands: commands, theme: theme, now: context.date,
                                                    configure: { host, policy in Task { await model.setPolicy(policy, for: host) } },
                                                    answer: { approval, allow in Task { await model.answer(approval, allow: allow) } })
                            }
                            if let shown = model.shownMac {
                                Text("Phones and computers pair with the Mac whose sessions Orc shows; \(shown.name)'s are in its own Devices sheet.")
                                    .font(.caption).foregroundStyle(theme.secondaryText).padding(.horizontal, 8).padding(.top, 14)
                            }
                        }
                        .padding(.horizontal, 12).padding(.bottom, 16)
                    }
                }
            }
        }
        .confirmationDialog(removal?.title ?? "", isPresented: Binding(get: { removal != nil }, set: { if !$0 { removal = nil } }), presenting: removal) { removal in
            Button(removal.action, role: .destructive) { Task { await model.remove(removal.rows) } }
        } message: { Text($0.message) }
    }

    private var subtitle: String {
        if let shown = model.shownMac { return "Orc shows \(shown.name)" }
        guard model.phones != nil else { return "" }
        return "\(model.connectedCount) connected · \(model.pairedCount) paired"
    }

    private var pairMenu: some View {
        Menu {
            if model.shownMac == nil {
                Button("Pair a Phone…") { open(.phone, nil) }
                Button("Pair a Computer…") { open(.computer, nil) }
                Divider()
                if perform != nil { Button("Add a Linux Host…") { open(.addHost, nil) } }
            }
            Button("Connect to a Mac…") { open(.connect, nil) }
        } label: {
            Label("Pair", systemImage: "plus")
        }
        .menuStyle(.button).fixedSize()
        .help("Pair a phone or a computer with this Mac, add a Linux host to its group, or connect to another Mac")
    }

    private func band(_ group: DeviceGroup, now: Date) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(group.band.title).font(.system(size: 12.5, weight: .semibold))
                Text("\(group.rows.count)").font(.system(size: 12)).foregroundStyle(theme.secondaryText)
                Spacer()
                if group.band == .stale {
                    Button(group.rows.count == 1 ? "Revoke" : "Revoke All") {
                        removal = group.rows.count == 1 ? Removal(group.rows) : Removal(group.rows, allStale: true)
                    }
                    .buttonStyle(.borderless).foregroundStyle(theme.warning).font(.system(size: 12, weight: .medium))
                }
            }
            .padding(.horizontal, 8).padding(.top, 16).padding(.bottom, 4)
            ForEach(group.rows) { row in
                DeviceRowView(row: row, theme: theme, now: now, shown: model.shownMac?.id == row.id, open: open,
                              remove: { removal = Removal([$0]) }, discard: { row in Task { await model.remove([row]) } })
            }
        }
    }

    private var empty: some View {
        VStack(spacing: 12) {
            Image(systemName: "laptopcomputer.and.iphone").font(.system(size: 30)).foregroundStyle(theme.secondaryText)
            Text("No devices yet").font(.system(size: 15, weight: .semibold))
            Text(model.shownMac == nil
                 ? "Pair your phone to watch and type into sessions away from your desk, or a computer to use this Mac's sessions there."
                 : "Connect to another Mac to show its sessions here.")
                .multilineTextAlignment(.center).foregroundStyle(theme.secondaryText).frame(maxWidth: 380)
            HStack {
                if model.shownMac == nil {
                    Button("Pair a Phone…") { open(.phone, nil) }
                    Button("Pair a Computer…") { open(.computer, nil) }
                } else {
                    Button("Connect to a Mac…") { open(.connect, nil) }
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

/// The other hosts of this Mac's group: whether each is reachable, which Orc it runs, and updating or removing it.
struct HostsSection: View {
    let group: HostGroup
    let theme: TerminalTheme
    let now: Date
    let perform: ((HostCommand) -> Void)?
    @State private var removing: HostGroup.Host?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("Hosts").font(.system(size: 12.5, weight: .semibold))
                Text("\(group.hosts.count)").font(.system(size: 12)).foregroundStyle(theme.secondaryText)
                Spacer()
                Text(standing).font(.system(size: 12)).foregroundStyle(group.connected == false ? theme.warning : theme.secondaryText)
                    .lineLimit(1).help(group.error ?? "")
            }
            .padding(.horizontal, 8).padding(.top, 16).padding(.bottom, 4)
            ForEach(group.hosts) { host in
                HostRowView(host: host, ownVersion: group.version, theme: theme, now: now, perform: perform, remove: { removing = $0 })
            }
        }
        .confirmationDialog("Remove \(removing?.name ?? "")?", isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
                            presenting: removing) { host in
            Button("Remove", role: .destructive) { perform?(.remove(name: host.name)) }
        } message: { host in
            Text("Orc takes \(host.name) out of the group and uninstalls its runtime there over SSH. Its sessions' records stay on \(host.name).")
        }
    }

    private var standing: String {
        switch group.role {
        case "primary": "This Mac is the group's primary"
        case "member": group.connected == false ? "Can't reach \(group.primary ?? "the primary")" : "In \(group.primary ?? "the primary")'s group"
        default: ""
        }
    }
}

/// One host of the group on one line, like a device's.
private struct HostRowView: View {
    let host: HostGroup.Host
    let ownVersion: String?
    let theme: TerminalTheme
    let now: Date
    let perform: ((HostCommand) -> Void)?
    let remove: (HostGroup.Host) -> Void
    @State private var hovering = false

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "server.rack").font(.system(size: 13)).foregroundStyle(theme.secondaryText).frame(width: 20)
                .accessibilityHidden(true)
            Text(host.name).font(.system(size: 13, weight: .semibold)).lineLimit(1).layoutPriority(1)
            Text(detail).font(.system(size: 12)).foregroundStyle(theme.secondaryText).lineLimit(1).truncationMode(.middle)
            if let version = host.version, let ownVersion, version != ownVersion {
                Text("another Orc").font(.system(size: 12)).foregroundStyle(theme.warning)
                    .help("\(host.name) runs Orc \(version) and this Mac \(ownVersion). Update installs this Mac's Orc there.")
            }
            Spacer(minLength: 8)
            state
            if let perform {
                Menu {
                    Button("Update") { perform(.update(name: host.name)) }
                    if host.role != "primary" { Button("Remove…", role: .destructive) { remove(host) } }
                } label: {
                    Image(systemName: "ellipsis").frame(width: 22, height: 20).contentShape(Rectangle())
                }
                .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                .help("Update or remove \(host.name)")
                .accessibilityLabel("More for \(host.name)")
            }
        }
        .padding(.horizontal, 8).frame(height: 36)
        .background(RoundedRectangle(cornerRadius: 6).fill(Color.primary.opacity(hovering ? 0.06 : 0)))
        .onHover { hovering = $0 }
        .accessibilityElement(children: .contain)
    }

    private var detail: String {
        ([host.role == "primary" ? "Primary" : nil, host.sessions == 1 ? "1 session" : "\(host.sessions) sessions"]
            + [host.version.map { "Orc \($0)" }]).compactMap { $0 }.joined(separator: " · ")
    }

    @ViewBuilder private var state: some View {
        if host.online {
            HStack(spacing: 6) {
                Circle().fill(.green).frame(width: 7, height: 7)
                Text("Online").font(.system(size: 12))
            }
        } else if let seen = host.lastSeenAt.map({ Date(timeIntervalSince1970: $0 / 1000) }) {
            Text("Offline, seen " + DeviceDates.relative(seen, now: now)).font(.system(size: 12)).foregroundStyle(theme.secondaryText)
                .help("Last seen \(seen.formatted(date: .abbreviated, time: .shortened))")
        } else {
            Text("Not connected yet").font(.system(size: 12)).foregroundStyle(theme.secondaryText)
        }
    }
}

/// What the other hosts of this Mac's group may start on it, the requests waiting for an answer, and what they started.
struct HostCommandsSection: View {
    let commands: HostCommandSettings
    let theme: TerminalTheme
    let now: Date
    let configure: (String, HostCommandPolicy) -> Void
    let answer: (HostCommandSettings.Approval, Bool) -> Void
    @State private var showsLog = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("Commands from other hosts").font(.system(size: 12.5, weight: .semibold))
                if !commands.approvals.isEmpty {
                    Text("\(commands.approvals.count) waiting").font(.system(size: 12)).foregroundStyle(theme.warning)
                }
            }
            .padding(.horizontal, 8).padding(.top, 16)
            Text("Whether agents on another host may run commands and start sessions on this Mac.")
                .font(.system(size: 12)).foregroundStyle(theme.secondaryText).padding(.horizontal, 8).padding(.top, 2).padding(.bottom, 4)
            ForEach(commands.hosts) { host in
                HStack(spacing: 10) {
                    Image(systemName: "server.rack").font(.system(size: 13)).foregroundStyle(theme.secondaryText).frame(width: 20)
                        .accessibilityHidden(true)
                    Text(host.name).font(.system(size: 13, weight: .semibold)).lineLimit(1)
                    Spacer(minLength: 8)
                    Picker("Commands from \(host.name)", selection: Binding(get: { host.policy }, set: { configure(host.name, $0) })) {
                        ForEach(HostCommandPolicy.allCases) { Text($0.title).tag($0) }
                    }
                    .pickerStyle(.menu).labelsHidden().fixedSize()
                }
                .padding(.horizontal, 8).frame(height: 36)
            }
            ForEach(commands.approvals) { approval in
                HStack(spacing: 10) {
                    Image(systemName: "questionmark.circle").font(.system(size: 13)).foregroundStyle(theme.warning).frame(width: 20)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 1) {
                        Text("\(asker(approval.from, approval.session)) asks to run").font(.system(size: 12)).foregroundStyle(theme.secondaryText)
                        Text(approval.summary).font(.system(size: 12, design: .monospaced)).lineLimit(2).truncationMode(.middle).textSelection(.enabled)
                    }
                    Spacer(minLength: 8)
                    if approval.approved {
                        Text("Runs once if asked again").font(.system(size: 12)).foregroundStyle(theme.secondaryText)
                    } else {
                        HStack(spacing: 6) {
                            Button("Deny") { answer(approval, false) }
                            Button("Allow Once") { answer(approval, true) }
                                .help("It runs if \(approval.from) asks again within the hour")
                        }
                        .controlSize(.small)
                    }
                }
                .padding(.horizontal, 8).padding(.vertical, 6)
            }
            if !commands.log.isEmpty {
                DisclosureGroup(isExpanded: $showsLog) {
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(commands.log.prefix(30)) { entry in
                            let at = Date(timeIntervalSince1970: entry.at / 1000)
                            HStack(alignment: .firstTextBaseline, spacing: 8) {
                                Text(DeviceDates.relative(at, now: now)).font(.system(size: 11.5)).foregroundStyle(theme.secondaryText)
                                    .frame(width: 92, alignment: .leading)
                                    .help(at.formatted(date: .abbreviated, time: .standard))
                                Text(asker(entry.from, entry.session)).font(.system(size: 11.5)).lineLimit(1)
                                Text(entry.summary).font(.system(size: 11.5, design: .monospaced)).lineLimit(1).truncationMode(.middle)
                                    .help([entry.summary, entry.cwd.map { "in \($0)" }].compactMap { $0 }.joined(separator: "\n"))
                                Spacer(minLength: 8)
                                Text(entry.result).font(.system(size: 11.5)).foregroundStyle(theme.secondaryText).lineLimit(1)
                            }
                            .padding(.vertical, 3)
                        }
                    }
                    .padding(.leading, 30).padding(.top, 2)
                } label: {
                    Text("What other hosts started here").font(.system(size: 12))
                }
                .padding(.horizontal, 8).padding(.top, 6)
            }
        }
    }

    private func asker(_ host: String, _ session: String?) -> String {
        session.map { "\(host) · \($0)" } ?? host
    }
}

/// One device on one line: its kind, name, what it may do, and when it last used this Mac, with what can be done to it.
private struct DeviceRowView: View {
    let row: DeviceRow
    let theme: TerminalTheme
    let now: Date
    let shown: Bool
    let open: (DevicesView.Pane, DeviceRow?) -> Void
    /// Asks before taking a device's access away.
    let remove: (DeviceRow) -> Void
    /// Invalidates a link no device has used.
    let discard: (DeviceRow) -> Void
    @State private var hovering = false

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: row.kind == .phone ? "iphone" : "desktopcomputer")
                .font(.system(size: 14)).foregroundStyle(theme.secondaryText).frame(width: 20)
                .accessibilityHidden(true)
            Text(row.name).font(.system(size: 13, weight: .semibold)).lineLimit(1).layoutPriority(1)
            Text(detail).font(.system(size: 12)).foregroundStyle(theme.secondaryText).lineLimit(1).truncationMode(.middle)
            Spacer(minLength: 8)
            trailing
            if removable {
                Menu { actions } label: {
                    Image(systemName: "ellipsis").frame(width: 22, height: 20).contentShape(Rectangle())
                }
                .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                .help(shown ? "Show This Mac before forgetting \(row.name)" : row.kind == .mac ? "Forget \(row.name)" : "Revoke \(row.name)'s access")
                .accessibilityLabel("More for \(row.name)")
            } else {
                Color.clear.frame(width: 22, height: 20)
            }
        }
        .padding(.horizontal, 8).frame(height: 36)
        .background(RoundedRectangle(cornerRadius: 6).fill(Color.primary.opacity(hovering ? 0.06 : 0)))
        .onHover { hovering = $0 }
        .contextMenu { actions }
        .accessibilityElement(children: .contain)
    }

    /// A paired device or a Mac this one shows; a link waiting to pair is discarded from its row instead.
    private var removable: Bool { row.lastSeen != nil || row.kind == .mac }

    @ViewBuilder private var actions: some View {
        if row.kind == .mac, !shown {
            Button("Show \(row.name)") { HostSelection.switchTo(try? RemoteHosts.load(row.id)) }
        } else if row.lastSeen == nil {
            Button(row.kind == .phone ? "Show Code" : "Copy Link") { open(row.kind == .phone ? .phone : .computer, row) }
            Button("Discard") { discard(row) }
        }
        if removable {
            Button(row.kind == .mac ? "Forget…" : "Revoke…", role: .destructive) { remove(row) }.disabled(shown)
        }
    }

    private var detail: String {
        // A grant is issued with its link, and is paired once a device has used it.
        let issued = row.pairedAt.map { (row.lastSeen == nil ? (row.kind == .phone ? "code made " : "link made ") : "paired ") + DeviceDates.day($0, now: now) }
        switch row.kind {
        case .phone: return (["View and type"] + [issued].compactMap { $0 }).joined(separator: " · ")
        case .computer: return (["Full control"] + [issued].compactMap { $0 }).joined(separator: " · ")
        case .mac: return row.endpoint.flatMap { URLComponents(string: $0)?.host } ?? ""
        }
    }

    @ViewBuilder private var trailing: some View {
        if row.kind == .mac {
            if shown {
                Text("Showing").font(.system(size: 12)).foregroundStyle(theme.secondaryText)
            } else {
                Button("Show") { HostSelection.switchTo(try? RemoteHosts.load(row.id)) }
                    .controlSize(.small).help("Orc reopens showing \(row.name)'s sessions")
            }
        } else if row.connected, let seen = row.lastSeen {
            HStack(spacing: 6) {
                Circle().fill(.green).frame(width: 7, height: 7)
                Text("since " + DeviceDates.since(seen, now: now)).font(.system(size: 12))
            }
            .help("Connected since \(seen.formatted(date: .abbreviated, time: .shortened))")
        } else if let seen = row.lastSeen {
            let stale = now.timeIntervalSince(seen) > DeviceBand.staleAfter
            Text(stale ? DeviceDates.day(seen, now: now) : DeviceDates.relative(seen, now: now))
                .font(.system(size: 12)).foregroundStyle(stale ? theme.warning : theme.secondaryText)
                .help("Last seen \(seen.formatted(date: .abbreviated, time: .shortened))")
        } else {
            HStack(spacing: 6) {
                Button(row.kind == .phone ? "Show Code" : "Copy Link") { open(row.kind == .phone ? .phone : .computer, row) }
                Button("Discard") { discard(row) }
                    .help("Invalidate this unused \(row.kind == .phone ? "code" : "link")")
            }
            .controlSize(.small)
        }
    }
}

/// Dates as the sheet shows them.
enum DeviceDates {
    /// "Oct 2", with the year when it is not this one.
    static func day(_ date: Date, now: Date) -> String {
        Calendar.current.isDate(date, equalTo: now, toGranularity: .year)
            ? date.formatted(.dateTime.month(.abbreviated).day()) : date.formatted(.dateTime.month(.abbreviated).day().year())
    }
    /// "2:14 PM" today, otherwise the day.
    static func since(_ date: Date, now: Date) -> String {
        Calendar.current.isDate(date, inSameDayAs: now) ? date.formatted(date: .omitted, time: .shortened) : day(date, now: now)
    }
    /// "3 days ago", "yesterday".
    static func relative(_ date: Date, now: Date) -> String {
        let formatter = RelativeDateTimeFormatter()
        formatter.dateTimeStyle = .named
        return formatter.localizedString(for: min(date, now), relativeTo: now)
    }
}

/// A pairing pane's result once the device has connected.
private struct Paired: View {
    let theme: TerminalTheme
    let title: String
    let detail: String
    let action: String
    let perform: () -> Void

    var body: some View {
        VStack(spacing: 10) {
            Image(systemName: "checkmark.circle.fill").font(.system(size: 34)).foregroundStyle(.green)
            Text(title).font(.system(size: 15, weight: .semibold))
            Text(detail).foregroundStyle(theme.secondaryText).multilineTextAlignment(.center)
            Button(action, action: perform).buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction).padding(.top, 4)
        }
        .frame(maxWidth: .infinity).padding(.vertical, 48)
    }
}

/// An address picker for this Mac, with a button that reads its addresses again.
private struct AddressPicker: View {
    @Binding var address: String
    let hostnames: [String]
    let interfaces: [PhonePairingStatus.Address]
    let refresh: () async -> Void

    var body: some View {
        HStack(spacing: 6) {
            Picker("Address", selection: $address) {
                if address.isEmpty { Text("Choose an address").tag("") }
                ForEach(hostnames, id: \.self) { Text("\($0) (local name)").tag($0) }
                ForEach(interfaces) { Text("\($0.address) — \($0.name)").tag($0.address) }
            }
            .labelsHidden()
            Button { Task { await refresh() } } label: { Image(systemName: "arrow.clockwise") }
                .buttonStyle(.borderless).help("Read this Mac's addresses again")
        }
    }
}

private struct PairPhonePane: View {
    @ObservedObject var model: DevicesModel
    let theme: TerminalTheme
    /// Opened to show the code of a phone waiting to pair.
    let resume: Bool
    let back: () -> Void
    let done: () -> Void
    @AppStorage("devices.phoneRelayHost") private var relayHost = ""
    @AppStorage("devices.phoneThroughRelay") private var throughRelay = false
    @State private var address = ""
    @State private var offer: PairingOffer?
    @State private var qr: CGImage?
    @State private var copied = false
    @State private var working = false
    @State private var error: String?

    private var target: String { throughRelay ? relayHost.trimmingCharacters(in: .whitespaces) : address }
    private var paired: Bool { model.phones?.devices.contains { $0.id == offer?.deviceId && $0.isPaired } == true }

    var body: some View {
        VStack(spacing: 0) {
            DevicesHeader(theme: theme, title: "Pair a Phone", subtitle: "With the Orca app", back: back) { DoneButton(done: done) }
            Hairline(theme: theme)
            if paired {
                Paired(theme: theme, title: "Phone paired", detail: "It's listed under Connected now while the Orca app is open.", action: "Show Devices", perform: back)
            } else {
                VStack(alignment: .leading, spacing: 14) {
                    route
                    Hairline(theme: theme)
                    code
                    if let error { DeviceError(theme: theme, message: error) }
                }
                .padding(20)
            }
        }
        .onAppear {
            if address.isEmpty { address = model.phones?.defaultAddress ?? "" }
            if resume, !target.isEmpty { Task { await generate() } }
        }
        .onChange(of: model.phones?.defaultAddress) { _, value in if address.isEmpty { address = value ?? "" } }
        .onChange(of: target) { _, _ in offer = nil; qr = nil; copied = false }
    }

    private var route: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("How the phone reaches this Mac").font(.system(size: 13, weight: .semibold))
            Picker("Route", selection: $throughRelay) {
                Text("On this network").tag(false)
                Text("Through a relay").tag(true)
            }
            .pickerStyle(.segmented).labelsHidden().fixedSize()
            if throughRelay {
                TextField("Relay host, such as relay.home.arpa or 10.0.0.5", text: $relayHost).textFieldStyle(.roundedBorder).frame(maxWidth: 360)
                Text("A host that forwards Orc's port to this Mac, for a phone that can't reach the Mac itself.")
                    .font(.caption).foregroundStyle(theme.secondaryText)
            } else {
                AddressPicker(address: $address, hostnames: [], interfaces: model.phones?.interfaces ?? [], refresh: { await model.refresh() })
                    .frame(maxWidth: 360, alignment: .leading)
                Text("The phone must be on the same Wi-Fi or Tailscale network.").font(.caption).foregroundStyle(theme.secondaryText)
            }
        }
    }

    @ViewBuilder private var code: some View {
        if let offer, let qr {
            HStack(alignment: .top, spacing: 20) {
                Image(decorative: qr, scale: 1).interpolation(.none).resizable().scaledToFit()
                    .frame(width: 196, height: 196).padding(12)
                    .background(.white, in: RoundedRectangle(cornerRadius: 10))
                    .overlay(RoundedRectangle(cornerRadius: 10).stroke(theme.line.color))
                    .accessibilityLabel("Phone pairing QR code")
                VStack(alignment: .leading, spacing: 10) {
                    Text("Open the Orca app on your phone, choose Pair, and scan this code.").fixedSize(horizontal: false, vertical: true)
                    HStack {
                        Button(copied ? "Copied" : "Copy Link") {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(offer.pairingUrl, forType: .string)
                            copied = true
                        }
                        Button("Replace Code") { Task { await generate(rotate: true) } }
                            .help("Invalidate this unused code and show another. Paired phones keep access.")
                    }
                    .disabled(working)
                    Text(offer.endpoint).font(.caption.monospaced()).foregroundStyle(theme.secondaryText).textSelection(.enabled)
                    Label("Anyone with this code can watch and type in your sessions. Keep it private.", systemImage: "lock")
                        .font(.caption).foregroundStyle(theme.secondaryText).fixedSize(horizontal: false, vertical: true)
                }
            }
        } else {
            HStack(spacing: 12) {
                Button(working ? "Working…" : "Show QR Code") { Task { await generate() } }
                    .buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction).disabled(working || target.isEmpty)
                Text("Shows a private code that the phone scans to pair.").font(.caption).foregroundStyle(theme.secondaryText)
            }
        }
    }

    private func generate(rotate: Bool = false) async {
        working = true; error = nil; copied = false
        defer { working = false }
        do {
            let created = try await PhonePairingService.create(address: target, rotate: rotate, relay: throughRelay)
            qr = try PhonePairingQR(link: created.pairingUrl).image
            offer = created
            await model.refresh(quiet: true)
        } catch { offer = nil; qr = nil; self.error = error.localizedDescription }
    }
}

private struct PairComputerPane: View {
    @ObservedObject var model: DevicesModel
    let theme: TerminalTheme
    /// A computer waiting to pair, whose link to copy again.
    let resume: DeviceRow?
    let back: () -> Void
    let done: () -> Void
    @State private var name = DesktopPairingService.defaultName
    @State private var address = ""
    @State private var offer: PairingOffer?
    @State private var working = false
    @State private var error: String?

    private var trimmedName: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var paired: Bool { model.computers?.devices.contains { $0.id == offer?.deviceId && $0.isPaired } == true }

    var body: some View {
        VStack(spacing: 0) {
            DevicesHeader(theme: theme, title: "Pair a Computer", subtitle: "Orc on another Mac, or Orc for Windows", back: back) { DoneButton(done: done) }
            Hairline(theme: theme)
            if paired {
                Paired(theme: theme, title: "\(trimmedName) paired", detail: "It's listed under Connected now.", action: "Show Devices", perform: back)
            } else {
                VStack(alignment: .leading, spacing: 14) {
                    Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 10) {
                        GridRow {
                            Text("Name").gridColumnAlignment(.trailing)
                            TextField("The computer's name", text: $name).textFieldStyle(.roundedBorder).frame(maxWidth: 260)
                        }
                        GridRow {
                            Text("Reaches this Mac at")
                            AddressPicker(address: $address, hostnames: model.computers?.hostnames ?? [], interfaces: model.computers?.interfaces ?? [],
                                          refresh: { await model.refresh() })
                                .frame(maxWidth: 380, alignment: .leading)
                        }
                    }
                    Text("The local name keeps working when this Mac's address changes.").font(.caption).foregroundStyle(theme.secondaryText)
                    Hairline(theme: theme)
                    if let offer {
                        Label("Link copied", systemImage: "checkmark.circle.fill").foregroundStyle(.green).font(.system(size: 13, weight: .semibold))
                        Text("In Orc on that computer, choose Host › Connect to a Mac… (on Windows, the Host page) and paste the link.")
                            .fixedSize(horizontal: false, vertical: true)
                        HStack {
                            Button("Copy Again") { copy(offer) }
                            Button("Replace Link") { Task { await copyLink(rotate: true) } }
                                .help("Invalidate this unused link and copy another. Paired computers keep access.")
                        }
                        .disabled(working)
                        Text(offer.endpoint).font(.caption.monospaced()).foregroundStyle(theme.secondaryText).textSelection(.enabled)
                    } else {
                        HStack(spacing: 12) {
                            Button(working ? "Working…" : "Copy Link") { Task { await copyLink() } }
                                .buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
                                .disabled(working || address.isEmpty || trimmedName.isEmpty)
                            Text("Copies a private link to paste into Orc on that computer.").font(.caption).foregroundStyle(theme.secondaryText)
                        }
                    }
                    Label("The link gives full control of this Mac's sessions. Paste it only into Orc on that computer.", systemImage: "lock")
                        .font(.caption).foregroundStyle(theme.secondaryText).fixedSize(horizontal: false, vertical: true)
                    if let error { DeviceError(theme: theme, message: error) }
                }
                .padding(20)
            }
        }
        .onAppear {
            if let resume { name = resume.name }
            if address.isEmpty { address = model.computers?.defaultAddress ?? "" }
            if resume != nil, !address.isEmpty { Task { await copyLink() } }
        }
        .onChange(of: model.computers?.defaultAddress) { _, value in if address.isEmpty { address = value ?? "" } }
        .onChange(of: address) { _, _ in offer = nil }
        .onChange(of: name) { _, _ in offer = nil }
    }

    private func copy(_ offer: PairingOffer) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(offer.pairingUrl, forType: .string)
    }

    private func copyLink(rotate: Bool = false) async {
        working = true; error = nil
        defer { working = false }
        do {
            let created = try await DesktopPairingService.create(address: address, name: trimmedName, rotate: rotate)
            copy(created)
            offer = created
            await model.refresh(quiet: true)
        } catch { offer = nil; self.error = error.localizedDescription }
    }
}

private struct ConnectMacPane: View {
    @ObservedObject var model: DevicesModel
    let theme: TerminalTheme
    let back: () -> Void
    let done: () -> Void
    @State private var link = ""
    @State private var name = ""
    /// Whether the name was typed, rather than taken from the link.
    @State private var named = false
    @State private var working = false
    @State private var error: String?
    @State private var connected: RemoteHost?
    private var trimmedName: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        VStack(spacing: 0) {
            DevicesHeader(theme: theme, title: "Connect to a Mac", subtitle: "Show another Mac's sessions here", back: back) { DoneButton(done: done) }
            Hairline(theme: theme)
            if let connected {
                Paired(theme: theme, title: "Paired with \(connected.name)", detail: "Orc reopens showing its sessions. Choose This Mac in the Host menu to come back.",
                       action: "Show \(connected.name)") { HostSelection.switchTo(connected) }
            } else {
                VStack(alignment: .leading, spacing: 14) {
                    Text("In Orc on the other Mac, choose Devices…, then Pair › Pair a Computer…, and copy its link. Paste it here.")
                        .fixedSize(horizontal: false, vertical: true)
                    Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 10) {
                        GridRow {
                            Text("Link").gridColumnAlignment(.trailing)
                            SecureField("Pairing link", text: $link).textFieldStyle(.roundedBorder).accessibilityIdentifier("host-link")
                        }
                        GridRow {
                            Text("Name")
                            TextField("The other Mac's name", text: Binding(get: { name }, set: { name = $0; named = true }))
                                .textFieldStyle(.roundedBorder).frame(maxWidth: 260).accessibilityIdentifier("host-name")
                        }
                    }
                    Label("The link gives full control of that Mac's sessions. Orc keeps it on this Mac, readable only by you.", systemImage: "lock")
                        .font(.caption).foregroundStyle(theme.secondaryText).fixedSize(horizontal: false, vertical: true)
                    if let error { DeviceError(theme: theme, message: error) }
                    HStack(spacing: 12) {
                        Button(working ? "Connecting…" : "Connect") { Task { await connect() } }
                            .buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
                            .disabled(working || link.isEmpty || trimmedName.isEmpty)
                        Text("Checks that the Mac answers before Orc saves the link.").font(.caption).foregroundStyle(theme.secondaryText)
                    }
                }
                .padding(20).disabled(working)
            }
        }
        .onChange(of: link) { _, value in
            error = nil
            if !named, let pairing = try? Pairing.parse(value) { name = RemoteHost.suggestedName(endpoint: pairing.endpoint) }
        }
    }

    private func connect() async {
        working = true; error = nil
        defer { working = false }
        do {
            connected = try RemoteHosts.save(try await RemoteHosts.verify(link: link, name: trimmedName))
            await model.refresh(quiet: true)
        } catch { self.error = error.localizedDescription }
    }
}

/// Adds a Linux computer to this Mac's group: Orc installs its runtime there over SSH, in a session that shows how it goes.
private struct AddHostPane: View {
    @ObservedObject var model: DevicesModel
    let theme: TerminalTheme
    let perform: ((HostCommand) -> Void)?
    let back: () -> Void
    let done: () -> Void
    @State private var name = ""
    @State private var ssh = ""
    @State private var address = ""
    @FocusState private var focused: Bool

    /// With no group yet, the new host becomes its primary, which this Mac dials at the address given.
    private var primary: Bool { (model.group?.role ?? "alone") == "alone" }
    private var asksAddress: Bool { model.group?.role != "member" }
    private var validName: Bool { name.range(of: #"^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$"#, options: .regularExpression) != nil }
    private var valid: Bool { validName && (!asksAddress || !address.trimmingCharacters(in: .whitespaces).isEmpty) }

    var body: some View {
        VStack(spacing: 0) {
            DevicesHeader(theme: theme, title: "Add a Linux Host", subtitle: model.group.map { $0.role == "alone" ? "" : "To \($0.primary ?? $0.name)'s group" }, back: back) {
                DoneButton(done: done)
            }
            Hairline(theme: theme)
            VStack(alignment: .leading, spacing: 16) {
                Text(primary
                     ? "Orc installs its runtime on a Linux computer over SSH, with your SSH settings, and makes it the group's primary: the host that stays on, which this Mac and the others connect to."
                     : "Orc installs its runtime on a Linux computer over SSH, with your SSH settings, and adds it to the group.")
                    .foregroundStyle(theme.secondaryText).fixedSize(horizontal: false, vertical: true)
                Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 10) {
                    GridRow {
                        Text("Name").gridColumnAlignment(.trailing)
                        TextField("home-server", text: $name).textFieldStyle(.roundedBorder).focused($focused)
                    }
                    GridRow {
                        Text("SSH destination")
                        TextField(name.isEmpty ? "user@host, or a Host in ~/.ssh/config" : name, text: $ssh).textFieldStyle(.roundedBorder)
                    }
                    if asksAddress {
                        GridRow {
                            Text("Address")
                            TextField(primary ? "Where this Mac reaches it: 192.168.1.20" : "Where it reaches this Mac: 192.168.1.10", text: $address)
                                .textFieldStyle(.roundedBorder)
                        }
                    }
                }
                if !name.isEmpty && !validName {
                    DeviceError(theme: theme, message: "Name a host with letters, digits, dots, dashes or underscores.")
                }
                Text("It runs in a session of its own, where SSH can ask for a password or whether to trust the host.")
                    .font(.callout).foregroundStyle(theme.secondaryText)
                HStack {
                    Spacer()
                    Button("Add Host") {
                        perform?(.add(name: name, ssh: ssh.trimmingCharacters(in: .whitespaces), address: asksAddress ? address.trimmingCharacters(in: .whitespaces) : "", primary: primary))
                    }
                    .keyboardShortcut(.defaultAction).buttonStyle(.borderedProminent).disabled(!valid || perform == nil)
                }
            }
            .padding(20)
        }
        .onAppear { focused = true }
    }
}
