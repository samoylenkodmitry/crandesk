#!/usr/bin/env swift
// Generates CranDesk's app icon and system tray icons for macOS, iOS, Android, and Linux.
// Usage: swift scripts/generate-icons.swift

import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let fileManager = FileManager.default
let scriptURL = URL(fileURLWithPath: CommandLine.arguments[0]).standardizedFileURL
let rootURL = scriptURL.deletingLastPathComponent().deletingLastPathComponent()

func rgba(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat, _ a: CGFloat = 1.0) -> CGColor {
    CGColor(colorSpace: CGColorSpaceCreateDeviceRGB(), components: [r, g, b, a])!
}

func roundedRectPath(_ rect: CGRect, radius: CGFloat) -> CGPath {
    CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil)
}

func makeContext(size: Int) -> CGContext {
    let cs = CGColorSpaceCreateDeviceRGB()
    let ctx = CGContext(
        data: nil,
        width: size,
        height: size,
        bitsPerComponent: 8,
        bytesPerRow: size * 4,
        space: cs,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    )!
    ctx.interpolationQuality = .high
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    return ctx
}

func savePNG(_ image: CGImage, to url: URL) {
    try! fileManager.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(dest, image, nil)
    guard CGImageDestinationFinalize(dest) else {
        fatalError("Failed to write PNG: \(url.path)")
    }
}

func saveRawRGBA(_ image: CGImage, to url: URL) {
    let w = image.width
    let h = image.height
    var buf = [UInt8](repeating: 0, count: w * h * 4)
    let cs = CGColorSpaceCreateDeviceRGB()
    // Non-premultiplied RGBA8 for winit / tray-icon / Cranpose ImageBitmap::from_rgba8.
    let ctx = CGContext(
        data: &buf,
        width: w,
        height: h,
        bitsPerComponent: 8,
        bytesPerRow: w * 4,
        space: cs,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    )!
    ctx.interpolationQuality = .high
    ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
    // Un-premultiply alpha cleanly so semi-transparent pixels match straight RGBA8.
    for i in stride(from: 0, to: buf.count, by: 4) {
        let a = Int(buf[i + 3])
        if a > 0 && a < 255 {
            buf[i] = UInt8(min(255, (Int(buf[i]) * 255 + a / 2) / a))
            buf[i + 1] = UInt8(min(255, (Int(buf[i + 1]) * 255 + a / 2) / a))
            buf[i + 2] = UInt8(min(255, (Int(buf[i + 2]) * 255 + a / 2) / a))
        }
    }
    try! fileManager.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    try! Data(buf).write(to: url)
}

