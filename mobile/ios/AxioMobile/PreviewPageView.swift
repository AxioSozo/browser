import SwiftUI
import WebKit

struct PreviewPageView: View {
    private let pageURL = Bundle.main.url(forResource: "garden", withExtension: "html")

    var body: some View {
        Group {
            if let pageURL {
                LocalWebView(fileURL: pageURL)
                    .ignoresSafeArea(edges: .bottom)
                    .accessibilityIdentifier("previewWebView")
            } else {
                ContentUnavailableView(
                    "Voorbeeldpagina ontbreekt",
                    systemImage: "leaf",
                    description: Text("De lokale pagina is niet in deze build opgenomen.")
                )
            }
        }
        .background(Theme.background.ignoresSafeArea())
        .navigationTitle("Voorbeeldpagina")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar(.visible, for: .navigationBar)
        .toolbarBackground(Theme.background, for: .navigationBar)
    }
}

/// A locked-down WKWebView for one bundled file: non-persistent storage,
/// JavaScript disabled, no new windows, no link previews, no external navigation.
private struct LocalWebView: UIViewRepresentable {
    let fileURL: URL

    func makeCoordinator() -> Coordinator {
        Coordinator(allowedURL: fileURL)
    }

    func makeUIView(context: Context) -> WKWebView {
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = .nonPersistent()
        configuration.defaultWebpagePreferences.allowsContentJavaScript = false
        configuration.preferences.javaScriptCanOpenWindowsAutomatically = false
        configuration.dataDetectorTypes = []

        let webView = WKWebView(frame: .zero, configuration: configuration)
        webView.navigationDelegate = context.coordinator
        webView.uiDelegate = context.coordinator
        webView.allowsLinkPreview = false
        webView.allowsBackForwardNavigationGestures = false
        webView.isOpaque = false
        webView.backgroundColor = .clear
        webView.scrollView.backgroundColor = .clear
        webView.scrollView.contentInsetAdjustmentBehavior = .always

        webView.loadFileURL(fileURL, allowingReadAccessTo: fileURL)
        return webView
    }

    func updateUIView(_ webView: WKWebView, context: Context) {}

    static func dismantleUIView(_ webView: WKWebView, coordinator: Coordinator) {
        webView.stopLoading()
        webView.navigationDelegate = nil
        webView.uiDelegate = nil
    }

    @MainActor
    final class Coordinator: NSObject, WKNavigationDelegate, WKUIDelegate {
        let allowedURL: URL

        init(allowedURL: URL) {
            self.allowedURL = allowedURL
        }

        func webView(
            _ webView: WKWebView,
            decidePolicyFor navigationAction: WKNavigationAction
        ) async -> WKNavigationActionPolicy {
            LocalPagePolicy.allows(navigationAction.request.url, onlyFile: allowedURL) ? .allow : .cancel
        }

        func webView(
            _ webView: WKWebView,
            createWebViewWith configuration: WKWebViewConfiguration,
            for navigationAction: WKNavigationAction,
            windowFeatures: WKWindowFeatures
        ) -> WKWebView? {
            nil
        }
    }
}

#Preview {
    NavigationStack {
        PreviewPageView()
    }
}
