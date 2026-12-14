import AppKit
import SwiftUI
import XCTest
import OrcKit
@testable import OrcApp

final class HostsSectionTests: XCTestCase {
    /// `host.list` as a member's runtime answers it.
    private let listing: [String: Any] = [
        "name": "laptop", "version": "0.1.0+aaaa", "role": "member", "primary": "home-server", "connected": true, "error": NSNull(),
        "hosts": [
            ["name": "home-server", "role": "primary", "online": true, "lastSeenAt": 1_800_000_000_000.0, "version": "0.1.0+aaaa", "sessions": 4, "agents": 2],
            ["name": "build-box", "role": "member", "online": false, "lastSeenAt": 1_799_996_400_000.0, "version": "0.1.0+bbbb", "sessions": 1, "agents": 0],
            ["name": "new-box", "role": "member", "online": false, "lastSeenAt": NSNull(), "version": NSNull(), "sessions": 0, "agents": 0]
        ],
        "queued": [], "failures": []
    ]

    func testHostCommandsRunTheBundledOrcAndLeaveAShell() {
        XCTAssertEqual(HostCommand.add(name: "home-server", ssh: "me@10.0.0.2", address: "10.0.0.2", primary: true).shellCommand(orc: "/Applications/Orc.app/Contents/Resources/orc"),
                       "/Applications/Orc.app/Contents/Resources/orc host add home-server --primary --ssh me@10.0.0.2 --address 10.0.0.2; exec \"${SHELL:-/bin/sh}\" -l")
        XCTAssertEqual(HostCommand.add(name: "box", ssh: "box", address: "", primary: false).shellCommand(orc: "/Apps/My Orc.app/orc"),
                       "'/Apps/My Orc.app/orc' host add box; exec \"${SHELL:-/bin/sh}\" -l")
        XCTAssertEqual(HostCommand.remove(name: "it's").shellCommand(orc: "orc"), "orc host remove 'it'\\''s'; exec \"${SHELL:-/bin/sh}\" -l")
        XCTAssertEqual(HostCommand.update(name: "box").sessionName, "update-host-box")
    }

    @MainActor func testShowsEachHostItsStateAndWhetherItRunsThisMacsOrc() async throws {
        _ = NSApplication.shared
        let group: HostGroup = try decode(listing)
        XCTAssertEqual(group.hosts.map(\.name), ["home-server", "build-box", "new-box"])
        XCTAssertEqual(group.hosts.map(\.version), ["0.1.0+aaaa", "0.1.0+bbbb", nil])
        XCTAssertNil(group.hosts[2].lastSeenAt)

        let theme = TerminalTheme(background: .init(hex: 0xfafafa), foreground: .init(hex: 0x1d2228))
        let now = Date(timeIntervalSince1970: 1_800_000_060)
        let host = NSHostingView(rootView: HostsSection(group: group, theme: theme, now: now, perform: { _ in })
            .padding(12).frame(width: 616, height: 200, alignment: .topLeading).background(theme.background.color))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 616, height: 200), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.orderFront(nil)
        defer { window.close() }
        try await Task.sleep(for: .milliseconds(200))
        host.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(host.fittingSize.height, 0)
        if let directory = ProcessInfo.processInfo.environment["ORC_WINDOW_SNAPSHOT_DIR"] {
            window.appearance = NSAppearance(named: .aqua)
            try await Task.sleep(for: .milliseconds(100))
            let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
            let url = URL(fileURLWithPath: directory)
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            try XCTUnwrap(bitmap.representation(using: .png, properties: [:])).write(to: url.appendingPathComponent("hosts.png"))
        }
    }
}
