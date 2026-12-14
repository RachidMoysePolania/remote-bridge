import Foundation

#if canImport(UIKit) && canImport(ReplayKit) && canImport(CoreImage) && canImport(CoreMedia)
import CoreImage
import CoreMedia
import ReplayKit
import UIKit

/// Streams live iOS screen frames via ReplayKit (with UIWindow snapshot fallback when ReplayKit is unavailable).
final class IOSScreenStreamer: @unchecked Sendable {
    private let ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let lock = NSLock()
    private var lastFrameTime: CFAbsoluteTime = 0
    private var running: Bool = false
    private var fallbackTask: Task<Void, Never>? = nil
    private var onFrame: (@Sendable (UInt32, UInt32, Data) -> Void)? = nil

    func start(
        onFrame: @escaping @Sendable (UInt32, UInt32, Data) -> Void,
        onResult: @escaping @Sendable (Bool, String) -> Void
    ) {
        stop()
        lock.withLock {
            self.onFrame = onFrame
            self.running = true
        }

        let recorder = RPScreenRecorder.shared()
        if recorder.isAvailable {
            recorder.startCapture(
                handler: { [weak self] sampleBuffer, sampleType, error in
                    guard let self, error == nil, sampleType == .video else { return }
                    self.processSampleBuffer(sampleBuffer)
                },
                completionHandler: { [weak self] error in
                    if let error {
                        self?.startWindowSnapshotFallback()
                        onResult(true, "ReplayKit unavailable (\(error.localizedDescription)); using in-app screen stream")
                    } else {
                        onResult(true, "iPhone screen sharing active (ReplayKit)")
                    }
                }
            )
        } else {
            startWindowSnapshotFallback()
            onResult(true, "iPhone screen sharing active (in-app capture)")
        }
    }

    func stop() {
        lock.withLock {
            running = false
            onFrame = nil
            fallbackTask?.cancel()
            fallbackTask = nil
        }

        let recorder = RPScreenRecorder.shared()
        if recorder.isRecording {
            recorder.stopCapture { _ in }
        }
    }

    private func processSampleBuffer(_ sampleBuffer: CMSampleBuffer) {
        let now = CFAbsoluteTimeGetCurrent()
        let callback: (@Sendable (UInt32, UInt32, Data) -> Void)? = lock.withLock {
            if !running || (now - lastFrameTime) < 0.065 {
                return nil
            }
            lastFrameTime = now
            return onFrame
        }
        guard let callback, let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let rawW = CVPixelBufferGetWidth(pixelBuffer)
        let rawH = CVPixelBufferGetHeight(pixelBuffer)
        guard rawW > 0, rawH > 0 else { return }

        let maxDim: CGFloat = 960.0
        let scale = min(1.0, maxDim / CGFloat(max(rawW, rawH)))
        var ciImg = CIImage(cvPixelBuffer: pixelBuffer)
        if scale < 0.99 {
            ciImg = ciImg.transformed(by: CGAffineTransform(scaleX: scale, y: scale))
        }
        let extent = ciImg.extent
        guard let cgImg = ciContext.createCGImage(ciImg, from: extent) else { return }
        let uiImg = UIImage(cgImage: cgImg)
        guard let jpeg = uiImg.jpegData(compressionQuality: 0.65) else { return }

        let outW = UInt32(max(1, Int(extent.width)))
        let outH = UInt32(max(1, Int(extent.height)))
        callback(outW, outH, jpeg)
    }

    private func startWindowSnapshotFallback() {
        let task = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { break }
                let (isRunning, callback) = self.snapshotState()
                if !isRunning { break }

                if let callback, let snap = await Self.captureKeyWindowJpeg() {
                    callback(snap.0, snap.1, snap.2)
                }
                try? await Task.sleep(nanoseconds: 100_000_000)
            }
        }
        lock.withLock {
            fallbackTask = task
        }
    }

    private func snapshotState() -> (Bool, (@Sendable (UInt32, UInt32, Data) -> Void)?) {
        lock.withLock { (running, onFrame) }
    }

    @MainActor
    private static func captureKeyWindowJpeg() -> (UInt32, UInt32, Data)? {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        guard let window = scenes.flatMap({ $0.windows }).first(where: { $0.isKeyWindow })
            ?? scenes.first?.windows.first else {
            return nil
        }
        let bounds = window.bounds
        guard bounds.width > 1, bounds.height > 1 else { return nil }
        let scale = min(1.0, 720.0 / max(bounds.width, bounds.height))
        let format = UIGraphicsImageRendererFormat()
        format.scale = scale
        let renderer = UIGraphicsImageRenderer(bounds: bounds, format: format)
        let img = renderer.image { _ in
            window.drawHierarchy(in: bounds, afterScreenUpdates: false)
        }
        guard let jpeg = img.jpegData(compressionQuality: 0.65) else { return nil }
        let w = UInt32(max(1, Int(bounds.width * scale)))
        let h = UInt32(max(1, Int(bounds.height * scale)))
        return (w, h, jpeg)
    }
}
#else
final class IOSScreenStreamer: @unchecked Sendable {
    func start(
        onFrame: @escaping @Sendable (UInt32, UInt32, Data) -> Void,
        onResult: @escaping @Sendable (Bool, String) -> Void
    ) {
        onResult(false, "iOS ReplayKit capture requires an iOS device")
    }
    func stop() {}
}
#endif
