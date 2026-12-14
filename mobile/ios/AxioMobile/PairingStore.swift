import Foundation
import Observation

/// Pure logic for the local pairing demo. Nothing here touches the network;
/// AxioSozo Desktop is simulated entirely in memory.
enum DemoPairing {
    /// The only code the simulated desktop accepts.
    static let code = "2468"
    /// Longest input the code field keeps.
    static let maxLength = 6

    enum Outcome: Equatable {
        case success
        case empty
        case incorrect

        /// Inline message for the code field, `nil` when there is nothing to report.
        var message: String? {
            switch self {
            case .success: nil
            case .empty: "Voer de democode in."
            case .incorrect: "Deze code klopt niet. Probeer het opnieuw."
            }
        }
    }

    /// Keeps only ASCII digits, capped at `maxLength`.
    static func sanitize(_ input: String) -> String {
        String(input.filter { ("0"..."9").contains($0) }.prefix(maxLength))
    }

    static func check(_ input: String) -> Outcome {
        let digits = sanitize(input)
        if digits.isEmpty { return .empty }
        return digits == code ? .success : .incorrect
    }
}

/// In-memory pairing state. Never persisted: relaunching the app starts unpaired.
@Observable
final class PairingStore {
    private(set) var pairedAt: Date?

    var isPaired: Bool { pairedAt != nil }

    init(pairedAt: Date? = nil) {
        self.pairedAt = pairedAt
    }

    @discardableResult
    func pair(code: String, now: Date = .now) -> DemoPairing.Outcome {
        let outcome = DemoPairing.check(code)
        if outcome == .success { pairedAt = now }
        return outcome
    }

    func unpair() {
        pairedAt = nil
    }
}
