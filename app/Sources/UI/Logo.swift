import SwiftUI

/// Vector logo: a rounded "screen" with a play triangle and three spatial
/// arcs radiating from it.
struct AppLogo: View {
    var size: CGFloat = 128

    var body: some View {
        Canvas { ctx, sz in
            let s = min(sz.width, sz.height)
            let rect = CGRect(x: 0, y: 0, width: s, height: s)
            // macOS icon grid: 824/1024 body with 100 px margins
            let body = rect.insetBy(dx: s * 0.098, dy: s * 0.098)
            let corner = body.width * 0.225
            let bg = Path(roundedRect: body, cornerRadius: corner, style: .continuous)
            ctx.drawLayer { l in
                l.addFilter(.shadow(color: .black.opacity(0.35), radius: s * 0.02, y: s * 0.012))
                l.fill(bg, with: .linearGradient(
                    Gradient(colors: [Color(red: 0.13, green: 0.14, blue: 0.20), Color(red: 0.04, green: 0.04, blue: 0.07)]),
                    startPoint: CGPoint(x: body.midX, y: body.minY), endPoint: CGPoint(x: body.midX, y: body.maxY)))
            }
            ctx.stroke(bg, with: .color(.white.opacity(0.08)), lineWidth: s * 0.004)

            // spatial arcs
            let center = CGPoint(x: body.minX + body.width * 0.36, y: body.midY)
            let accent = Gradient(colors: [Color(red: 0.36, green: 0.80, blue: 1.0), Color(red: 0.62, green: 0.42, blue: 1.0)])
            for (i, r) in [0.27, 0.365, 0.46].enumerated() {
                let radius = body.width * r
                var arc = Path()
                arc.addArc(center: center, radius: radius, startAngle: .degrees(-40), endAngle: .degrees(40), clockwise: false)
                ctx.stroke(arc, with: .linearGradient(accent, startPoint: CGPoint(x: center.x, y: body.minY), endPoint: CGPoint(x: center.x, y: body.maxY)),
                           style: StrokeStyle(lineWidth: body.width * 0.052, lineCap: .round))
                _ = i
            }
            // play triangle
            let h = body.width * 0.36
            let tri = Path { p in
                let x0 = body.minX + body.width * 0.17
                p.move(to: CGPoint(x: x0, y: body.midY - h / 2))
                p.addLine(to: CGPoint(x: x0 + h * 0.9, y: body.midY))
                p.addLine(to: CGPoint(x: x0, y: body.midY + h / 2))
                p.closeSubpath()
            }
            let rounded = tri.strokedPath(StrokeStyle(lineWidth: body.width * 0.06, lineJoin: .round)).union(tri)
            ctx.fill(rounded, with: .linearGradient(
                Gradient(colors: [.white, Color(white: 0.86)]),
                startPoint: CGPoint(x: body.midX, y: body.midY - h / 2), endPoint: CGPoint(x: body.midX, y: body.midY + h / 2)))
        }
        .frame(width: size, height: size)
    }
}
