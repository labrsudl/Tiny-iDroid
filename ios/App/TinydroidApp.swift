import SwiftUI

@main
struct TinydroidApp: App {
    @StateObject private var engine = TinydroidEngine()

    var body: some Scene {
        WindowGroup {
            ContentView(engine: engine)
                .onOpenURL { url in
                    engine.openApk(url: url)
                }
        }
    }
}
