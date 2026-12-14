import SwiftUI

/// A single leaf: a pointed oval with its tip at the top.
struct LeafShape: Shape {
    func path(in rect: CGRect) -> Path {
        var path = Path()
        let base = CGPoint(x: rect.midX, y: rect.maxY)
        let tip = CGPoint(x: rect.midX, y: rect.minY)
        path.move(to: base)
        path.addCurve(
            to: tip,
            control1: CGPoint(x: rect.maxX + rect.width * 0.05, y: rect.maxY - rect.height * 0.30),
            control2: CGPoint(x: rect.maxX - rect.width * 0.10, y: rect.minY + rect.height * 0.22)
        )
        path.addCurve(
            to: base,
            control1: CGPoint(x: rect.minX + rect.width * 0.10, y: rect.minY + rect.height * 0.22),
            control2: CGPoint(x: rect.minX - rect.width * 0.05, y: rect.maxY - rect.height * 0.30)
        )
        path.closeSubpath()
        return path
    }
}

/// Midrib of a leaf, drawn on top of `LeafShape` in the same rect.
private struct LeafVein: Shape {
    func path(in rect: CGRect) -> Path {
        var path = Path()
        path.move(to: CGPoint(x: rect.midX, y: rect.maxY - rect.height * 0.08))
        path.addQuadCurve(
            to: CGPoint(x: rect.midX, y: rect.minY + rect.height * 0.22),
            control: CGPoint(x: rect.midX + rect.width * 0.06, y: rect.midY)
        )
        return path
    }
}

/// Two overlapping leaves leaning away from a shared stem.
struct LeafMark: View {
    var size: CGFloat = 22
    var color: Color = Theme.accent

    var body: some View {
        let leaf = CGSize(width: size * 0.50, height: size * 0.86)
        ZStack {
            LeafShape()
                .fill(color.opacity(0.42))
                .frame(width: leaf.width, height: leaf.height)
                .rotationEffect(.degrees(32), anchor: .bottom)
                .offset(x: size * 0.06)
            LeafShape()
                .fill(color)
                .frame(width: leaf.width, height: leaf.height)
                .overlay(
                    LeafVein()
                        .stroke(Theme.background.opacity(0.55), style: StrokeStyle(lineWidth: max(1, size * 0.045), lineCap: .round))
                )
                .rotationEffect(.degrees(-22), anchor: .bottom)
                .offset(x: -size * 0.04)
        }
        .frame(width: size, height: size, alignment: .bottom)
        .accessibilityHidden(true)
    }
}

struct Wordmark: View {
    var body: some View {
        HStack(spacing: 8) {
            LeafMark(size: 22)
            Text("AxioSozo")
                .font(.subheadline.weight(.semibold))
                .tracking(0.2)
                .foregroundStyle(Theme.ink)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("AxioSozo")
    }
}

#Preview {
    VStack(spacing: 24) {
        Wordmark()
        LeafMark(size: 96)
    }
    .padding()
    .background(Theme.background)
}
