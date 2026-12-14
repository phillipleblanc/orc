import Foundation

public struct OrcError: LocalizedError {
    public let message: String
    public init(_ message: String) { self.message = message }
    public var errorDescription: String? { message }
}

/// A session's name is its identity: notes, board cards and sidebar placement are keyed by it.
public struct Session: Codable, Identifiable, Hashable {
    public var id: String { handle }
    public let handle: String
    public let title: String?
    public let worktreeId: String
    public let worktreePath: String
    public let connected: Bool
    public let writable: Bool
    public let agentIdentity: String?
    public let incarnationId: String?
    /// What its programs report about themselves (OSC 7501), when they do.
    public var programStatus: ProgramStatus? = nil
    /// The folder the session started in.
    public var cwd: String? = nil
    /// Whether its person marked the agent as waiting on something; the mark lasts until the agent next starts working.
    public var markedWaiting: Bool? = nil
    /// The host it runs on, when its runtime is in a group and the listing asked for every host.
    public var host: String? = nil
    /// Whether its host is reachable now; when not, the session is shown as that host last reported it.
    public var hostOnline: Bool? = nil
    /// When its host was last heard from, in Unix milliseconds, while it is unreachable.
    public var hostLastSeenAt: Double? = nil
    public var isMarkedWaiting: Bool { markedWaiting == true }
    public var name: String { title.flatMap { $0.isEmpty ? nil : $0 } ?? handle }
    /// What reaches it through this runtime: its handle, or `NAME@HOST` for another host's session.
    public var address: String { host.map { "\(name)@\($0)" } ?? handle }
    /// Its name, or `NAME@HOST` for another host's session: unique among every host's sessions, and accepted
    /// wherever the runtime takes a session's name.
    public var key: String { Self.key(name: name, host: host) }
    public static func key(name: String, host: String?) -> String { host.map { "\(name)@\($0)" } ?? name }
    /// The keys of the rows of a listing of every host's (`rows` in `result`), whose own host carries no host.
    static func keys(of result: [String: Any], rows: String) -> [String] {
        let own = result["host"] as? String
        return (result[rows] as? [[String: Any]] ?? []).map { row in
            Session.key(name: row["name"] as? String ?? "", host: (row["host"] as? String).flatMap { $0 == own ? nil : $0 })
        }
    }
    /// Whether it can be shown and typed in now: running, on a host that is reachable.
    public var isReachable: Bool { connected && hostOnline != false }
    /// When its host was last heard from, while the host is unreachable.
    public var hostLastSeen: Date? { hostLastSeenAt.map { Date(timeIntervalSince1970: $0 / 1000) } }

    /// The runtime's rule for session names, which are also directory and file names.
    public static func isValidName(_ name: String) -> Bool {
        // Counted and compared like the runtime: UTF-16 length, and NFC scalars rather than canonical equivalence.
        !name.isEmpty && name.utf16.count <= 64 && Array(name.unicodeScalars) == Array(name.precomposedStringWithCanonicalMapping.unicodeScalars)
            && name == name.trimmingCharacters(in: .whitespacesAndNewlines) && !name.hasPrefix(".")
            && !name.contains("/") && !name.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
    }
}

public struct Workspace: Codable, Identifiable, Hashable {
    public let id: String
    public let path: String
    public let displayName: String?
    public let hostId: String?
    public var name: String { displayName ?? URL(fileURLWithPath: path).lastPathComponent }
}

public func shellQuote(_ value: String) -> String {
    "'" + value.replacingOccurrences(of: "'", with: "'\"'\"'") + "'"
}

public func jsonData(_ value: Any) throws -> Data {
    try JSONSerialization.data(withJSONObject: value, options: [.sortedKeys, .fragmentsAllowed])
}

public func jsonObject(_ data: Data) throws -> [String: Any] {
    guard let value = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
        throw OrcError("The runtime returned an invalid object.")
    }
    return value
}

public func decode<T: Decodable>(_ value: Any, as: T.Type = T.self) throws -> T {
    try JSONDecoder().decode(T.self, from: jsonData(value))
}

public struct SessionListing: Decodable {
    public let terminals: [Session]
    public let totalCount: Int
    public let truncated: Bool
    /// This runtime's host in its group, in a listing of every host's sessions.
    public var host: String? = nil
}

/// A project as its host lists it (`repo.list`), with that host in a listing of every host's projects.
public struct HostProject: Decodable, Hashable {
    public let id: String
    public let displayName: String?
    public let path: String
    public var host: String? = nil
    public var hostOnline: Bool? = nil
}

/// An optional MCP config of a project: `.mcp/NAME.json` and the servers it names, or why it cannot be used.
public struct McpConfig: Decodable, Hashable, Identifiable {
    public let name: String
    public let path: String
    public let servers: [String]
    public let error: String?
    public var id: String { name }
}

/// A message a session asked Orc to show as a notification (`orc notify`).
public struct SessionNotification: Decodable, Hashable {
    public let id: String
    /// The name of the session that sent it, or nil when `orc notify` ran outside a session.
    public let session: String?
    /// The session's handle, when a session had that name.
    public let handle: String?
    public let message: String
}

/// Where a desktop is in the runtime's notifications: the `latest` it has seen from the frontend `runtimeId`.
public struct NotificationCursor: Codable, Equatable {
    public let runtimeId: String
    public let latest: Int
    public init(runtimeId: String, latest: Int) { self.runtimeId = runtimeId; self.latest = latest }
}

/// The rows another host's session last showed the group, for while that host is away.
public struct LastScreen: Decodable, Equatable, Sendable {
    public let rows: [String]
    /// When it was taken, in Unix milliseconds.
    public let at: Double?
    public var takenAt: Date? { at.map { Date(timeIntervalSince1970: $0 / 1000) } }
}

