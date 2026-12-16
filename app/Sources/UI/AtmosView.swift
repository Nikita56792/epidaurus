import SwiftUI

/// Top view of the room: each Atmos element at its position; colour and halo
/// show height, size and brightness show its level.
struct AtmosView: View {
    @ObservedObject var player: PlayerController

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 30.0, paused: !player.isPlaying)) { _ in
            // `clock.time` is already anchored to audible media time (including `audioDelay`).
            let objects = player.core?.objects(at: player.clock.time) ?? []
            Canvas { ctx, size in
                let side = min(size.width, size.height) - 8
                let room = CGRect(x: (size.width - side) / 2, y: (size.height - side) / 2, width: side, height: side)
                ctx.stroke(Path(roundedRect: room, cornerRadius: 10), with: .color(.white.opacity(0.18)), lineWidth: 1)
                // screen
                let screen = CGRect(x: room.minX + side * 0.2, y: room.minY + 4, width: side * 0.6, height: 3)
                ctx.fill(Path(roundedRect: screen, cornerRadius: 1.5), with: .color(.white.opacity(0.5)))
                // listener
                let c = CGPoint(x: room.midX, y: room.midY)
                ctx.fill(Path(ellipseIn: CGRect(x: c.x - 5, y: c.y - 5, width: 10, height: 10)), with: .color(.white.opacity(0.6)))
                ctx.stroke(Path { p in
                    p.move(to: CGPoint(x: c.x - 4, y: c.y - 6)); p.addLine(to: CGPoint(x: c.x, y: c.y - 11)); p.addLine(to: CGPoint(x: c.x + 4, y: c.y - 6))
                }, with: .color(.white.opacity(0.6)), lineWidth: 1.2)
                for o in objects where o.gain > 0 {
                    let p = CGPoint(x: room.midX + CGFloat(o.x) * side * 0.44, y: room.midY - CGFloat(o.y) * side * 0.44)
                    let level = CGFloat(min(1, sqrt(Double(o.level)) * 2.2))
                    let r = 3 + level * 9
                    let z = CGFloat(o.z)
                    let color = Color(hue: 0.58 - 0.5 * z, saturation: 0.75, brightness: 1)
                    if z > 0.05 {
                        let halo = r + 4 + z * 6
                        ctx.stroke(Path(ellipseIn: CGRect(x: p.x - halo, y: p.y - halo, width: halo * 2, height: halo * 2)),
                                   with: .color(color.opacity(0.35)), lineWidth: 1)
                    }
                    ctx.fill(Path(ellipseIn: CGRect(x: p.x - r, y: p.y - r, width: r * 2, height: r * 2)),
                             with: .color(color.opacity(o.isBed ? 0.35 + 0.5 * level : 0.45 + 0.55 * level)))
                }
            }
        }
    }
}
