import CoreMedia
import CoreVideo
import Foundation
import ReplayKit
import UIKit
import VideoToolbox

private let gLock = NSLock()
private weak var gActiveHandler: SampleHandler?

private func onRustRequestKeyframe() {
    gLock.lock()
    let h = gActiveHandler
    gLock.unlock()
    h?.requestKeyframe()
}

private func onRustSetVideoMode(_ wantVideo: Bool) {
    gLock.lock()
    let h = gActiveHandler
    gLock.unlock()
    h?.setVideoMode(wantVideo)
}

@objc(CranDeskBroadcast_SampleHandler)
public final class SampleHandler: RPBroadcastSampleHandler {
    private let encodeQueue = DispatchQueue(label: "dev.crandesk.broadcast.enc")
    private var vtSession: VTCompressionSession?
    private var encWidth: Int32 = 0
    private var encHeight: Int32 = 0
    private var wantVideo: Bool = true
    private var forceNextKeyframe: Bool = true
    private var frameCount: Int64 = 0
    private var startedHost: Bool = false
    private let frameGate = DispatchSemaphore(value: 1)
    private var tilesWidth: UInt32 = 0
    private var tilesHeight: UInt32 = 0

    public override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        gLock.lock()
        gActiveHandler = self
        gLock.unlock()

        let w: UInt32 = 720
        let h: UInt32 = 1280
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first?.appendingPathComponent("crandesk").path ?? NSTemporaryDirectory()
        let devName = UIDevice.current.name
        let hidOverride = (setupInfo?["hidBridge"] as? String) ?? ""

