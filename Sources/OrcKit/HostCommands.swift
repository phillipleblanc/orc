import Foundation

/// What this Mac does with the commands and sessions another host of its group asks to start here.
public enum HostCommandPolicy: String, Codable, CaseIterable, Identifiable {
    case allowed, ask, off
    public var id: Self { self }

    public var title: String {
        switch self {
        case .allowed: "Allowed"
        case .ask: "Ask each time"
        case .off: "Off"
        }
    }
}

/// Each other host's policy, the requests waiting for the owner's answer, and what other hosts started here, newest first.
public struct HostCommandSettings: Decodable, Equatable {
    public struct Host: Decodable, Equatable, Identifiable {
        public let name: String
        public let policy: HostCommandPolicy
        public var id: String { name }
    }

    public struct Approval: Decodable, Equatable, Identifiable {
        public let id: String
        public let from: String
        public let session: String?
        public let summary: String
        public let askedAt: Double
        /// Approved requests run once if asked again within the hour.
        public let approved: Bool
    }

    public struct Entry: Decodable, Equatable, Identifiable {
        public let id: String
        public let at: Double
        public let from: String
        public let session: String?
        public let summary: String
        public let cwd: String?
        public let result: String
    }

    public let hosts: [Host]
    public let approvals: [Approval]
    public let log: [Entry]
}

/// This Mac's say over what the other hosts of its group start on it (`exec.*` on its runtime).
public enum HostCommandsService {
    public static func settings() async throws -> HostCommandSettings {
        try decode(await LocalRPC.call("exec.settings"))
    }

    public static func configure(host: String, policy: HostCommandPolicy) async throws -> HostCommandSettings {
        try decode(await LocalRPC.call("exec.configure", ["host": host, "policy": policy.rawValue]))
    }

    /// Allows a waiting request to run once if asked again, or refuses it.
    public static func answer(_ id: String, allow: Bool) async throws -> HostCommandSettings {
        try decode(await LocalRPC.call("exec.approve", ["id": id, "allow": allow]))
    }
}
