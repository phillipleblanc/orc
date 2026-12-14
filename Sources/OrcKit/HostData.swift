import Foundation

/// What Orc reads and writes on the disk of the host a session runs on: this Mac's own files, or another host's through
/// this Mac's runtime (`orc.host-data.v1`), named by `host`.
public enum HostData {
    /// The largest file another host sends or takes in one request.
    public static let maximumTransferBytes = 12 * 1024 * 1024

    /// A file there, as Markdown windows read it: at most `maximumBytes`, and UTF-8 text unless `binary`.
    public static func read(_ url: URL, maximumBytes: Int, binary: Bool = false, host: String?) async throws -> Data {
        guard let host else { return try MarkdownDocument.readFile(url, maximumBytes: maximumBytes) }
        let result = try await call("file.read", ["path": url.path, "encoding": binary ? "base64" : "utf8"], on: host)
        let data = binary ? (result["data"] as? String).flatMap { Data(base64Encoded: $0) } : (result["text"] as? String).map { Data($0.utf8) }
        guard let data else { throw OrcError("\(host) sent an unreadable copy of \(url.lastPathComponent).") }
        guard data.count <= maximumBytes else { throw OrcError("This file is too large to preview (limit: \(maximumBytes / 1024 / 1024) MiB).") }
        return data
    }

    /// Saves a copy of a file on another host, for a program there to read, and returns its path there.
    public static func saveAttachment(name: String, data: Data, host: String) async throws -> String {
        guard data.count <= maximumTransferBytes else { throw OrcError("“\(name)” is larger than 12 MiB, the most Orc copies to another host.") }
        let result = try await call("attachment.save", ["name": name, "data": data.base64EncodedString()], on: host)
        guard let path = result["path"] as? String else { throw OrcError("\(host) did not say where it saved “\(name)”.") }
        return path
    }

    private static func call(_ method: String, _ params: [String: Any], on host: String) async throws -> [String: Any] {
        try await LocalRPC.call("host.call", ["host": host, "method": method, "params": params], timeout: 120)
    }
}
