import XCTest
@testable import OrcKit

final class SessionProjectsTests: XCTestCase {
    private func session(_ id: String, project: String, path: String = "/code/project", connected: Bool = true, host: String? = nil) -> Session {
        var session = Session(handle: id, title: id, worktreeId: project, worktreePath: path, connected: connected,
                              writable: connected, agentIdentity: nil, incarnationId: nil)
        session.host = host
        return session
    }

    func testOnlyProjectsWithSessionsAreListedUsingWorkspaceNamesAndStableIDs() {
        let sessions = [session("a", project: "spice"), session("b", project: "spice"),
                        session("c", project: "orc", connected: false),
                        session("d", project: "unlisted", path: "/code/zebra")]
        let workspaces = [Workspace(id: "spice", path: "/code/project", displayName: "Spice.ai", hostId: nil),
                          Workspace(id: "orc", path: "/code/project", displayName: "Orc", hostId: "remote"),
                          Workspace(id: "empty", path: "/code/empty", displayName: nil, hostId: nil)]
        let projects = SessionProjects(sessions: sessions, workspaces: workspaces).projects
        XCTAssertEqual(projects.map(\.id), ["orc", "spice", "unlisted"])
        XCTAssertEqual(projects.map(\.name), ["Orc", "Spice.ai", "zebra"])
        XCTAssertTrue(SessionProjects(sessions: [], workspaces: workspaces).projects.isEmpty)
    }

    func testAnotherHostsSessionIsInThisHostsProjectOfTheSameName() {
        let workspaces = [Workspace(id: "p1::/Users/me/code/spiceai", path: "/Users/me/code/spiceai", displayName: "spiceai", hostId: nil)]
        let hostProjects = [HostProject(id: "p9", displayName: "spiceai", path: "/home/me/src/spice", host: "box"),
                            HostProject(id: "p8", displayName: "infra", path: "/home/me/infra", host: "box")]
        let local = session("a", project: "p1::/Users/me/code/spiceai", path: "/Users/me/code/spiceai")
        let remote = session("b", project: "p9::/home/me/src/spice", path: "/home/me/src/spice", host: "box")
        let onlyThere = session("c", project: "p8::/home/me/infra", path: "/home/me/infra", host: "box")
        // A session in a folder of no project there is named by its folder.
        let folder = session("d", project: "folders::/home/me/scratch", path: "/home/me/scratch", host: "box")
        let projects = SessionProjects(sessions: [local, remote, onlyThere, folder], workspaces: workspaces, hostProjects: hostProjects)
        XCTAssertEqual(projects.project(of: remote)?.id, "p1::/Users/me/code/spiceai")
        XCTAssertEqual(projects.project(of: onlyThere).map { [$0.id, $0.name] }, ["name:infra", "infra"])
        XCTAssertEqual(projects.project(of: folder)?.name, "scratch")
        XCTAssertEqual(projects.projects.map(\.name), ["infra", "scratch", "spiceai"])
        let sections = SessionSidebarOrder().sections(of: [local, remote, onlyThere, folder], projects: projects)
        XCTAssertEqual(sections.first { $0.project.name == "spiceai" }?.rows.map(\.session.handle).sorted(), ["a", "b"])
    }

    func testAChildOnAnotherHostIsUnderItsParent() {
        func named(_ handle: String, _ name: String, host: String?) -> Session {
            let path = host == nil ? "/Users/me/code/spiceai" : "/home/me/src/spiceai"
            var session = Session(handle: handle, title: name, worktreeId: (host == nil ? "p1::" : "p9::") + path, worktreePath: path,
                                  connected: true, writable: true, agentIdentity: nil, incarnationId: nil)
            session.host = host
            return session
        }
        let workspaces = [Workspace(id: "p1::/Users/me/code/spiceai", path: "/Users/me/code/spiceai", displayName: "spiceai", hostId: nil)]
        let parent = named("a", "lead", host: nil), there = named("b", "lead-review", host: "box"), here = named("c", "lead-fix", host: nil)
        let rows = SessionSidebarOrder().sections(of: [parent, there, here], workspaces: workspaces).flatMap(\.rows)
        XCTAssertEqual(rows.map(\.session.handle), ["a", "b", "c"])
        XCTAssertEqual(rows.map(\.parentID), [nil, parent.id, parent.id])
        // The parent's name on the child's own host wins; a name on two other hosts names no parent.
        let alsoThere = named("d", "lead", host: "box")
        XCTAssertEqual(SessionHierarchy(sessions: [parent, alsoThere, there]).parent(of: there)?.handle, "d")
        let elsewhere = named("e", "lead-review", host: "studio")
        XCTAssertNil(SessionHierarchy(sessions: [parent, alsoThere, elsewhere]).parent(of: elsewhere))
        // Another host's session of the same name leaves this host's name unique, so it can still have children.
        XCTAssertTrue(SessionHierarchy(sessions: [parent, alsoThere]).canCreateChild(of: parent))
    }
}
