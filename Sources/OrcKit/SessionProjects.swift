import Foundation

/// Which project each session is in. Projects are shared across hosts: another host's session is in this host's
/// project of the same name, and one only other hosts have is a project of its own, by name.
public struct SessionProjects {
    /// The projects that have sessions, by name.
    public let projects: [Workspace]
    private let byHandle: [String: Workspace]

    public init(sessions: [Session], workspaces: [Workspace], hostProjects: [HostProject] = []) {
        let byID = Dictionary(workspaces.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let byName = Dictionary(workspaces.map { ($0.name, $0) }, uniquingKeysWith: { first, _ in first })
        // A session's worktree is `PROJECT::PATH`; its project's name is the host's when the session is in its folder.
        let named = Dictionary(hostProjects.compactMap { project in project.host.map { ("\($0)\u{0}\(project.id)::\(project.path)", project) } },
                               uniquingKeysWith: { first, _ in first })
        var assigned: [String: Workspace] = [:]
        for session in sessions {
            if let host = session.host {
                let name = named["\(host)\u{0}\(session.worktreeId)"]?.displayName ?? URL(fileURLWithPath: session.worktreePath).lastPathComponent
                assigned[session.handle] = byName[name] ?? Workspace(id: "name:" + name, path: session.worktreePath, displayName: name, hostId: host)
            } else {
                assigned[session.handle] = byID[session.worktreeId]
                    ?? Workspace(id: session.worktreeId, path: session.worktreePath, displayName: nil, hostId: nil)
            }
        }
        byHandle = assigned
        projects = Dictionary(assigned.values.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first }).values.sorted {
            let comparison = $0.name.localizedStandardCompare($1.name)
            return comparison == .orderedSame ? $0.id < $1.id : comparison == .orderedAscending
        }
    }

    public func project(of session: Session) -> Workspace? { byHandle[session.handle] }
}