        let ok = devName.withCString { namePtr in
            dir.withCString { dirPtr in
                hidOverride.withCString { hidPtr in
                    crandesk_ios_broadcast_start(
                        namePtr,
                        9970,
                        dirPtr,
                        w,
                        h,
                        60,
                        hidPtr,
                        onRustRequestKeyframe,
                        onRustSetVideoMode
                    )
                }
            }
        }
        startedHost = ok
    }

    public override func broadcastFinished() {
        gLock.lock()
        if gActiveHandler === self {
            gActiveHandler = nil
        }
        gLock.unlock()

        encodeQueue.sync {
            if let s = vtSession {
                VTCompressionSessionInvalidate(s)
                vtSession = nil
            }
        }
        if startedHost {
            crandesk_ios_broadcast_stop()
            startedHost = false
        }
    }

    func requestKeyframe() {
        encodeQueue.async {
            self.forceNextKeyframe = true
        }
    }

    func setVideoMode(_ video: Bool) {
        encodeQueue.async {
            self.wantVideo = video
            if video {
                self.forceNextKeyframe = true
            }
        }
    }

    public override func processSampleBuffer(
        _ sampleBuffer: CMSampleBuffer,
        with sampleBufferType: RPSampleBufferType
    ) {
        guard sampleBufferType == .video, startedHost else { return }
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let srcW = CVPixelBufferGetWidth(pixelBuffer)
        let srcH = CVPixelBufferGetHeight(pixelBuffer)
        guard srcW >= 16, srcH >= 16 else { return }
        let tNow = DispatchTime.now().uptimeNanoseconds

        // Drop incoming frame if encoder queue is still busy so IOSurfaces never pile up past 50 MB.
        guard frameGate.wait(timeout: .now()) == .success else { return }
        encodeQueue.async { [weak self] in
            guard let self else { return }
            defer { self.frameGate.signal() }
            if !self.wantVideo {
                self.emitBgraForTiles(pixelBuffer: pixelBuffer, tCaptureNs: tNow)
                return
            }
            self.encodeHevc(pixelBuffer: pixelBuffer, srcW: srcW, srcH: srcH, tCaptureNs: tNow)
        }
    }

    private func computeScaledDims(srcW: Int, srcH: Int) -> (Int32, Int32) {
        // Cap long edge to 1280 inside the 50 MB ReplayKit extension budget for ultra-low RAM & latency.
        let maxEdge = 1280.0
        let longest = Double(max(srcW, srcH))
        let scale = longest > maxEdge ? (maxEdge / longest) : 1.0
        let w = max(160, (Int((Double(srcW) * scale).rounded()) + 8) & ~15)
        let h = max(160, (Int((Double(srcH) * scale).rounded()) + 8) & ~15)
        return (Int32(w), Int32(h))
    }

    private func ensureSession(width: Int32, height: Int32) -> VTCompressionSession? {
        if let s = vtSession, encWidth == width, encHeight == height {
            return s
        }
        if let old = vtSession {
            VTCompressionSessionInvalidate(old)
            vtSession = nil
        }
        var session: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: width,
            height: height,
            codecType: kCMVideoCodecType_HEVC,
            encoderSpecification: nil,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: nil,
            refcon: nil,
            compressionSessionOut: &session
        )
        guard status == noErr, let s = session else { return nil }
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: NSNumber(value: 60))
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: NSNumber(value: 300))
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: 12_000_000))
        VTCompressionSessionPrepareToEncodeFrames(s)
        vtSession = s
        encWidth = width
        encHeight = height
        forceNextKeyframe = true
        crandesk_ios_broadcast_update_display(UInt32(width), UInt32(height), 60)
        return s
    }

    private func encodeHevc(pixelBuffer: CVPixelBuffer, srcW: Int, srcH: Int, tCaptureNs: UInt64) {
        let (w, h) = computeScaledDims(srcW: srcW, srcH: srcH)
        guard let session = ensureSession(width: w, height: h) else { return }
        let pts = CMTime(value: frameCount, timescale: 60)
        frameCount += 1
        var props: CFDictionary? = nil
        if forceNextKeyframe {
            forceNextKeyframe = false
            props = [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary
        }
        VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: pts,
            duration: .invalid,
            frameProperties: props,
            infoFlagsOut: nil
        ) { status, _, sampleBuffer in
            guard status == noErr, let sb = sampleBuffer else { return }
            Self.forwardEncodedSample(sb, width: UInt32(w), height: UInt32(h), tCaptureNs: tCaptureNs)
        }
    }

    private static func forwardEncodedSample(
        _ sampleBuffer: CMSampleBuffer,
        width: UInt32,
        height: UInt32,
        tCaptureNs: UInt64
    ) {
        guard let dataBuf = CMSampleBufferGetDataBuffer(sampleBuffer) else { return }
        var isKey = true
        if let arr = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false)
            as? [[CFString: Any]], let first = arr.first
        {
            if let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool, notSync {
                isKey = false
            }
        }

        var annexB = Data()
        let startCode: [UInt8] = [0, 0, 0, 1]

        if isKey, let fmt = CMSampleBufferGetFormatDescription(sampleBuffer) {
            for idx in 0..<3 {
                var psPtr: UnsafePointer<UInt8>?
                var psLen: Int = 0
                let rc = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmt,
                    parameterSetIndex: idx,
                    parameterSetPointerOut: &psPtr,
                    parameterSetSizeOut: &psLen,
                    parameterSetCountOut: nil,
                    nalUnitHeaderLengthOut: nil
                )
                if rc == noErr, let p = psPtr, psLen > 0 {
                    annexB.append(contentsOf: startCode)
                    annexB.append(p, count: psLen)
                }
            }
        }

        var totalLen: Int = 0
        var rawPtr: UnsafeMutablePointer<Int8>?
        guard CMBlockBufferGetDataPointer(
            dataBuf, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &totalLen, dataPointerOut: &rawPtr
        ) == noErr, let ptr = rawPtr else { return }

        var offset = 0
        while offset + 4 <= totalLen {
            let b0 = UInt32(UInt8(bitPattern: ptr[offset]))
            let b1 = UInt32(UInt8(bitPattern: ptr[offset + 1]))
            let b2 = UInt32(UInt8(bitPattern: ptr[offset + 2]))
            let b3 = UInt32(UInt8(bitPattern: ptr[offset + 3]))
            let nalLen = Int((b0 << 24) | (b1 << 16) | (b2 << 8) | b3)
            offset += 4
            if nalLen <= 0 || offset + nalLen > totalLen { break }
            annexB.append(contentsOf: startCode)
            ptr.advanced(by: offset).withMemoryRebound(to: UInt8.self, capacity: nalLen) { u8 in
                annexB.append(u8, count: nalLen)
            }
            offset += nalLen
        }

        guard !annexB.isEmpty else { return }
        annexB.withUnsafeBytes { raw in
            if let base = raw.baseAddress?.assumingMemoryBound(to: UInt8.self) {
                crandesk_ios_broadcast_push_video(2, isKey, width, height, base, annexB.count, tCaptureNs)
            }
        }
    }

    private func emitBgraForTiles(pixelBuffer: CVPixelBuffer, tCaptureNs: UInt64) {
        CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }
        let w = CVPixelBufferGetWidth(pixelBuffer)
        let h = CVPixelBufferGetHeight(pixelBuffer)
        let fmt = CVPixelBufferGetPixelFormatType(pixelBuffer)
        if fmt == kCVPixelFormatType_32BGRA, let base = CVPixelBufferGetBaseAddress(pixelBuffer) {
            let stride = CVPixelBufferGetBytesPerRow(pixelBuffer)
            if tilesWidth != UInt32(w) || tilesHeight != UInt32(h) {
                tilesWidth = UInt32(w)
                tilesHeight = UInt32(h)
                crandesk_ios_broadcast_update_display(tilesWidth, tilesHeight, 60)
            }
            crandesk_ios_broadcast_push_rgba(
                UInt32(w), UInt32(h), stride,
                base.assumingMemoryBound(to: UInt8.self), stride * h, tCaptureNs
            )
            return
        }
        // Downsample 2x NV12 (`420f`/`420v`) to compact BGRA for CranOS bare-metal Tiles mode.
        guard CVPixelBufferGetPlaneCount(pixelBuffer) >= 2,
              let yBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 0)?.assumingMemoryBound(to: UInt8.self),
              let uvBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 1)?.assumingMemoryBound(to: UInt8.self)
        else { return }
        let yStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 0)
        let uvStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 1)
        let outW = max(2, (w / 2) & ~1)
        let outH = max(2, (h / 2) & ~1)
        var bgra = [UInt8](repeating: 255, count: outW * outH * 4)
        for oy in 0..<outH {
            let sy = oy * 2
            let yRow = sy * yStride
            let uvRow = oy * uvStride
            let dRow = oy * outW * 4
            for ox in 0..<outW {
                let sx = ox * 2
                let y = Int(yBase[yRow + sx])
                let cb = Int(uvBase[uvRow + sx]) - 128
                let cr = Int(uvBase[uvRow + sx + 1]) - 128
                let r = max(0, min(255, y + ((403 * cr) >> 8)))
                let g = max(0, min(255, y - ((48 * cb + 120 * cr) >> 8)))
                let b = max(0, min(255, y + ((475 * cb) >> 8)))
                let di = dRow + ox * 4
                bgra[di] = UInt8(b)
                bgra[di + 1] = UInt8(g)
                bgra[di + 2] = UInt8(r)
                bgra[di + 3] = 255
            }
        }
        if tilesWidth != UInt32(outW) || tilesHeight != UInt32(outH) {
            tilesWidth = UInt32(outW)
            tilesHeight = UInt32(outH)
            crandesk_ios_broadcast_update_display(tilesWidth, tilesHeight, 60)
        }
        bgra.withUnsafeBufferPointer { ptr in
            if let base = ptr.baseAddress {
                crandesk_ios_broadcast_push_rgba(
                    UInt32(outW), UInt32(outH), outW * 4, base, bgra.count, tCaptureNs
                )
            }
        }
    }
}
