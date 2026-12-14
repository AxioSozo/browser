import SwiftUI

/// Vector scene: a phone and a computer joined by a dotted link.
/// Disconnected: muted, broken link. Connected: accent dots flowing toward the computer.
struct ConnectionScene: View {
    var isConnected: Bool

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        ZStack {
            // Soft ground the devices rest on.
            Ellipse()
                .fill(isConnected ? Theme.accentSoft : Theme.surfaceRaised)
                .frame(height: 30)
                .padding(.horizontal, 8)
                .frame(maxHeight: .infinity, alignment: .bottom)
                .padding(.bottom, 2)

            HStack(alignment: .bottom, spacing: 0) {
                PhoneGlyph(isConnected: isConnected)
                    .padding(.bottom, 12)
                link
                    .frame(height: 24)
                    .padding(.bottom, 48)
                ComputerGlyph(isConnected: isConnected)
                    .padding(.bottom, 10)
            }
            .padding(.horizontal, 18)
        }
        .frame(height: 150)
        .animation(.spring(response: 0.5, dampingFraction: 0.82), value: isConnected)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(isConnected
            ? "Illustratie: telefoon en computer zijn gekoppeld"
            : "Illustratie: telefoon en computer zijn niet gekoppeld")
    }

    private var link: some View {
        TimelineView(.animation(paused: !isConnected || reduceMotion)) { context in
            let phase = isConnected && !reduceMotion
                ? -CGFloat(context.date.timeIntervalSinceReferenceDate.truncatingRemainder(dividingBy: 1)) * 9
                : 0
            ZStack {
                DottedLink()
                    .stroke(
                        isConnected ? Theme.accent : Theme.inkTertiary.opacity(0.7),
                        style: StrokeStyle(lineWidth: 3.2, lineCap: .round, dash: [0.1, 9], dashPhase: phase)
                    )
                    .mask(alignment: .center) {
                        // Break the link in the middle while disconnected.
                        HStack(spacing: isConnected ? 0 : 30) {
                            Rectangle()
                            Rectangle()
                        }
                    }

                LinkBadge(isConnected: isConnected)
            }
        }
        .padding(.horizontal, 6)
        .frame(maxWidth: .infinity)
    }
}

private struct DottedLink: Shape {
    func path(in rect: CGRect) -> Path {
        var path = Path()
        path.move(to: CGPoint(x: rect.minX, y: rect.midY))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.midY))
        return path
    }
}

private struct LinkBadge: View {
    var isConnected: Bool

    var body: some View {
        ZStack {
            Circle()
                .fill(isConnected ? Theme.accent : Theme.surface)
            Circle()
                .strokeBorder(isConnected ? Color.clear : Theme.hairline, lineWidth: 1)
            Image(systemName: isConnected ? "checkmark" : "link")
                .font(.system(size: 10, weight: .bold))
                .foregroundStyle(isConnected ? Theme.onAccent : Theme.inkTertiary)
                .contentTransition(.symbolEffect(.replace))
        }
        .frame(width: 24, height: 24)
        .shadow(color: .black.opacity(isConnected ? 0.10 : 0.04), radius: 6, y: 2)
    }
}

private struct PhoneGlyph: View {
    var isConnected: Bool

    var body: some View {
        ZStack(alignment: .top) {
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(Theme.surface)
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(Theme.ink.opacity(0.85), lineWidth: 2.2)
            // Screen
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .fill(isConnected ? Theme.accentSoft : Theme.surfaceRaised)
                .padding(5)
            Capsule()
                .fill(Theme.ink.opacity(0.85))
                .frame(width: 13, height: 4)
                .padding(.top, 8)
            LeafMark(size: 18, color: isConnected ? Theme.accent : Theme.inkTertiary)
                .frame(maxHeight: .infinity)
        }
        .frame(width: 50, height: 92)
    }
}

private struct ComputerGlyph: View {
    var isConnected: Bool

    var body: some View {
        VStack(spacing: 0) {
            ZStack {
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Theme.surface)
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(Theme.ink.opacity(0.85), lineWidth: 2.2)
                RoundedRectangle(cornerRadius: 5, style: .continuous)
                    .fill(isConnected ? Theme.accentSoft : Theme.surfaceRaised)
                    .padding(6)
                // A hint of a browser window: a tab strip and two content lines.
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 3) {
                        ForEach(0..<3) { _ in
                            Circle().frame(width: 4, height: 4)
                        }
                    }
                    .foregroundStyle(Theme.inkTertiary.opacity(0.8))
                    Spacer(minLength: 0)
                    HStack(alignment: .bottom, spacing: 6) {
                        LeafMark(size: 16, color: isConnected ? Theme.accent : Theme.inkTertiary)
                        VStack(alignment: .leading, spacing: 4) {
                            Capsule().frame(width: 38, height: 3.5)
                            Capsule().frame(width: 24, height: 3.5)
                        }
                        .foregroundStyle(Theme.inkTertiary.opacity(0.55))
                        .padding(.bottom, 2)
                    }
                    Spacer(minLength: 0)
                }
                .padding(12)
            }
            .frame(width: 118, height: 78)

            // Stand
            Path { path in
                path.move(to: CGPoint(x: 10, y: 0))
                path.addLine(to: CGPoint(x: 6, y: 12))
                path.move(to: CGPoint(x: 18, y: 0))
                path.addLine(to: CGPoint(x: 22, y: 12))
            }
            .stroke(Theme.ink.opacity(0.85), style: StrokeStyle(lineWidth: 2.2, lineCap: .round))
            .frame(width: 28, height: 12)
            Capsule()
                .fill(Theme.ink.opacity(0.85))
                .frame(width: 44, height: 3)
        }
    }
}

#Preview {
    VStack(spacing: 32) {
        ConnectionScene(isConnected: false)
        ConnectionScene(isConnected: true)
    }
    .padding()
    .background(Theme.background)
}