/// Renders the master CranDesk icon on a 1024x1024 coordinate space.
/// When `squircleClip` is true, clips to a macOS/Linux rounded-square squircle with transparent corners
/// (used for macOS .icns and Linux window/tray icons). When false, fills the full bleed square
/// (used for iOS AppIcon and Android adaptive/launcher assets).
func renderAppIcon(size: Int, squircleClip: Bool, padFraction: CGFloat = 0.0) -> CGImage {
    let ctx = makeContext(size: size)
    let scale = CGFloat(size) / 1024.0
    ctx.scaleBy(x: scale, y: scale)

    // Work in top-left origin coordinates (0,0 top-left -> 1024,1024 bottom-right).
    ctx.translateBy(x: 0, y: 1024)
    ctx.scaleBy(x: 1, y: -1)

    let inset = 1024.0 * padFraction
    let canvas = CGRect(x: inset, y: inset, width: 1024.0 - inset * 2, height: 1024.0 - inset * 2)

    if squircleClip {
        // Subtle outer drop shadow for macOS Dock polish.
        let radius = canvas.width * 0.225
        let bgPath = roundedRectPath(canvas, radius: radius)
        if padFraction > 0.01 {
            ctx.saveGState()
            ctx.setShadow(offset: CGSize(width: 0, height: -18), blur: 36, color: rgba(0, 0, 0, 0.42))
            ctx.addPath(bgPath)
            ctx.setFillColor(rgba(0.05, 0.07, 0.14, 1.0))
            ctx.fillPath()
            ctx.restoreGState()
        }
        ctx.addPath(bgPath)
        ctx.clip()
    }

    // 1. Deep rich midnight obsidian -> royal navy radial gradient background.
    let cs = CGColorSpaceCreateDeviceRGB()
    let bgGrad = CGGradient(
        colorsSpace: cs,
        colors: [
            rgba(0.095, 0.165, 0.34, 1.0),
            rgba(0.055, 0.090, 0.20, 1.0),
            rgba(0.028, 0.042, 0.095, 1.0),
        ] as CFArray,
        locations: [0.0, 0.52, 1.0]
    )!
    ctx.drawRadialGradient(
        bgGrad,
        startCenter: CGPoint(x: 512, y: 260),
        startRadius: 30,
        endCenter: CGPoint(x: 512, y: 560),
        endRadius: 720,
        options: [.drawsBeforeStartLocation, .drawsAfterEndLocation]
    )

    // 2. Ambient cyan/cobalt glow behind the linked displays.
    let auraGrad = CGGradient(
        colorsSpace: cs,
        colors: [
            rgba(0.13, 0.83, 0.93, 0.30),
            rgba(0.23, 0.51, 0.96, 0.16),
            rgba(0.23, 0.51, 0.96, 0.0),
        ] as CFArray,
        locations: [0.0, 0.48, 1.0]
    )!
    ctx.drawRadialGradient(
        auraGrad,
        startCenter: CGPoint(x: 540, y: 520),
        startRadius: 20,
        endCenter: CGPoint(x: 540, y: 520),
        endRadius: 420,
        options: [.drawsAfterEndLocation]
    )

    // Subtle specular top rim inside squircle.
    if squircleClip {
        ctx.saveGState()
        ctx.addPath(roundedRectPath(canvas.insetBy(dx: 5, dy: 5), radius: canvas.width * 0.22))
        ctx.setLineWidth(10)
        ctx.setStrokeColor(rgba(0.65, 0.85, 1.0, 0.16))
        ctx.strokePath()
        ctx.restoreGState()
    }

    // Scale inner artwork around center to fit comfortably inside circular/squircle masks.
    ctx.saveGState()
    let artScale: CGFloat = squircleClip ? (1.0 - padFraction * 2.0) : 1.0
    ctx.translateBy(x: 512, y: 512)
    ctx.scaleBy(x: artScale, y: artScale)
    ctx.translateBy(x: -512, y: -512)

    // 3. Rear Host Display (sleek dark glass monitor, upper-left).
    let backRect = CGRect(x: 162, y: 205, width: 520, height: 365)
    let backPath = roundedRectPath(backRect, radius: 52)
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -20), blur: 40, color: rgba(0, 0, 0, 0.55))
    ctx.addPath(backPath)
    ctx.setFillColor(rgba(0.08, 0.13, 0.26, 0.95))
    ctx.fillPath()
    ctx.restoreGState()

    // Gradient fill inside rear monitor.
    ctx.saveGState()
    ctx.addPath(backPath)
    ctx.clip()
    let backFill = CGGradient(
        colorsSpace: cs,
        colors: [
            rgba(0.16, 0.25, 0.46, 0.96),
            rgba(0.08, 0.13, 0.26, 0.98),
        ] as CFArray,
        locations: [0.0, 1.0]
    )!
    ctx.drawLinearGradient(
        backFill,
        start: CGPoint(x: backRect.minX, y: backRect.minY),
        end: CGPoint(x: backRect.maxX, y: backRect.maxY),
        options: []
    )
    // Subtle header strip + three status dots on rear monitor.
    ctx.setFillColor(rgba(1.0, 1.0, 1.0, 0.08))
    ctx.fill(CGRect(x: backRect.minX, y: backRect.minY, width: backRect.width, height: 64))
    for (idx, col) in [
        rgba(0.98, 0.42, 0.42, 0.85),
        rgba(0.98, 0.78, 0.30, 0.85),
        rgba(0.24, 0.85, 0.55, 0.85),
    ].enumerated() {
        ctx.setFillColor(col)
        ctx.fillEllipse(in: CGRect(x: backRect.minX + 34 + CGFloat(idx) * 32, y: backRect.minY + 23, width: 18, height: 18))
    }
    ctx.restoreGState()

    // Crisp metallic-violet rim on rear monitor.
    ctx.saveGState()
    ctx.addPath(backPath)
    ctx.setLineWidth(14)
    ctx.setStrokeColor(rgba(0.54, 0.70, 0.98, 0.55))
    ctx.strokePath()
    ctx.restoreGState()

    // 4. Front Remote Display (vibrant electric cyan-to-cobalt glowing frame, lower-right).
    let frontRect = CGRect(x: 342, y: 405, width: 520, height: 390)
    let frontPath = roundedRectPath(frontRect, radius: 56)

    // Deep drop shadow separating front screen from rear screen.
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: -10, height: -26), blur: 48, color: rgba(0.0, 0.02, 0.08, 0.72))
    ctx.addPath(frontPath)
    ctx.setFillColor(rgba(0.05, 0.11, 0.24, 1.0))
    ctx.fillPath()
    ctx.restoreGState()

    // Inner luminous gradient of front screen.
    ctx.saveGState()
    ctx.addPath(frontPath)
    ctx.clip()
    let frontFill = CGGradient(
        colorsSpace: cs,
        colors: [
            rgba(0.07, 0.22, 0.44, 1.0),
            rgba(0.06, 0.13, 0.30, 1.0),
            rgba(0.11, 0.10, 0.32, 1.0),
        ] as CFArray,
        locations: [0.0, 0.55, 1.0]
    )!
    ctx.drawLinearGradient(
        frontFill,
        start: CGPoint(x: frontRect.minX, y: frontRect.minY),
        end: CGPoint(x: frontRect.maxX, y: frontRect.maxY),
        options: []
    )
    // Bright cyan inner sweep highlight (glass reflection).
    let sweep = CGGradient(
        colorsSpace: cs,
        colors: [
            rgba(0.13, 0.86, 0.96, 0.32),
            rgba(0.13, 0.86, 0.96, 0.0),
        ] as CFArray,
        locations: [0.0, 1.0]
    )!
    ctx.drawRadialGradient(
        sweep,
        startCenter: CGPoint(x: frontRect.minX + 120, y: frontRect.minY + 90),
        startRadius: 10,
        endCenter: CGPoint(x: frontRect.minX + 180, y: frontRect.minY + 140),
        endRadius: 340,
        options: []
    )
    // Subtle precision grid / tile lines hinting at dirty-tile sub-5ms streaming.
    ctx.setStrokeColor(rgba(0.25, 0.85, 0.98, 0.12))
    ctx.setLineWidth(3)
    for gx in stride(from: frontRect.minX + 86, to: frontRect.maxX, by: 86) {
        ctx.move(to: CGPoint(x: gx, y: frontRect.minY))
        ctx.addLine(to: CGPoint(x: gx, y: frontRect.maxY))
    }
    for gy in stride(from: frontRect.minY + 86, to: frontRect.maxY, by: 86) {
        ctx.move(to: CGPoint(x: frontRect.minX, y: gy))
        ctx.addLine(to: CGPoint(x: frontRect.maxX, y: gy))
    }
    ctx.strokePath()
    ctx.restoreGState()

    // Electric cyan -> vibrant cobalt gradient stroke on front display border.
    ctx.saveGState()
    ctx.addPath(frontPath)
    ctx.setLineWidth(20)
    ctx.replacePathWithStrokedPath()
    ctx.clip()
    let borderGrad = CGGradient(
        colorsSpace: cs,
        colors: [
            rgba(0.18, 0.92, 0.98, 1.0),
            rgba(0.23, 0.56, 0.99, 1.0),
            rgba(0.55, 0.44, 0.99, 1.0),
        ] as CFArray,
        locations: [0.0, 0.52, 1.0]
    )!
    ctx.drawLinearGradient(
        borderGrad,
        start: CGPoint(x: frontRect.minX, y: frontRect.minY),
        end: CGPoint(x: frontRect.maxX, y: frontRect.maxY),
        options: [.drawsBeforeStartLocation, .drawsAfterEndLocation]
    )
    ctx.restoreGState()

    // 5. Instant-link glowing beam connecting rear host to front cursor tip.
    ctx.saveGState()
    let beamPath = CGMutablePath()
    beamPath.move(to: CGPoint(x: 278, y: 375))
    beamPath.addQuadCurve(to: CGPoint(x: 520, y: 505), control: CGPoint(x: 345, y: 500))
    ctx.setShadow(offset: .zero, blur: 26, color: rgba(0.13, 0.90, 0.98, 0.9))
    ctx.addPath(beamPath)
    ctx.setLineCap(.round)
    ctx.setLineWidth(20)
    ctx.setStrokeColor(rgba(0.22, 0.92, 0.98, 0.92))
    ctx.strokePath()
    // Source node pulse dot on rear screen.
    ctx.setFillColor(rgba(0.85, 0.99, 1.0, 1.0))
    ctx.fillEllipse(in: CGRect(x: 256, y: 353, width: 44, height: 44))
    ctx.restoreGState()

    // 6. Precision geometric pointer cursor (pure white with luminous cyan edge shadow).
    let cursor = CGMutablePath()
    cursor.move(to: CGPoint(x: 510, y: 492))
    cursor.addLine(to: CGPoint(x: 510, y: 724))
    cursor.addLine(to: CGPoint(x: 576, y: 660))
    cursor.addLine(to: CGPoint(x: 634, y: 742))
    cursor.addLine(to: CGPoint(x: 682, y: 708))
    cursor.addLine(to: CGPoint(x: 622, y: 628))
    cursor.addLine(to: CGPoint(x: 716, y: 620))
    cursor.closeSubpath()

    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -12), blur: 32, color: rgba(0.10, 0.85, 0.98, 0.78))
    ctx.addPath(cursor)
    ctx.setFillColor(rgba(1.0, 1.0, 1.0, 1.0))
    ctx.fillPath()
    ctx.restoreGState()

    ctx.saveGState()
    ctx.addPath(cursor)
    ctx.setLineJoin(.round)
    ctx.setLineWidth(10)
    ctx.setStrokeColor(rgba(0.06, 0.14, 0.30, 0.65))
    ctx.strokePath()
    ctx.restoreGState()

    ctx.restoreGState()
    return ctx.makeImage()!
}

