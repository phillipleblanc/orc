import AppKit
import XCTest
import OrcKit
@testable import OrcApp

final class TerminalCacheTests: XCTestCase {
    private func session(_ name: String) throws -> Session {
        try decode(["handle": "term-" + name, "title": name, "worktreeId": "fixture", "worktreePath": "/tmp",
                    "connected": true, "writable": true])
    }

    /// Hosts a cache whose terminals run `command` instead of attaching to a runtime, and `running` in place of
    /// the runtime's answer to whether a session still runs.
    @MainActor private func hostedCache(command: String = "sleep 60", running: @escaping @MainActor () -> Bool = { true }) -> (TerminalCache, NSWindow) {
        _ = NSApplication.shared
        let cache = TerminalCache(makeTerminal: { GhosttyView(session: $0, command: command) }, isRunning: { _ in running() })
        let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 640, height: 400), styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = cache.container
        window.orderFront(nil)
        return (cache, window)
    }

    @MainActor func testSwitchingBackReusesTheTerminalAndOnlyTheShownOneIsVisibleAndSized() throws {
        let (cache, window) = hostedCache()
        defer { cache.keep([]); window.close() }
        let a = try session("a"), b = try session("b")
        cache.show(a)
        let first = try XCTUnwrap(cache.terminal(for: a.handle))
        XCTAssertFalse(first.isDetached)
        cache.show(b)
        let second = try XCTUnwrap(cache.terminal(for: b.handle))
        XCTAssertTrue(first.isHidden)
        XCTAssertFalse(second.isHidden)
        cache.show(a)
        XCTAssertTrue(cache.terminal(for: a.handle) === first, "switching back must reuse the terminal")
        XCTAssertFalse(first.isHidden)
        XCTAssertTrue(second.isHidden)
        XCTAssertEqual(cache.handles, [a.handle, b.handle])

        // Resizing the window resizes only the shown terminal.
        let hiddenFrame = second.frame
        window.setContentSize(NSSize(width: 800, height: 500))
        cache.container.layoutSubtreeIfNeeded()
        XCTAssertEqual(first.frame.size, cache.container.bounds.size)
        XCTAssertEqual(second.frame, hiddenFrame)
    }

    @MainActor func testKeepsTheTenMostRecentlyShownAndDropsEndedSessions() throws {
        let (cache, window) = hostedCache()
        defer { cache.keep([]); window.close() }
        let sessions = try (0...10).map { try session("s\($0)") }
        for session in sessions.prefix(10) { cache.show(session) }
        let s0 = try XCTUnwrap(cache.terminal(for: sessions[0].handle))
        let s1 = try XCTUnwrap(cache.terminal(for: sessions[1].handle))
        cache.show(sessions[0])
        cache.show(sessions[10])
        XCTAssertEqual(cache.handles.count, TerminalCache.limit)
        XCTAssertTrue(cache.terminal(for: sessions[0].handle) === s0, "a recently shown terminal is kept")
        XCTAssertNil(cache.terminal(for: sessions[1].handle), "the least recently shown terminal is dropped")
        XCTAssertTrue(s1.isDetached)
        XCTAssertNil(s1.superview)

        cache.keep(Array(sessions.dropFirst(5)))
        XCTAssertEqual(Set(cache.handles), Set(sessions[5...10].map(\.handle)))
        XCTAssertTrue(s0.isDetached)
    }

    @MainActor func testAKilledTerminalStartsAgainOnlyWhileItsSessionRuns() async throws {
        let pids = FileManager.default.temporaryDirectory.appendingPathComponent("orc-reattach-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: pids) }
        var running = true
        let (cache, window) = hostedCache(command: Self.recordingPID(to: pids, then: "exec sleep 60"), running: { running })
        defer { cache.keep([]); window.close() }
        let a = try session("a")
        cache.show(a)
        let first = try XCTUnwrap(cache.terminal(for: a.handle))
        let started = try await Self.pid(1, in: pids)
        let pid = try XCTUnwrap(started, "the terminal did not start its command")
        try await Task.sleep(for: .milliseconds(Int(TerminalCache.reattachAfterMilliseconds) + 200))
        kill(pid, SIGTERM)

        let restarted = try await Self.pid(2, in: pids)
        let replacement = try XCTUnwrap(restarted, "the killed terminal did not start again")
        let second = try XCTUnwrap(cache.terminal(for: a.handle))
        XCTAssertFalse(second === first, "the killed terminal must be replaced")
        XCTAssertTrue(first.isDetached)
        XCTAssertFalse(second.isHidden)
        XCTAssertTrue(window.firstResponder === second, "the new terminal takes the keyboard the killed one had")
        XCTAssertEqual(kill(replacement, 0), 0, "the new terminal runs its command")

        // Once the session has ended, its terminal stays as its program left it.
        running = false
        try await Task.sleep(for: .milliseconds(Int(TerminalCache.reattachAfterMilliseconds) + 200))
        kill(replacement, SIGTERM)
        try await Task.sleep(for: .seconds(1))
        XCTAssertTrue(cache.terminal(for: a.handle) === second)
        XCTAssertEqual(try Self.pids(in: pids).count, 2)
    }

    /// The shown session's terminal takes the keyboard when another session is shown, and never from the session's
    /// quick terminal: not when the shown session is shown again, as on each update of it, and not when its terminal
    /// starts again.
    @MainActor func testTheSessionsTerminalNeverTakesTheKeyboardFromItsQuickTerminal() async throws {
        let pids = FileManager.default.temporaryDirectory.appendingPathComponent("orc-reattach-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: pids) }
        _ = NSApplication.shared
        let cache = TerminalCache(makeTerminal: { GhosttyView(session: $0, command: Self.recordingPID(to: pids, then: "exec sleep 60")) },
                                  isRunning: { _ in true })
        let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 640, height: 400), styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let root = NSView(frame: NSRect(x: 0, y: 0, width: 640, height: 400))
        window.contentView = root
        cache.container.frame = root.bounds
        root.addSubview(cache.container)
        window.orderFront(nil)
        let a = try session("a"), b = try session("b")
        let quick = GhosttyView(session: a, command: "sleep 60")
        defer { quick.detach(); quick.removeFromSuperview(); cache.keep([]); window.close() }

        cache.show(a)
        let first = try XCTUnwrap(cache.terminal(for: a.handle))
        XCTAssertTrue(window.firstResponder === first)
        quick.frame = NSRect(x: 300, y: 20, width: 320, height: 200)
        root.addSubview(quick)
        XCTAssertTrue(window.firstResponder === quick, "a new quick terminal takes the keyboard")

        cache.show(a)
        XCTAssertTrue(window.firstResponder === quick, "showing the session again leaves the keyboard with its quick terminal")

        let started = try await Self.pid(1, in: pids)
        let pid = try XCTUnwrap(started, "the terminal did not start its command")
        try await Task.sleep(for: .milliseconds(Int(TerminalCache.reattachAfterMilliseconds) + 200))
        kill(pid, SIGTERM)
        let restarted = try await Self.pid(2, in: pids)
        XCTAssertNotNil(restarted, "the killed terminal did not start again")
        let second = try XCTUnwrap(cache.terminal(for: a.handle))
        XCTAssertFalse(second === first)
        XCTAssertTrue(window.firstResponder === quick, "a terminal started again leaves the keyboard with the quick terminal")

        cache.show(b)
        XCTAssertTrue(window.firstResponder === cache.terminal(for: b.handle), "showing another session gives its terminal the keyboard")
    }

    @MainActor func testATerminalWhoseProgramExitsAtOnceIsNotStartedAgain() async throws {
        let pids = FileManager.default.temporaryDirectory.appendingPathComponent("orc-reattach-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: pids) }
        let (cache, window) = hostedCache(command: Self.recordingPID(to: pids, then: "exit 1"))
        defer { cache.keep([]); window.close() }
        let a = try session("a")
        cache.show(a)
        let first = try XCTUnwrap(cache.terminal(for: a.handle))
        let started = try await Self.pid(1, in: pids)
        XCTAssertNotNil(started, "the terminal did not start its command")
        try await Task.sleep(for: .seconds(1))
        XCTAssertTrue(cache.terminal(for: a.handle) === first)
        XCTAssertEqual(try Self.pids(in: pids).count, 1)
    }

    /// A terminal command that appends its process ID to `file`, then runs `rest` in the same process.
    static func recordingPID(to file: URL, then rest: String) -> String {
        "/bin/sh -c " + shellQuote("echo $$ >> " + shellQuote(file.path) + "; " + rest)
    }

    static func pids(in file: URL) throws -> [pid_t] {
        guard FileManager.default.fileExists(atPath: file.path) else { return [] }
        return try String(contentsOf: file, encoding: .utf8).split(separator: "\n").compactMap { pid_t($0) }
    }

    /// The `count`th process ID recorded in `file`, once it is there, or nil after `timeout`.
    static func pid(_ count: Int, in file: URL, timeout: Duration = .seconds(10)) async throws -> pid_t? {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            let recorded = try pids(in: file)
            if recorded.count >= count { return recorded[count - 1] }
            try await Task.sleep(for: .milliseconds(50))
        }
        return nil
    }
}
