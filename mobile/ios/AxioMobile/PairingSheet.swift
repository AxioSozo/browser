import SwiftUI

struct PairingSheet: View {
    @Environment(PairingStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var code = ""
    @State private var error: DemoPairing.Outcome?
    @State private var failedAttempts = 0
    @FocusState private var isCodeFocused: Bool

    private var canSubmit: Bool { !code.isEmpty }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(alignment: .leading, spacing: 12) {
                        LeafMark(size: 34)
                        Text("Probeer de koppeling")
                            .font(.title3.weight(.semibold))
                            .foregroundStyle(Theme.ink)
                        Text("Deze demo simuleert AxioSozo Desktop op je telefoon.")
                            .font(.subheadline)
                            .foregroundStyle(Theme.inkSecondary)
                    }
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.vertical, 6)
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets(top: 0, leading: 4, bottom: 0, trailing: 4))
                }

                Section {
                    TextField("Democode", text: $code, prompt: Text("4 cijfers").foregroundStyle(Theme.inkTertiary))
                        .font(.title2.monospacedDigit().weight(.medium))
                        .tracking(4)
                        .keyboardType(.numberPad)
                        .autocorrectionDisabled()
                        .textInputAutocapitalization(.never)
                        .submitLabel(.done)
                        .focused($isCodeFocused)
                        .frame(minHeight: 44)
                        .onSubmit(submit)
                        .onChange(of: code) { _, newValue in
                            let clean = DemoPairing.sanitize(newValue)
                            if clean != newValue { code = clean }
                            if !newValue.isEmpty { error = nil }
                        }
                        .accessibilityLabel("Democode")
                        .accessibilityHint("Gebruik \(DemoPairing.code) voor deze demo.")
                        .accessibilityIdentifier("codeField")
                        .listRowBackground(Theme.surface)
                } header: {
                    Text("Democode")
                } footer: {
                    VStack(alignment: .leading, spacing: 8) {
                        if let message = error?.message {
                            Label(message, systemImage: "exclamationmark.circle.fill")
                                .font(.footnote.weight(.medium))
                                .foregroundStyle(Theme.error)
                                .accessibilityIdentifier("codeError")
                                .transition(.opacity.combined(with: .move(edge: .top)))
                        }
                        Text("Gebruik \(DemoPairing.code) voor deze demo.")
                            .foregroundStyle(Theme.inkSecondary)
                    }
                    .animation(.easeOut(duration: 0.2), value: error)
                }
            }
            .scrollContentBackground(.hidden)
            .scrollDismissesKeyboard(.interactively)
            .background(Theme.background.ignoresSafeArea())
            .navigationTitle("Desktop koppelen")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Annuleer") { dismiss() }
                        .accessibilityIdentifier("cancelButton")
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Koppelen", action: submit)
                        .fontWeight(.semibold)
                        .disabled(!canSubmit)
                        .accessibilityIdentifier("confirmPairButton")
                }
                ToolbarItemGroup(placement: .keyboard) {
                    Spacer()
                    Button("Gereed") { isCodeFocused = false }
                        .fontWeight(.semibold)
                        .accessibilityIdentifier("keyboardDoneButton")
                }
            }
        }
        .tint(Theme.accent)
        .presentationDragIndicator(.visible)
        .presentationBackground(Theme.background)
        .sensoryFeedback(.error, trigger: failedAttempts)
        .task {
            isCodeFocused = true
        }
    }

    private func submit() {
        let outcome = store.pair(code: code)
        switch outcome {
        case .success:
            isCodeFocused = false
            AccessibilityNotification.Announcement("Gekoppeld met AxioSozo Desktop").post()
            dismiss()
        case .empty, .incorrect:
            error = outcome
            failedAttempts += 1
            code = ""
            isCodeFocused = true
            if let message = outcome.message {
                AccessibilityNotification.Announcement(message).post()
            }
        }
    }
}

#Preview {
    Color.clear
        .sheet(isPresented: .constant(true)) {
            PairingSheet()
        }
        .environment(PairingStore())
}