/// Renders a razor-sharp monochrome white-on-transparent macOS menu-bar template icon (64x64).
/// When `sharingActive` is true, adds a crisp solid status badge in the top-right corner.
func renderTrayTemplate(size: Int, sharingActive: Bool) -> CGImage {
    let ctx = makeContext(size: size)
    let scale = CGFloat(size) / 64.0
    ctx.scaleBy(x: scale, y: scale)
    ctx.translateBy(x: 0, y: 64)
    ctx.scaleBy(x: 1, y: -1)

    let white = rgba(1.0, 1.0, 1.0, 1.0)

    // Rear display outline (top-left, clipped neatly behind front display).
    let back = CGRect(x: 7, y: 10, width: 32, height: 24)
    let front = CGRect(x: 22, y: 24, width: 35, height: 28)

    ctx.saveGState()
    // Clip out front display area (+ small gap) so rear outline breaks cleanly behind it.
    let outer = CGMutablePath()
    outer.addRect(CGRect(x: 0, y: 0, width: 64, height: 64))
    outer.addPath(roundedRectPath(front.insetBy(dx: -3.5, dy: -3.5), radius: 7.5))
    ctx.addPath(outer)
    ctx.clip(using: .evenOdd)

    ctx.addPath(roundedRectPath(back, radius: 5.5))
    ctx.setLineWidth(4.5)
    ctx.setStrokeColor(white)
    ctx.strokePath()
    ctx.restoreGState()

    // Front display bold rounded outline.
    ctx.saveGState()
    ctx.addPath(roundedRectPath(front, radius: 6.0))
    ctx.setLineWidth(4.8)
    ctx.setStrokeColor(white)
    ctx.strokePath()
    ctx.restoreGState()

    // Crisp pointer arrow inside front display.
    let ptr = CGMutablePath()
    ptr.move(to: CGPoint(x: 34, y: 31))
    ptr.addLine(to: CGPoint(x: 34, y: 46))
    ptr.addLine(to: CGPoint(x: 39, y: 42))
    ptr.addLine(to: CGPoint(x: 43, y: 48))
    ptr.addLine(to: CGPoint(x: 46, y: 46))
    ptr.addLine(to: CGPoint(x: 42, y: 40))
    ptr.addLine(to: CGPoint(x: 48, y: 39))
    ptr.closeSubpath()
    ctx.addPath(ptr)
    ctx.setFillColor(white)
    ctx.fillPath()

    // Optional live-sharing dot badge (top-right).
    if sharingActive {
        ctx.setFillColor(white)
        ctx.fillEllipse(in: CGRect(x: 47, y: 8, width: 11, height: 11))
    }

    return ctx.makeImage()!
}

