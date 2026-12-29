import SwiftUI
import UniformTypeIdentifiers

struct ContentView: View {
    @ObservedObject var engine: TinydroidEngine
    @State private var showImporter = false
    @State private var textInput = ""
    @State private var webContainer = UIView(frame: CGRect(x: 0, y: 0, width: 1, height: 1))

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text(engine.statusText)
                    .font(.caption)
                    .lineLimit(1)
                    .foregroundColor(.secondary)
                Spacer()
                Button("Import APK") {
                    showImporter = true
                }
                .font(.caption.bold())
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(Color(.secondarySystemBackground))

            GeometryReader { geo in
                ZStack {
                    WebViewContainer(container: webContainer)
                        .frame(width: 1, height: 1)
                        .opacity(0.01)
                        .allowsHitTesting(false)
                    Color.black
                    if let img = engine.screenImage {
                        Image(uiImage: img)
                            .resizable()
                            .aspectRatio(contentMode: .fit)
                            .gesture(
                                DragGesture(minimumDistance: 0)
                                    .onChanged { value in
                                        let pt = mapPoint(value.location, in: geo.size)
                                        let action: Int32 = value.translation == .zero ? 0 : 2
                                        engine.sendTouch(action: action, x: pt.x, y: pt.y)
                                    }
                                    .onEnded { value in
                                        let pt = mapPoint(value.location, in: geo.size)
                                        engine.sendTouch(action: 1, x: pt.x, y: pt.y)
                                    }
                            )
                    } else {
                        ProgressView("Memuat Android 11...")
                            .tint(.white)
                            .foregroundColor(.white)
                    }
                }
            }

            if engine.showKeyboard {
                HStack {
                    TextField("Ketik teks ke Android...", text: $textInput)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit {
                            engine.sendText(textInput)
                            textInput = ""
                        }
                    Button("Kirim") {
                        engine.sendText(textInput)
                        textInput = ""
                    }
                }
                .padding(8)
                .background(Color(.secondarySystemBackground))
            }

            HStack(spacing: 40) {
                Button(action: { engine.sendBack() }) {
                    Image(systemName: "chevron.backward")
                }
                Button(action: { engine.goHome() }) {
                    Image(systemName: "circle")
                }
                Button(action: { engine.showKeyboard.toggle() }) {
                    Image(systemName: "keyboard")
                }
            }
            .font(.title3)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity)
            .background(Color(.secondarySystemBackground))
        }
        .onAppear {
            engine.start(containerView: webContainer)
        }
        .fileImporter(
            isPresented: $showImporter,
            allowedContentTypes: [UTType(filenameExtension: "apk") ?? .data, .zip],
            allowsMultipleSelection: false
        ) { result in
            if case .success(let urls) = result, let url = urls.first {
                engine.openApk(url: url)
            }
        }
    }

    private func mapPoint(_ p: CGPoint, in size: CGSize) -> (x: Float, y: Float) {
        let devW = CGFloat(engine.deviceWidth)
        let devH = CGFloat(engine.deviceHeight)
        let scale = min(size.width / devW, size.height / devH)
        let renderedW = devW * scale
        let renderedH = devH * scale
        let offX = (size.width - renderedW) / 2
        let offY = (size.height - renderedH) / 2
        let x = Float(((p.x - offX) / scale).clamped(to: 0...devW))
        let y = Float(((p.y - offY) / scale).clamped(to: 0...devH))
        return (x, y)
    }
}

private struct WebViewContainer: UIViewRepresentable {
    let container: UIView

    func makeUIView(context: Context) -> UIView { container }
    func updateUIView(_ uiView: UIView, context: Context) {}
}

private extension Comparable {
    func clamped(to limits: ClosedRange<Self>) -> Self {
        min(max(self, limits.lowerBound), limits.upperBound)
    }
}
