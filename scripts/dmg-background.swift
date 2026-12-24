// Draws the macOS installer (DMG) window background at 1x and 2x.
// Run from the repository root: scripts/dmg-background.sh
// The layout matches `[package.metadata.packager.dmg]` in crates/streamgg-app/Cargo.toml (window 660x400, icons at
// y 190, app at x 170, Applications at x 490, icon size 128); change both together.
import AppKit
import CoreText

let W: CGFloat = 660, H: CGFloat = 400
let appX: CGFloat = 170, appsX: CGFloat = 490, iconY: CGFloat = 190

func color(_ hex: UInt32) -> CGColor {
    CGColor(srgbRed: CGFloat(hex >> 16 & 0xFF) / 255, green: CGFloat(hex >> 8 & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: 1)
}
let ground = color(0x0B0B0C), surface = color(0x141414), border = color(0x2A2A2A)
let accent = color(0xC6F24E), accentBorder = color(0x3A4A1A), accentTint = color(0x1A1E0F)
let text = color(0xEDEBE4), text2 = color(0xA8A8A0), text3 = color(0x8F8F87)

func font(_ file: String, _ size: CGFloat) -> CTFont {
    let url = URL(fileURLWithPath: "crates/streamgg-app/assets/fonts/" + file)
    guard let descs = CTFontManagerCreateFontDescriptorsFromData(try! Data(contentsOf: url) as CFData)
        as? [CTFontDescriptor], let d = descs.first else { fatalError("cannot load \(file)") }
    return CTFontCreateWithFontDescriptor(d, size, nil)
}

/// Draws `s` with its baseline at `y` (top-left origin); `anchor` 0 = left, 0.5 = centre, 1 = right.
func draw(_ s: String, _ f: CTFont, _ c: CGColor, x: CGFloat, y: CGFloat, anchor: CGFloat = 0,
          tracking: CGFloat = 0, in ctx: CGContext) {
    let attrs: [NSAttributedString.Key: Any] = [
        NSAttributedString.Key(kCTFontAttributeName as String): f,
        NSAttributedString.Key(kCTForegroundColorAttributeName as String): c,
        NSAttributedString.Key(kCTKernAttributeName as String): tracking,
    ]
    let line = CTLineCreateWithAttributedString(NSAttributedString(string: s, attributes: attrs))
    let width = CTLineGetTypographicBounds(line, nil, nil, nil)
    ctx.saveGState()
    ctx.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
    ctx.textPosition = CGPoint(x: x - CGFloat(width) * anchor, y: y)
    CTLineDraw(line, ctx)
    ctx.restoreGState()
}

func render(scale: CGFloat, to path: String) {
    let ctx = CGContext(data: nil, width: Int(W * scale), height: Int(H * scale), bitsPerComponent: 8,
                        bytesPerRow: 0, space: CGColorSpace(name: CGColorSpace.sRGB)!,
                        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    // Top-left origin in points, like the Finder window.
    ctx.translateBy(x: 0, y: H * scale)
    ctx.scaleBy(x: scale, y: -scale)
    let hair = 1 / scale

    ctx.setFillColor(ground)
    ctx.fill(CGRect(x: 0, y: 0, width: W, height: H))

    // Header: the boxed GG wordmark and a mono step label.
    ctx.setFillColor(accent)
    ctx.fill(CGRect(x: 32, y: 26, width: 26, height: 26))
    draw("GG", font("unbounded-latin-600-normal.ttf", 10.5), ground, x: 45, y: 43.5,
         anchor: 0.5, in: ctx)
    draw("StreamGG", font("unbounded-latin-600-normal.ttf", 16), text, x: 68, y: 45,
         tracking: -0.16, in: ctx)
    draw("INSTALL", font("jetbrains-mono-latin-500-normal.ttf", 10.5), text3,
         x: W - 32, y: 43, anchor: 1, tracking: 1.2, in: ctx)
    ctx.setFillColor(border)
    ctx.fill(CGRect(x: 0, y: 78, width: W, height: hair))

    // Slots behind the two icons; Finder draws each icon (128) and its label inside one.
    let slotW: CGFloat = 176, slotTop = iconY - 82, slotH: CGFloat = 196
    for (x, lime) in [(appX, true), (appsX, false)] {
        let r = CGRect(x: x - slotW / 2, y: slotTop, width: slotW, height: slotH)
        ctx.setFillColor(lime ? accentTint : surface)
        ctx.fill(r)
        ctx.setStrokeColor(lime ? accentBorder : border)
        ctx.setLineWidth(hair)
        ctx.stroke(r.insetBy(dx: hair / 2, dy: hair / 2))
    }

    // Arrow from the app to Applications.
    let a0 = appX + slotW / 2 + 18, a1 = appsX - slotW / 2 - 18
    ctx.setStrokeColor(accent)
    ctx.setLineWidth(2)
    ctx.setLineCap(.square)
    ctx.setLineDash(phase: 0, lengths: [6, 6])
    ctx.move(to: CGPoint(x: a0, y: iconY))
    ctx.addLine(to: CGPoint(x: a1 - 6, y: iconY))
    ctx.strokePath()
    ctx.setLineDash(phase: 0, lengths: [])
    ctx.setLineJoin(.miter)
    ctx.move(to: CGPoint(x: a1 - 9, y: iconY - 8))
    ctx.addLine(to: CGPoint(x: a1, y: iconY))
    ctx.addLine(to: CGPoint(x: a1 - 9, y: iconY + 8))
    ctx.strokePath()

    // Instruction.
    draw("Drag StreamGG into Applications to install",
         font("plus-jakarta-sans-latin-500-normal.ttf", 14), text2,
         x: W / 2, y: 352, anchor: 0.5, in: ctx)

    let rep = NSBitmapImageRep(cgImage: ctx.makeImage()!)
    rep.size = NSSize(width: W, height: H)
    try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: path))
}

let out = CommandLine.arguments[1]
render(scale: 1, to: out + "/dmg-background.png")
render(scale: 2, to: out + "/dmg-background@2x.png")