// 1. Master full-bleed 1024x1024 + embedded raw RGBA assets for desktop window/tray icons.
let assetsDir = rootURL.appendingPathComponent("assets")
let masterFull = renderAppIcon(size: 1024, squircleClip: false)
savePNG(masterFull, to: assetsDir.appendingPathComponent("crandesk-icon-1024.png"))

// macOS-style squircle preview + Linux/Windows 128x128 & 64x64 color RGBA assets.
let masterSquircle1024 = renderAppIcon(size: 1024, squircleClip: true, padFraction: 0.085)
savePNG(masterSquircle1024, to: assetsDir.appendingPathComponent("crandesk-icon-macos-1024.png"))

let winIcon64 = renderAppIcon(size: 64, squircleClip: true, padFraction: 0.04)
savePNG(winIcon64, to: assetsDir.appendingPathComponent("crandesk-icon-64.png"))
saveRawRGBA(winIcon64, to: assetsDir.appendingPathComponent("crandesk-icon-64.rgba"))

// Linux/Windows full-color tray icon with live emerald sharing indicator dot.
let colorSharingCtx = makeContext(size: 64)
colorSharingCtx.draw(winIcon64, in: CGRect(x: 0, y: 0, width: 64, height: 64))
colorSharingCtx.setFillColor(rgba(0.05, 0.08, 0.14, 1.0))
colorSharingCtx.fillEllipse(in: CGRect(x: 42, y: 42, width: 20, height: 20))
colorSharingCtx.setFillColor(rgba(0.18, 0.88, 0.48, 1.0))
colorSharingCtx.fillEllipse(in: CGRect(x: 45, y: 45, width: 14, height: 14))
let colorSharing64 = colorSharingCtx.makeImage()!
savePNG(colorSharing64, to: assetsDir.appendingPathComponent("crandesk-icon-sharing-64.png"))
saveRawRGBA(colorSharing64, to: assetsDir.appendingPathComponent("crandesk-icon-sharing-64.rgba"))

