import SwiftUI
import UIKit

enum Theme {
    static let background = Color(light: 0xF8F8F4, dark: 0x121916)
    static let surface = Color(light: 0xFFFFFF, dark: 0x1A2420)
    static let surfaceRaised = Color(light: 0xF1F1EA, dark: 0x22302A)
    static let hairline = Color(light: 0x1B2420, dark: 0xEEF1EC, lightAlpha: 0.08, darkAlpha: 0.10)
    static let ink = Color(light: 0x1B2420, dark: 0xEEF1EC)
    static let inkSecondary = Color(light: 0x5B6661, dark: 0xA3AFA9)
    static let inkTertiary = Color(light: 0x8E9893, dark: 0x6F7C76)

    static let accent = Color(light: 0x17634E, dark: 0x95E0BC)
    static let accentSoft = Color(light: 0x17634E, dark: 0x95E0BC, lightAlpha: 0.10, darkAlpha: 0.14)
    static let onAccent = Color(light: 0xFFFFFF, dark: 0x0C241B)

    /// Warm sand badge that marks the screen as a local demo.
    static let demoFill = Color(light: 0xF1E7CF, dark: 0x2E2919)
    static let demoInk = Color(light: 0x6A4F12, dark: 0xE8D29A)

    static let error = Color(light: 0xB3261E, dark: 0xFFB4AB)

    static let cornerRadius: CGFloat = 22
}

extension Color {
    init(light: UInt32, dark: UInt32, lightAlpha: CGFloat = 1, darkAlpha: CGFloat = 1) {
        self.init(uiColor: UIColor { traits in
            traits.userInterfaceStyle == .dark
                ? UIColor(hex: dark, alpha: darkAlpha)
                : UIColor(hex: light, alpha: lightAlpha)
        })
    }
}

extension UIColor {
    convenience init(hex: UInt32, alpha: CGFloat = 1) {
        self.init(
            red: CGFloat((hex >> 16) & 0xFF) / 255,
            green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255,
            alpha: alpha
        )
    }
}

// MARK: - Buttons

struct PrimaryButtonStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.semibold))
            .foregroundStyle(Theme.onAccent)
            .frame(maxWidth: .infinity, minHeight: 52)
            .padding(.horizontal, 20)
            .background(Theme.accent, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .opacity(isEnabled ? (configuration.isPressed ? 0.85 : 1) : 0.45)
            .scaleEffect(configuration.isPressed ? 0.985 : 1)
            .animation(.easeOut(duration: 0.15), value: configuration.isPressed)
            .contentShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
    }
}

struct SecondaryButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.semibold))
            .foregroundStyle(Theme.accent)
            .frame(maxWidth: .infinity, minHeight: 52)
            .padding(.horizontal, 20)
            .background(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .fill(configuration.isPressed ? Theme.accentSoft : Theme.surface)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .strokeBorder(Theme.hairline, lineWidth: 1)
            )
            .scaleEffect(configuration.isPressed ? 0.985 : 1)
            .animation(.easeOut(duration: 0.15), value: configuration.isPressed)
            .contentShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
    }
}
