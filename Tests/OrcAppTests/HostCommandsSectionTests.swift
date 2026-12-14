import AppKit
import SwiftUI
import XCTest
import OrcKit
@testable import OrcApp

final class HostCommandsSectionTests: XCTestCase {
    /// `exec.settings` as the runtime answers it.
    private let settings: [String: Any] = [
        "hosts": [["name": "laptop", "policy": "ask"], ["name": "build-box", "policy": "allowed"]],
        "approvals": [["id": "3f2a91c0", "from": "laptop", "session": "lead", "summary": "make test", "askedAt": 1_800_000_000_000.0, "approved": false]],
        "log": [
            ["id": "b", "at": 1_800_000_000_000.0, "from": "laptop", "session": "lead", "summary": "make test", "cwd": NSNull(), "result": "waiting for approval", "finishedAt": 1_800_000_000_000.0],
            ["id": "a", "at": 1_799_999_000_000.0, "from": "build-box", "session": NSNull(), "summary": "sh -c 'cargo build --release'", "cwd": "/home/me/orc", "result": "exit 0", "finishedAt": NSNull()]
        ]
    ]

    @MainActor func testShowsEachHostsPolicyTheRequestsWaitingAndWhatOtherHostsStarted() async throws {
        _ = NSApplication.shared
        let commands: HostCommandSettings = try decode(settings)
        XCTAssertEqual(commands.hosts.map(\.policy), [.ask, .allowed])
        XCTAssertEqual(commands.approvals.map(\.summary), ["make test"])
        XCTAssertEqual(commands.log.map(\.session), ["lead", nil])

        let theme = TerminalTheme(background: .init(hex: 0x10151c), foreground: .init(hex: 0xc2cedb))
        let now = Date(timeIntervalSince1970: 1_800_000_060)
        let host = NSHostingView(rootView: HostCommandsSection(commands: commands, theme: theme, now: now, configure: { _, _ in }, answer: { _, _ in })
            .padding(12).frame(width: 560, height: 360, alignment: .topLeading))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 560, height: 360), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.orderFront(nil)
        defer { window.close() }
        try await Task.sleep(for: .milliseconds(200))
        host.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(host.fittingSize.height, 0)
        if let directory = ProcessInfo.processInfo.environment["ORC_WINDOW_SNAPSHOT_DIR"] {
            for appearance in [NSAppearance.Name.aqua, .darkAqua] {
                window.appearance = NSAppearance(named: appearance)
                try await Task.sleep(for: .milliseconds(100))
                let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
                host.cacheDisplay(in: host.bounds, to: bitmap)
                let url = URL(fileURLWithPath: directory)
                try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
                try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                    .write(to: url.appendingPathComponent("host-commands-\(appearance == .aqua ? "light" : "dark").png"))
            }
        }
    }
}