let trayIdle = renderTrayTemplate(size: 44, sharingActive: false)
savePNG(trayIdle, to: assetsDir.appendingPathComponent("tray-template-44.png"))
saveRawRGBA(trayIdle, to: assetsDir.appendingPathComponent("tray-template-44.rgba"))

let traySharing = renderTrayTemplate(size: 44, sharingActive: true)
savePNG(traySharing, to: assetsDir.appendingPathComponent("tray-sharing-44.png"))
saveRawRGBA(traySharing, to: assetsDir.appendingPathComponent("tray-sharing-44.rgba"))

// 2. macOS AppIcon.icns via iconutil.
let iconsetDir = rootURL.appendingPathComponent("target/AppIcon.iconset")
try? fileManager.removeItem(at: iconsetDir)
try! fileManager.createDirectory(at: iconsetDir, withIntermediateDirectories: true)

let macSizes: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]
for (name, px) in macSizes {
    let img = renderAppIcon(size: px, squircleClip: true, padFraction: 0.085)
    savePNG(img, to: iconsetDir.appendingPathComponent(name))
}

let icnsURL = rootURL.appendingPathComponent("macos/AppIcon.icns")
let iconutil = Process()
iconutil.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
iconutil.arguments = ["-c", "icns", iconsetDir.path, "-o", icnsURL.path]
try! iconutil.run()
iconutil.waitUntilExit()
guard iconutil.terminationStatus == 0 else {
    fatalError("iconutil failed with status \(iconutil.terminationStatus)")
}
try? fileManager.removeItem(at: iconsetDir)

