import XCTest
import OrcKit
@testable import OrcApp

final class DeviceBandTests: XCTestCase {
    private let now = Date(timeIntervalSince1970: 1_800_000_000)
    private let day: Double = 24 * 60 * 60 * 1000

    private func phone(_ id: String, seenDaysAgo: Double?, connected: Bool = false) throws -> PhoneDevice {
        try decode(["deviceId": id, "name": "Phone", "pairedAt": now.timeIntervalSince1970 * 1000 - 90 * day,
                    "lastSeenAt": seenDaysAgo.map { now.timeIntervalSince1970 * 1000 - $0 * day } ?? 0, "connected": connected])
    }

    private func computer(_ id: String, seenDaysAgo: Double?, connected: Bool = false) throws -> DesktopDevice {
        try decode(["deviceId": id, "name": id, "pairedAt": now.timeIntervalSince1970 * 1000 - 90 * day,
                    "lastSeenAt": seenDaysAgo.map { now.timeIntervalSince1970 * 1000 - $0 * day } ?? 0, "connected": connected])
    }

    func testDevicesAreGroupedByWhenTheyLastUsedThisMacAndTheMacsThisOneShowsComeLast() throws {
        let phones = [try phone("old", seenDaysAgo: 69), try phone("now", seenDaysAgo: 0.1, connected: true), try phone("unused", seenDaysAgo: nil)]
        let computers = [try computer("pc", seenDaysAgo: 3), try computer("studio", seenDaysAgo: 0.01, connected: true),
                         try computer("laptop", seenDaysAgo: 1), try computer("tower", seenDaysAgo: 31)]
        let host: RemoteHost = try decode(["id": UUID().uuidString, "name": "Mac mini", "endpoint": "ws://mac-mini.local:6768",
                                           "publicKeyB64": "k", "deviceToken": "t"])
        let groups = DeviceBand.groups(phones: phones, computers: computers, hosts: [host], now: now)
        XCTAssertEqual(groups.map(\.band), [.connected, .recent, .stale, .waiting, .macs])
        XCTAssertEqual(groups.map { $0.rows.map(\.id) }, [["studio", "now"], ["laptop", "pc"], ["tower", "old"], ["unused"], [host.id]])
        XCTAssertEqual(groups[0].rows.map(\.kind), [.computer, .phone])
        XCTAssertEqual(groups[4].rows[0].endpoint, "ws://mac-mini.local:6768")
    }

    func testOnlyBandsWithDevicesAreListed() throws {
        XCTAssertEqual(DeviceBand.groups(phones: [], computers: [], hosts: [], now: now), [])
        let groups = DeviceBand.groups(phones: [try phone("unused", seenDaysAgo: nil)], computers: [], hosts: [], now: now)
        XCTAssertEqual(groups.map(\.band), [.waiting])
    }
}
