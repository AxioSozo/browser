import SwiftUI

struct HomeView: View {
    @Environment(PairingStore.self) private var store
    @State private var isPairingPresented = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 28) {
                    Wordmark()
                        .padding(.top, 8)

                    Text("Desktop")
                        .font(.largeTitle.weight(.bold))
                        .foregroundStyle(Theme.ink)
                        .accessibilityAddTraits(.isHeader)

                    statusCard
                    actions
                }
                .padding(.horizontal, 20)
                .padding(.bottom, 32)
                .frame(maxWidth: 560)
                .frame(maxWidth: .infinity)
            }
            .scrollBounceBehavior(.basedOnSize)
            .background(Theme.background.ignoresSafeArea())
            .navigationTitle("Desktop")
            .toolbar(.hidden, for: .navigationBar)
            .navigationDestination(for: Route.self) { route in
                switch route {
                case .preview: PreviewPageView()
                }
            }
        }
        .sheet(isPresented: $isPairingPresented) {
            PairingSheet()
        }
        .sensoryFeedback(.success, trigger: store.isPaired) { _, paired in paired }
    }

    // MARK: - Status

    private var statusCard: some View {
        VStack(alignment: .leading, spacing: 18) {
            ConnectionScene(isConnected: store.isPaired)
                .padding(.top, 4)

            VStack(alignment: .leading, spacing: 10) {
                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        desktopName.fixedSize()
                        Spacer(minLength: 8)
                        DemoBadge().fixedSize()
                    }
                    VStack(alignment: .leading, spacing: 8) {
                        desktopName
                        DemoBadge()
                    }
                }
                StatusPill(isPaired: store.isPaired, pairedAt: store.pairedAt)
            }

            Text("Je telefoon simuleert de computer. Alles blijft op dit apparaat.")
                .font(.subheadline)
                .foregroundStyle(Theme.inkSecondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(20)
        .background(
            RoundedRectangle(cornerRadius: Theme.cornerRadius, style: .continuous)
                .fill(Theme.surface)
        )
        .overlay(
            RoundedRectangle(cornerRadius: Theme.cornerRadius, style: .continuous)
                .strokeBorder(Theme.hairline, lineWidth: 1)
        )
        .shadow(color: .black.opacity(0.04), radius: 18, y: 8)
    }

    private var desktopName: some View {
        Text("AxioSozo Desktop")
            .font(.headline)
            .foregroundStyle(Theme.ink)
    }

    // MARK: - Actions

    private var actions: some View {
        VStack(spacing: 12) {
            if store.isPaired {
                Button("Ontkoppelen") {
                    withAnimation { store.unpair() }
                    AccessibilityNotification.Announcement("Ontkoppeld").post()
                }
                .buttonStyle(PrimaryButtonStyle())
                .accessibilityIdentifier("unpairButton")
                .accessibilityHint("Wist de gesimuleerde koppeling op deze telefoon.")
            } else {
                Button("Koppelen") { isPairingPresented = true }
                    .buttonStyle(PrimaryButtonStyle())
                    .accessibilityIdentifier("pairButton")
                    .accessibilityHint("Opent het koppelvenster voor de demo.")
            }

            NavigationLink(value: Route.preview) {
                Label("Voorbeeldpagina", systemImage: "leaf")
            }
            .buttonStyle(SecondaryButtonStyle())
            .accessibilityIdentifier("previewButton")
            .accessibilityHint("Opent een lokale pagina uit de app.")
        }
    }

    enum Route: Hashable {
        case preview
    }
}

private struct DemoBadge: View {
    var body: some View {
        Label("Lokale demo", systemImage: "testtube.2")
            .font(.caption.weight(.semibold))
            .foregroundStyle(Theme.demoInk)
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(Theme.demoFill, in: Capsule())
            .accessibilityIdentifier("demoBadge")
    }
}

private struct StatusPill: View {
    var isPaired: Bool
    var pairedAt: Date?

    var body: some View {
        HStack(spacing: 8) {
            Circle()
                .fill(isPaired ? Theme.accent : Theme.inkTertiary)
                .frame(width: 8, height: 8)
            Text(isPaired ? "Gekoppeld" : "Niet gekoppeld")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(isPaired ? Theme.accent : Theme.inkSecondary)
                .contentTransition(.opacity)
            if isPaired, let pairedAt {
                Text("sinds \(pairedAt.formatted(date: .omitted, time: .shortened))")
                    .font(.subheadline)
                    .foregroundStyle(Theme.inkSecondary)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("statusLabel")
    }
}

#Preview("Niet gekoppeld") {
    HomeView()
        .environment(PairingStore())
}

#Preview("Gekoppeld") {
    HomeView()
        .environment(PairingStore(pairedAt: .now))
}
