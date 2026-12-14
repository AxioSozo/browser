import SwiftUI

@main
struct AxioMobileApp: App {
    /// Lives only for this launch; pairing is never written to disk.
    @State private var store = PairingStore()

    var body: some Scene {
        WindowGroup {
            HomeView()
                .environment(store)
                .environment(\.locale, Locale(identifier: "nl_NL"))
                .tint(Theme.accent)
        }
    }
}
