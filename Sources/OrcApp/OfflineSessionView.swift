import OrcKit
import SwiftUI

/// Another host's session while that host is away: the last screen the group saw of it, when it was taken, and why
/// it can't be typed in.
struct OfflineSessionView: View {
    let session: Session
    let host: String
    let theme: TerminalTheme
    @State private var screen: LastScreen?
    @State private var loaded = false

    var body: some View {
        Group {
            if let screen, !screen.rows.isEmpty {
                VStack(spacing: 0) {
                    banner(taken: screen.takenAt)
                    ScrollView([.vertical, .horizontal]) {
                        Text(screen.rows.joined(separator: "\n"))
                            .font(.system(size: 13, design: .monospaced))
                            .foregroundStyle(theme.foreground.color.opacity(0.7))
                            .textSelection(.enabled)
                            .fixedSize()
                            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                            .padding(12)
                    }
                }
            } else if loaded {
                ContentUnavailableView("\(host) Is Offline", systemImage: "bolt.horizontal.circle",
                                       description: Text("\(session.name) runs on \(host), which this Mac last heard from \(lastHeard). Orc shows it again when \(host) is back."))
            } else {
                Color.clear
            }
        }
        .task(id: session.key) {
            screen = try? await SessionService().lastScreen(session)
            loaded = true
        }
    }

    private var lastHeard: String {
        session.hostLastSeen.map { $0.formatted(.relative(presentation: .named)) } ?? "a while ago"
    }

    private func banner(taken: Date?) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: "bolt.horizontal.circle")
            VStack(alignment: .leading, spacing: 2) {
                Text("\(host) is offline, so \(session.name) can't be typed in until it is back.").fontWeight(.medium)
                Text(taken.map { "Its screen as of \(Self.time($0)). This Mac last heard from \(host) \(lastHeard)." }
                     ?? "This Mac last heard from \(host) \(lastHeard).")
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
        }
        .font(.callout)
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(theme.foreground.color.opacity(0.06))
    }

    private static func time(_ date: Date) -> String {
        Calendar.current.isDateInToday(date) ? date.formatted(date: .omitted, time: .shortened)
                                             : date.formatted(date: .abbreviated, time: .shortened)
    }
}
