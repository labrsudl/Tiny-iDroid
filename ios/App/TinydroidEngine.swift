import Foundation
import UIKit
import AVFoundation
import Combine
import TinydroidBridge

final class TinydroidEngine: ObservableObject {
    @Published var screenImage: UIImage?
    @Published var statusText: String = "Siap"
    @Published var showKeyboard: Bool = false
    @Published var isRunning: Bool = false

    let deviceWidth: Int32 = 720
    let deviceHeight: Int32 = 1280
    let deviceDpi: Int32 = 320

    private var frameBuffer: [UInt8]
    private var displayLink: CADisplayLink?
    private var webBridge: TinydroidWebViewBridge?
    private var audioEngine: AVAudioEngine?
    private var playerNode: AVAudioPlayerNode?
    private var audioFormat: AVAudioFormat?
    private var memoryObserver: NSObjectProtocol?

    init() {
        self.frameBuffer = [UInt8](repeating: 0, count: Int(deviceWidth * deviceHeight * 4))
        self.memoryObserver = NotificationCenter.default.addObserver(
            forName: UIApplication.didReceiveMemoryWarningNotification,
            object: nil,
            queue: .main
        ) { _ in
            tinydroid_ios_memory_warning()
        }
    }

    deinit {
        stop()
        if let obs = memoryObserver {
            NotificationCenter.default.removeObserver(obs)
        }
    }

