import Foundation

/// This Mac's runtime's place in a group of hosts, and the other hosts, from `host.list`.
public struct HostGroup: Decodable, Equatable {
    public struct Host: Decodable, Equatable, Identifiable {
        public let name: String
        public let role: String
        public let online: Bool
        public let lastSeenAt: Double?
        public let version: String?
        public let sessions: Int
        public var id: String { name }
    }

    public let name: String
    public let version: String?
    /// `primary`, `member` or `alone`.
    public let role: String
    public let primary: String?
    public let connected: Bool?
    public let error: String?
    public let hosts: [Host]

    public static func load() async throws -> HostGroup {
        try decode(await LocalRPC.call("host.list"))
    }
}

/// `orc host` commands, run in a session of their own so that SSH can ask for what it needs and the output stays.
public enum HostCommand {
    case add(name: String, ssh: String, address: String, primary: Bool)
    case update(name: String)
    case remove(name: String)

    /// The session's shell command, with `orc` the one at `orc`; a shell stays once the command is done. The login
    /// shell runs it, so it is in words fish and POSIX shells both read.
    public func shellCommand(orc: String) -> String {
        var words = [orc, "host"]
        switch self {
        case let .add(name, ssh, address, primary):
            words += ["add", name]
            if primary { words.append("--primary") }
            if !ssh.isEmpty, ssh != name { words += ["--ssh", ssh] }
            if !address.isEmpty { words += ["--address", address] }
        case let .update(name): words += ["update", name]
        case let .remove(name): words += ["remove", name]
        }
        return words.map(Self.quoted).joined(separator: " ") + "; exec $SHELL -l"
    }

    /// The session's name.
    public var sessionName: String {
        switch self {
        case let .add(name, _, _, _): "add-host-\(name)"
        case let .update(name): "update-host-\(name)"
        case let .remove(name): "remove-host-\(name)"
        }
    }

    static func quoted(_ word: String) -> String {
        word.allSatisfy { $0.isLetter || $0.isNumber || "@%+=:,./_-".contains($0) } && !word.isEmpty
            ? word : "'" + word.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }
}

extension SessionService {
    /// Starts a session in the home folder running `command` in the user's shell, named `name` or, when a session has
    /// that name, `name-2` and so on, and returns its handle.
    public func run(name: String, command: String) async throws -> String {
        let listing: SessionListing = try decode(await LocalRPC.call("terminal.list", ["limit": 10000]))
        let taken = Set(listing.terminals.map(\.name))
        let free = ([name] + (2...99).map { "\(name)-\($0)" }).first { !taken.contains($0) } ?? name
        let params: [String: Any] = ["title": try validatedName(free), "command": command, "clientMutationId": UUID().uuidString]
        let response = try await LocalRPC.call("terminal.create", params, timeout: 60)
        guard let handle = (response["terminal"] as? [String: Any])?["handle"] as? String else {
            throw OrcError("The runtime did not return the created session. Check `orc list` before retrying.")
        }
        return handle
    }
}
