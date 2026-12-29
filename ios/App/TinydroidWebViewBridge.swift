import Foundation
import WebKit
import UIKit
import TinydroidBridge

/// Bridges Tinydroid's `Host::web` / `web_said` CDP-subset protocol to iOS `WKWebView`.
/// Replaces desktop Chrome/Chromium + DevTools pipe so Android WebViews work inside the iOS sandbox.
final class TinydroidWebViewBridge: NSObject, WKNavigationDelegate, WKScriptMessageHandler {
    private struct PageSession {
        let id: UInt32
        let webView: WKWebView
        var width: CGFloat
        var height: CGFloat
        var timer: Timer?
    }

    private var pages: [UInt32: PageSession] = [:]
    private weak var hostContainer: UIView?

    init(container: UIView?) {
        self.hostContainer = container
        super.init()
    }

    func handleCommand(_ cmd: String) {
        let parts = cmd.split(separator: " ", maxSplits: 2, omittingEmptySubsequences: false).map(String.init)
        guard let verb = parts.first else { return }

        switch verb {
        case "open":
            sendReply(page: 0, json: "{\"method\":\"Tinydroid.ready\",\"params\":{}}")
        case "quit":
            for (_, session) in pages {
                session.timer?.invalidate()
                session.webView.removeFromSuperview()
            }
            pages.removeAll()
            sendReply(page: 0, json: "{\"method\":\"Tinydroid.gone\",\"params\":{}}")
        case "new", "make":
            let pageId = UInt32(parts.dropFirst().first ?? "1") ?? 1
            createPage(id: pageId, w: 720, h: 1280)
        case "size":
            if parts.count >= 3, let pageId = UInt32(parts[1]) {
                let dims = parts[2].split(separator: " ").compactMap { Double($0) }
                if dims.count == 2, var session = pages[pageId] {
                    session.width = CGFloat(dims[0])
                    session.height = CGFloat(dims[1])
                    session.webView.frame = CGRect(x: 0, y: 0, width: session.width, height: session.height)
                    pages[pageId] = session
                }
            }
        case "go", "load":
            if parts.count >= 3, let pageId = UInt32(parts[1]) {
                if pages[pageId] == nil {
                    createPage(id: pageId, w: 720, h: 1280)
                }
                if let url = URL(string: parts[2]) {
                    pages[pageId]?.webView.load(URLRequest(url: url))
                }
            }
        case "html":
            if parts.count >= 3, let pageId = UInt32(parts[1]) {
                if pages[pageId] == nil {
                    createPage(id: pageId, w: 720, h: 1280)
                }
                pages[pageId]?.webView.loadHTMLString(parts[2], baseURL: nil)
            }
        case "eval", "js":
            if parts.count >= 3, let pageId = UInt32(parts[1]) {
                pages[pageId]?.webView.evaluateJavaScript(parts[2], completionHandler: nil)
            }
        case "close":
            if let pageId = UInt32(parts.dropFirst().first ?? "") {
                pages[pageId]?.timer?.invalidate()
                pages[pageId]?.webView.removeFromSuperview()
                pages.removeValue(forKey: pageId)
            }
        default:
            break
        }
    }

    private func createPage(id: UInt32, w: CGFloat, h: CGFloat) {
        let config = WKWebViewConfiguration()
        config.userContentController.add(self, name: "tinydroid")
        let wv = WKWebView(frame: CGRect(x: 0, y: 0, width: w, height: h), configuration: config)
        wv.navigationDelegate = self
        wv.isHidden = true
        hostContainer?.addSubview(wv)

        let timer = Timer.scheduledTimer(withTimeInterval: 1.0 / 15.0, repeats: true) { [weak self] _ in
            self?.captureSnapshot(pageId: id)
        }
        pages[id] = PageSession(id: id, webView: wv, width: w, height: h, timer: timer)
    }

    private func captureSnapshot(pageId: UInt32) {
        guard let session = pages[pageId] else { return }
        let snapCfg = WKSnapshotConfiguration()
        snapCfg.rect = CGRect(x: 0, y: 0, width: session.width, height: session.height)
        session.webView.takeSnapshot(with: snapCfg) { [weak self] image, _ in
            guard let self, let image, let jpeg = image.jpegData(compressionQuality: 0.75) else { return }
            let b64 = jpeg.base64EncodedString()
            let json = "{\"method\":\"Page.screencastFrame\",\"params\":{\"data\":\"\(b64)\"}}"
            self.sendReply(page: pageId, json: json)
        }
    }

    private func pageId(for webView: WKWebView) -> UInt32? {
        pages.first(where: { $0.value.webView === webView })?.key
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        guard let id = pageId(for: webView) else { return }
        sendReply(page: id, json: "{\"method\":\"Page.frameStartedLoading\",\"params\":{}}")
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        guard let id = pageId(for: webView) else { return }
        let url = webView.url?.absoluteString.replacingOccurrences(of: "\"", with: "\\\"") ?? ""
        sendReply(page: id, json: "{\"method\":\"Page.frameNavigated\",\"params\":{\"frame\":{\"url\":\"\(url)\"}}}")
        sendReply(page: id, json: "{\"method\":\"Page.loadEventFired\",\"params\":{}}")
        sendReply(page: id, json: "{\"method\":\"Page.frameStoppedLoading\",\"params\":{}}")
        captureSnapshot(pageId: id)
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let wv = message.webView, let id = pageId(for: wv) else { return }
        let body = "\(message.body)".replacingOccurrences(of: "\"", with: "\\\"")
        sendReply(page: id, json: "{\"method\":\"Runtime.bindingCalled\",\"params\":{\"name\":\"tinydroid\",\"payload\":\"\(body)\"}}")
    }

    private func sendReply(page: UInt32, json: String) {
        json.withCString { ptr in
            tinydroid_ios_web_reply(page, ptr)
        }
    }
}
