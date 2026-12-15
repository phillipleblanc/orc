import SwiftUI
import WebKit
import OrcKit

/// The address of the selected durable agent's Workbench. It changes when the runtime restarts, so it is
/// fetched again whenever the Workbench loses its connection.
@MainActor final class DurableChatModel: ObservableObject {
    @Published private(set) var session: String?
    @Published private(set) var url: URL?
    @Published private(set) var error: String?
    /// The Workbench showing, which takes the keyboard back from the session's quick terminal.
    weak var webView: WKWebView?

    func load(_ selected: Session) async {
        let session = selected.key
        if self.session != session { url = nil }
        self.session = session
        if let host = selected.host {
            error = "\(selected.name) runs on \(host). Orc shows the Workbench of durable agents on this Mac only."
            return
        }
        do {
            let result = try await LocalRPC.call("durable.chat", ["name": selected.name])
            guard self.session == session else { return }
            url = (result["url"] as? String).flatMap(URL.init(string:))
            error = url == nil ? "The runtime did not give the Workbench's address." : nil
        } catch {
            guard self.session == session else { return }
            self.error = error.localizedDescription
        }
    }
}

/// A durable agent's Workbench, or a note in its place while it cannot load.
struct DurableChatHost: View {
    let session: Session
    @ObservedObject var model: DurableChatModel

    var body: some View {
        Group {
            if model.session == session.key, let url = model.url {
                DurableChatWebView(url: url, disconnected: { Task { await reload() } }, created: { model.webView = $0 })
                    .id(url)
            } else if let error = model.error, model.session == session.key {
                ContentUnavailableView("Workbench Unavailable", systemImage: "bubble.left.and.exclamationmark.bubble.right",
                                       description: Text(error))
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        // Kept out of the title bar, where it would cover the session's name above the chat.
        .background(Color(nsColor: .textBackgroundColor), ignoresSafeAreaEdges: [])
        .task(id: session.key) { await model.load(session) }
    }

    /// A view that lost its connection retries on its own; when the runtime moved, it gets the new address.
    private func reload() async {
        try? await Task.sleep(for: .seconds(1))
        await model.load(session)
    }
}

struct DurableChatWebView: NSViewRepresentable {
    let url: URL
    let disconnected: () -> Void
    var created: (WKWebView) -> Void = { _ in }

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeNSView(context: Context) -> WKWebView {
        let configuration = WKWebViewConfiguration()
        configuration.preferences.javaScriptCanOpenWindowsAutomatically = false
        configuration.userContentController.add(context.coordinator, name: "orc")
        let view = WKWebView(frame: .zero, configuration: configuration)
        view.navigationDelegate = context.coordinator
        view.uiDelegate = context.coordinator
        view.setValue(false, forKey: "drawsBackground")
        view.setAccessibilityLabel("Durable agent chat")
        view.load(URLRequest(url: url))
        created(view)
        return view
    }

    func updateNSView(_ view: WKWebView, context: Context) {
        context.coordinator.parent = self
    }

    static func dismantleNSView(_ view: WKWebView, coordinator: Coordinator) {
        view.stopLoading()
        view.navigationDelegate = nil
        view.uiDelegate = nil
        view.configuration.userContentController.removeScriptMessageHandler(forName: "orc")
    }

    @MainActor final class Coordinator: NSObject, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler {
        var parent: DurableChatWebView
        private var lastReport = Date.distantPast
        init(_ parent: DurableChatWebView) { self.parent = parent }

        func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
            guard message.frameInfo.isMainFrame, (message.body as? [String: Any])?["type"] as? String == "disconnected",
                  Date().timeIntervalSince(lastReport) > 3 else { return }
            lastReport = Date()
            parent.disconnected()
        }

        /// The view's own pages stay here; every other link opens in the browser.
        func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
                     decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
            guard let url = navigationAction.request.url else { decisionHandler(.cancel); return }
            if url.host == parent.url.host, url.port == parent.url.port, url.path.hasPrefix("/chat/") {
                decisionHandler(.allow)
            } else {
                if ["http", "https", "mailto"].contains(url.scheme?.lowercased() ?? "") { NSWorkspace.shared.open(url) }
                decisionHandler(.cancel)
            }
        }

        func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                     for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
            if let url = navigationAction.request.url, ["http", "https", "mailto"].contains(url.scheme?.lowercased() ?? "") {
                NSWorkspace.shared.open(url)
            }
            return nil
        }

        /// Typing goes to the chat as soon as it shows, as it would to a terminal, unless the session's quick terminal
        /// has the keyboard.
        func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
            guard let window = webView.window, !(window.firstResponder is GhosttyView) else { return }
            window.makeFirstResponder(webView)
        }

        func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
            parent.disconnected()
        }

        func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
            webView.reload()
        }
    }
}
