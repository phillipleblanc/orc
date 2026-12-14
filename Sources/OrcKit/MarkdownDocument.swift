import Foundation
import UniformTypeIdentifiers

public struct MarkdownFileLink: Equatable {
    public let fileURL: URL
    public let fragment: String?
    /// The host of the session the link is in, when it is not this Mac.
    public let host: String?

    public init?(_ input: URL, relativeTo directory: URL, host: String? = nil) {
        var url = input
        // A bare filename with a line suffix is parsed as a URL scheme.
        if input.absoluteString.range(of: #"^[^/:]+\.(?:md|markdown|mdx):\d+(?::\d+)?(?:#.*)?$"#,
                                      options: [.regularExpression, .caseInsensitive]) != nil,
           let relative = URL(string: "./" + input.absoluteString) { url = relative }
        guard directory.isFileURL, url.scheme == nil || url.isFileURL,
              url.host == nil || url.host == "" || (url.isFileURL && url.host == "localhost") else { return nil }
        var path = url.path
        if let suffix = path.range(of: #":\d+(?::\d+)?$"#, options: .regularExpression) {
            path.removeSubrange(suffix)
        }
        guard ["md", "markdown", "mdx"].contains((path as NSString).pathExtension.lowercased()) else { return nil }
        if path.hasPrefix("~/") {
            // Another host's home folder is not this Mac's.
            guard host == nil else { return nil }
            path = (path as NSString).expandingTildeInPath
        }
        guard !path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { return nil }
        fileURL = (path.hasPrefix("/") ? URL(fileURLWithPath: path) : directory.appendingPathComponent(path)).standardizedFileURL
        fragment = URLComponents(url: url, resolvingAgainstBaseURL: true)?.fragment
        self.host = host
    }
}

public struct MarkdownDocument: Equatable, Sendable {
    public let url: URL
    public let source: String
    /// The host the file is on, when it is not this Mac.
    public var host: String? = nil
    public static let maximumBytes = 4 * 1024 * 1024

    /// The document at `url` on this Mac, or on `host`.
    public static func load(_ url: URL, host: String? = nil) async throws -> Self {
        let data = try await HostData.read(url, maximumBytes: maximumBytes, host: host)
        guard let source = String(data: data, encoding: .utf8) else {
            throw OrcError("This Markdown file is not UTF-8 text.")
        }
        return Self(url: url, source: source, host: host)
    }
    static func readFile(_ url: URL, maximumBytes: Int) throws -> Data {
        guard url.isFileURL else { throw OrcError("Only local files can be previewed.") }
        let values = try url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
        guard values.isRegularFile == true else { throw OrcError("The link does not point to a regular file.") }
        guard (values.fileSize ?? 0) <= maximumBytes else { throw OrcError("This file is too large to preview (limit: \(maximumBytes / 1024 / 1024) MiB).") }
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        let data = try handle.read(upToCount: maximumBytes + 1) ?? Data()
        guard data.count <= maximumBytes else { throw OrcError("This file is too large to preview.") }
        return data
    }
}

/// Markdown images are limited to the document's directory. Resolve symlinks
/// before checking containment so a link cannot grant access to another folder.
public struct MarkdownImageLoader: Sendable {
    public static let scheme = "orc-markdown-image"
    public let directory: URL
    public let host: String?
    public init(directory: URL, host: String? = nil) {
        self.directory = host == nil ? directory.resolvingSymlinksInPath().standardizedFileURL : directory.standardizedFileURL
        self.host = host
    }
    public static let maximumBytes = 20 * 1024 * 1024
    public func load(_ request: URL) async throws -> (data: Data, mimeType: String) {
        guard directory.isFileURL, request.scheme == Self.scheme, request.host == "local" else { throw OrcError("Unsupported image URL.") }
        let requested = URL(fileURLWithPath: request.path)
        let file = (host == nil ? requested.resolvingSymlinksInPath() : requested).standardizedFileURL
        let prefix = directory.path.hasSuffix("/") ? directory.path : directory.path + "/"
        guard file.path.hasPrefix(prefix), let type = UTType(filenameExtension: file.pathExtension),
              type.conforms(to: .image), let mimeType = type.preferredMIMEType else {
            throw OrcError("Only images inside the Markdown file's folder can be previewed.")
        }
        return (try await HostData.read(file, maximumBytes: Self.maximumBytes, binary: true, host: host), mimeType)
    }
}