public struct SessionService {
    public init() {}
    /// The last screen the group saw of `session`, which runs on another host.
    public func lastScreen(_ session: Session) async throws -> LastScreen {
        try decode(await LocalRPC.call("terminal.lastScreen", ["terminal": session.address]))
    }
    /// This runtime's sessions, or with `hosts` every host's in its group, where only another host's carry `host`.
    public func list(hosts: Bool = false) async throws -> SessionListing {
        let listing: SessionListing = try decode(await LocalRPC.call("terminal.list", hosts ? ["limit": 10000, "hosts": true] : ["limit": 10000]))
        guard let own = listing.host else { return listing }
        let terminals = listing.terminals.map { session -> Session in
            guard session.host == own else { return session }
            var local = session
            local.host = nil; local.hostOnline = nil; local.hostLastSeenAt = nil
            return local
        }
        return SessionListing(terminals: terminals, totalCount: listing.totalCount, truncated: listing.truncated, host: own)
    }
    /// The projects of every other host in this runtime's group.
    public func hostProjects() async throws -> [HostProject] {
        let result = try await LocalRPC.call("repo.list", ["hosts": true])
        let own = result["host"] as? String
        return try decode(result["repos"] ?? [], as: [HostProject].self).filter { $0.host != nil && $0.host != own }
    }
    public func workspaces() async throws -> [Workspace] {
        let result = try await LocalRPC.call("worktree.list", ["limit": 10000])
        return try decode(result["worktrees"] ?? [])
    }
    /// A folder on this Mac.
    public func registerProject(at directory: URL) async throws -> Workspace {
        let path = directory.standardizedFileURL.resolvingSymlinksInPath()
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: path.path, isDirectory: &isDirectory), isDirectory.boolValue else {
            throw OrcError("Choose an existing project directory.")
        }
        _ = try await LocalRPC.call("repo.add", ["path": path.path], timeout: 60)
        let projects = try await workspaces()
        guard let project = projects.first(where: { $0.path == path.path && ($0.hostId == nil || $0.hostId == "local") }) else {
            throw OrcError("The runtime accepted project registration but has not listed it yet. Check `orc projects` before trying again.")
        }
        return project
    }
    /// Starts a session in `worktree`, on this host or on `host` of its group, where `worktree` is that host's
    /// project folder.
    public func create(name: String, worktree: String, command: String?, mcp: [String] = [], host: String? = nil) async throws -> String {
        var params: [String: Any] = ["title": try validatedName(name), "worktree": worktree, "clientMutationId": UUID().uuidString]
        if let command, !command.isEmpty { params["command"] = command }
        if !mcp.isEmpty { params["mcp"] = mcp }
        if let host { params["host"] = host }
        let response = try await LocalRPC.call("terminal.create", params, timeout: 60)
        guard let handle = (response["terminal"] as? [String: Any])?["handle"] as? String else {
            throw OrcError("The runtime did not return the created session. Check `orc list` before retrying.")
        }
        return handle
    }
    /// Renaming changes the session's identity; the runtime moves its notes with it.
    public func rename(handle: String, name: String) async throws {
        _ = try await LocalRPC.call("terminal.rename", ["terminal": handle, "title": try validatedName(name)])
    }
    /// Marks an agent as waiting on something, or clears the mark.
    public func markWaiting(handle: String, _ waiting: Bool) async throws {
        _ = try await LocalRPC.call("terminal.markWaiting", ["terminal": handle, "waiting": waiting])
    }
    /// The optional MCP configs of a project (`.mcp/NAME.json`) that an agent can add to its own servers.
    public func mcpConfigs(worktree: String, host: String? = nil) async throws -> [McpConfig] {
        try decode(await LocalRPC.call("mcp.list", host.map { ["project": worktree, "host": $0] } ?? ["project": worktree])["configs"] ?? [])
    }
    /// The notifications sessions asked Orc to show since `cursor`, and the cursor to ask from next. Without a cursor,
    /// or with one from an earlier frontend, the newest few, which arrived while Orc was closed.
    public func notifications(after cursor: NotificationCursor?) async throws -> (notifications: [SessionNotification], cursor: NotificationCursor) {
        let result = try await LocalRPC.call("notify.since", cursor.map { ["after": $0.latest] } ?? [:])
        guard let runtimeId = result["runtimeId"] as? String, let latest = result["latest"] as? Int else {
            throw OrcError("The runtime returned no notification cursor.")
        }
        if let cursor, cursor.runtimeId != runtimeId { return try await notifications(after: nil) }
        return (try decode(result["notifications"] ?? []), NotificationCursor(runtimeId: runtimeId, latest: latest))
    }
    /// Ends the session and the program running in it. A closed agent session can be reopened.
    public func close(handle: String) async throws {
        _ = try await LocalRPC.call("terminal.close", ["terminal": handle])
    }
    /// Ends a session and starts it again under its name; an agent continues its conversation. Returns the new handle.
    public func restart(handle: String) async throws -> String {
        let result = try await LocalRPC.call("terminal.restart", ["terminal": handle], timeout: 60)
        guard let restarted = (result["restart"] as? [String: Any])?["handle"] as? String else {
            throw OrcError("The runtime did not return the restarted session. Check `orc list` before retrying.")
        }
        return restarted
    }
    func validatedName(_ name: String) throws -> String {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard Session.isValidName(name) else {
            throw OrcError("Choose a session name of 1–64 characters without \"/\" or control characters, not starting with \".\".")
        }
        return name
    }
}
