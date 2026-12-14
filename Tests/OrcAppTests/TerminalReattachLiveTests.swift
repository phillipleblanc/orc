import AppKit
import XCTest
import OrcKit
@testable import OrcApp

final class TerminalReattachLiveTests: XCTestCase {
    private func isolatedWorktree() throws -> String {
        let env = ProcessInfo.processInfo.environment
        guard env["ORC_LIVE_TESTS"] == "1", env["ORC_RUNTIME_DIR"] != nil,
              env["ORC_CONFIG_DIR"] != nil, let worktree = env["ORC_TEST_WORKTREE"] else {
            throw XCTSkip("Set ORC_LIVE_TESTS=1 with a disposable ORC_RUNTIME_DIR and ORC_CONFIG_DIR to run live integration tests.")
        }
        let daily = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".config/orc/runtime").standardizedFileURL
        guard RuntimeMetadata.directory.standardizedFileURL != daily else { throw OrcError("Live tests refuse the daily runtime profile.") }
        return worktree
    }

    /// The `orc` command `cargo build` made in `cli/`, unless `ORC_TEST_CLI` names another.
    private var cli: String {
        ProcessInfo.processInfo.environment["ORC_TEST_CLI"] ?? URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("cli/target/debug/orc").path
    }

    @MainActor func testAKilledAttachReconnectsWhileItsSessionRuns() async throws {
        let worktree = try isolatedWorktree()
        let service = SessionService()
        let handle = try await service.create(name: "orc-reattach-" + UUID().uuidString.prefix(8), worktree: "path:" + worktree, command: nil)
        var closed = false
        defer { if !closed { Task { _ = try? await LocalRPC.call("terminal.close", ["terminal": handle]) } } }
        let listed = try await service.list().terminals
        let session = try XCTUnwrap(listed.first { $0.handle == handle })
        let pids = FileManager.default.temporaryDirectory.appendingPathComponent("orc-reattach-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: pids) }
        let attach = "exec " + shellQuote(cli) + " attach " + shellQuote(handle) + " --no-session-switch"
        _ = NSApplication.shared
        let cache = TerminalCache { GhosttyView(session: $0, command: TerminalCacheTests.recordingPID(to: pids, then: attach)) }
        let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 640, height: 400), styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = cache.container
        window.orderFront(nil)
        defer { cache.keep([]); window.close() }

        cache.show(session)
        let first = try XCTUnwrap(cache.terminal(for: handle))
        let started = try await TerminalCacheTests.pid(1, in: pids)
        let pid = try XCTUnwrap(started, "the view did not start orc attach")
        try await Task.sleep(for: .seconds(2))
        kill(pid, SIGTERM)
        let restarted = try await TerminalCacheTests.pid(2, in: pids)
        let replacement = try XCTUnwrap(restarted, "the view did not reconnect")
        XCTAssertFalse(cache.terminal(for: handle) === first, "the view must reconnect")
        try await Task.sleep(for: .seconds(1))
        XCTAssertEqual(kill(replacement, 0), 0, "the new attach must stay connected")

        // Closing the session ends its view for good.
        try await service.close(handle: handle)
        closed = true
        try await Task.sleep(for: .seconds(3))
        XCTAssertEqual(try TerminalCacheTests.pids(in: pids).count, 2)
    }
}