    func start(containerView: UIView? = nil, initialApk: String = "") {
        guard !isRunning else { return }
        webBridge = TinydroidWebViewBridge(container: containerView)

        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first!
        let dataDir = docs.appendingPathComponent("tinydroid-data", isDirectory: true).path
        let candidates = [
            docs.path,
            docs.appendingPathComponent("image", isDirectory: true).path,
            dataDir,
            Bundle.main.resourcePath ?? docs.path,
        ]
        let systemDir = candidates.first(where: { dir in
            let dex = URL(fileURLWithPath: dir).appendingPathComponent("system/framework/tinydroid.dex").path
            return FileManager.default.fileExists(atPath: dex)
        }) ?? docs.path
        let locale = Locale.current.identifier.replacingOccurrences(of: "_", with: "-")
        let tz = TimeZone.current.identifier

        let rc = systemDir.withCString { sysPtr in
            dataDir.withCString { dataPtr in
                initialApk.withCString { openPtr in
                    locale.withCString { locPtr in
                        tz.withCString { tzPtr in
                            tinydroid_ios_boot(sysPtr, dataPtr, openPtr, deviceWidth, deviceHeight, deviceDpi, locPtr, tzPtr)
                        }
                    }
                }
            }
        }

        if rc != 0 {
            var detail = ""
            if let errPtr = tinydroid_ios_last_error() {
                detail = String(cString: errPtr)
                tinydroid_ios_free_str(errPtr)
            }
            statusText = detail.isEmpty
                ? "Gagal boot: system/framework/tinydroid.dex tidak ditemukan di \(docs.lastPathComponent)"
                : "Gagal boot: \(detail)"
            return
        }

        isRunning = true
        statusText = "Android 11 (Interpreter Mode)"
        setupAudio()

        let link = CADisplayLink(target: self, selector: #selector(tick))
        link.preferredFrameRateRange = CAFrameRateRange(minimum: 30, maximum: 60, preferred: 60)
        link.add(to: .main, forMode: .common)
        displayLink = link
    }

    func stop() {
        displayLink?.invalidate()
        displayLink = nil
        audioEngine?.stop()
        tinydroid_ios_sync()
        isRunning = false
    }

    func openApk(url: URL) {
        let accessed = url.startAccessingSecurityScopedResource()
        defer {
            if accessed { url.stopAccessingSecurityScopedResource() }
        }
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first!
        let inbox = docs.appendingPathComponent("apks", isDirectory: true)
        try? FileManager.default.createDirectory(at: inbox, withIntermediateDirectories: true)
        let dest = inbox.appendingPathComponent(url.lastPathComponent)
        if FileManager.default.fileExists(atPath: dest.path) {
            try? FileManager.default.removeItem(at: dest)
        }
        do {
            try FileManager.default.copyItem(at: url, to: dest)
            let rc = dest.path.withCString { ptr in
                tinydroid_ios_open(ptr, true)
            }
            statusText = rc == 0 ? "Menjalankan \(url.lastPathComponent)" : "Gagal membuka APK"
        } catch {
            statusText = "Error salin APK: \(error.localizedDescription)"
        }
    }

    func goHome() {
        "".withCString { ptr in
            _ = tinydroid_ios_open(ptr, false)
        }
        statusText = "Home"
    }

    func sendBack() {
        // Android KEYCODE_BACK = 4 (ACTION_DOWN = 0, ACTION_UP = 1)
        tinydroid_ios_key(0, 4, 0)
        tinydroid_ios_key(1, 4, 0)
    }

    func sendTouch(action: Int32, x: Float, y: Float) {
        tinydroid_ios_touch(action, x, y)
    }

    func sendText(_ text: String) {
        text.withCString { ptr in
            tinydroid_ios_text(ptr)
        }
    }

    @objc private func tick() {
        guard isRunning else { return }
        let nextMs = tinydroid_ios_step(10.0)
        if nextMs < 0 {
            statusText = "Aplikasi selesai"
            return
        }

        // Poll WebView commands -> WKWebView
        while let cStr = tinydroid_ios_poll_web_cmd() {
            let cmd = String(cString: cStr)
            tinydroid_ios_free_str(cStr)
            webBridge?.handleCommand(cmd)
        }

        // Poll runtime events
        while let cStr = tinydroid_ios_poll_event() {
            let ev = String(cString: cStr)
            tinydroid_ios_free_str(cStr)
            if ev == "keyboard 1" {
                showKeyboard = true
            } else if ev == "keyboard 0" {
                showKeyboard = false
            } else if ev.hasPrefix("crash ") {
                statusText = ev
            }
        }

        // Copy dirty RGBA framebuffer
        var w: Int32 = 0
        var h: Int32 = 0
        let updated = frameBuffer.withUnsafeMutableBytes { raw -> Bool in
            guard let ptr = raw.baseAddress?.assumingMemoryBound(to: UInt8.self) else { return false }
            return tinydroid_ios_copy_frame(ptr, raw.count, &w, &h)
        }
        if updated, w > 0, h > 0 {
            renderRGBA(width: Int(w), height: Int(h))
        }

        drainAudio()
    }

    private func renderRGBA(width: Int, height: Int) {
        let bytesPerRow = width * 4
        let data = Data(bytes: frameBuffer, count: bytesPerRow * height)
        guard let provider = CGDataProvider(data: data as CFData) else { return }
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue)
        if let cg = CGImage(
            width: width,
            height: height,
            bitsPerComponent: 8,
            bitsPerPixel: 32,
            bytesPerRow: bytesPerRow,
            space: colorSpace,
            bitmapInfo: bitmapInfo,
            provider: provider,
            decode: nil,
            shouldInterpolate: true,
            intent: .defaultIntent
        ) {
            self.screenImage = UIImage(cgImage: cg)
        }
    }

    private func setupAudio() {
        let engine = AVAudioEngine()
        let player = AVAudioPlayerNode()
        guard let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48000, channels: 2, interleaved: false) else {
            return
        }
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: format)
        try? engine.start()
        player.play()
        self.audioEngine = engine
        self.playerNode = player
        self.audioFormat = format
        tinydroid_ios_set_audio_listening(true)
    }

    private func drainAudio() {
        guard let player = playerNode, let format = audioFormat else { return }
        let maxSamples = 2048
        var pcm = [Int16](repeating: 0, count: maxSamples)
        let count = pcm.withUnsafeMutableBufferPointer { buf -> Int in
            guard let ptr = buf.baseAddress else { return 0 }
            return tinydroid_ios_drain_audio(ptr, maxSamples)
        }
        let frames = count / 2
        guard frames > 0, let buf = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames)) else { return }
        buf.frameLength = AVAudioFrameCount(frames)
        if let ch0 = buf.floatChannelData?[0], let ch1 = buf.floatChannelData?[1] {
            for i in 0..<frames {
                ch0[i] = Float(pcm[i * 2]) / 32768.0
                ch1[i] = Float(pcm[i * 2 + 1]) / 32768.0
            }
            player.scheduleBuffer(buf, completionHandler: nil)
        }
    }
}