// 3. iOS AppIcon asset catalog (compiled by actool in scripts/build-ios.sh) + standalone icons.
let iosSetDir = rootURL.appendingPathComponent("ios/Assets.xcassets/AppIcon.appiconset")
try! fileManager.createDirectory(at: iosSetDir, withIntermediateDirectories: true)
savePNG(renderAppIcon(size: 1024, squircleClip: false), to: iosSetDir.appendingPathComponent("AppIcon-1024.png"))
let iosContents = """
{
  "images" : [
    {
      "filename" : "AppIcon-1024.png",
      "idiom" : "universal",
      "platform" : "ios",
      "size" : "1024x1024"
    }
  ],
  "info" : {
    "author" : "xcode",
    "version" : 1
  }
}
"""
try! iosContents.data(using: .utf8)!.write(to: iosSetDir.appendingPathComponent("Contents.json"))
try! """
{
  "info" : {
    "author" : "xcode",
    "version" : 1
  }
}
""".data(using: .utf8)!.write(to: rootURL.appendingPathComponent("ios/Assets.xcassets/Contents.json"))

// 4. Android mipmap launcher icons (square + round across mdpi..xxxhdpi).
let androidRes = rootURL.appendingPathComponent("android/app/src/main/res")
let androidDensities: [(String, Int)] = [
    ("mipmap-mdpi", 48),
    ("mipmap-hdpi", 72),
    ("mipmap-xhdpi", 96),
    ("mipmap-xxhdpi", 144),
    ("mipmap-xxxhdpi", 192),
]
for (dir, px) in androidDensities {
    let dirURL = androidRes.appendingPathComponent(dir)
    let sq = renderAppIcon(size: px, squircleClip: true, padFraction: 0.04)
    savePNG(sq, to: dirURL.appendingPathComponent("ic_launcher.png"))

    // Circular round icon for Android launchers that use ic_launcher_round.
    let roundCtx = makeContext(size: px)
    roundCtx.addEllipse(in: CGRect(x: 0, y: 0, width: px, height: px))
    roundCtx.clip()
    roundCtx.draw(renderAppIcon(size: px, squircleClip: false), in: CGRect(x: 0, y: 0, width: px, height: px))
    savePNG(roundCtx.makeImage()!, to: dirURL.appendingPathComponent("ic_launcher_round.png"))
}

print("Generated CranDesk icons cleanly across assets/, macos/AppIcon.icns, ios/Assets.xcassets, and android/res/mipmap-*")
