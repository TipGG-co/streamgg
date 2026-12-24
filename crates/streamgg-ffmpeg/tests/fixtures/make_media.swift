// Makes the test media of the media source, with the system's own encoders: nothing is
// downloaded and no FFmpeg encoder is needed (the LGPL build has none).
//
//   swift make_media.swift movie <out.mp4> <seconds>
//     640x360, 30 fps H.264 and 48 kHz stereo AAC. Second n of the picture is one flat colour:
//     red, green, blue, red, ... The sound is a 1 kHz tone at half of full scale during every
//     green second and silence otherwise, so the tone starts with the picture's change to green.
//   swift make_media.swift gif <out.gif>
//     An animated GIF of four 64x64 frames of 100 ms: red, green, blue, white.

import AVFoundation
import CoreVideo
import Foundation
import ImageIO
import UniformTypeIdentifiers

let width = 640, height = 360, fps: Int32 = 30, rate = 48_000.0

func fail(_ message: String) -> Never {
    FileHandle.standardError.write((message + "\n").data(using: .utf8)!)
    exit(1)
}

/// BGRA of the colour of second `second`.
func color(second: Int) -> (UInt8, UInt8, UInt8) {
    switch second % 3 {
    case 0: return (0, 0, 255)
    case 1: return (0, 255, 0)
    default: return (255, 0, 0)
    }
}

func movie(_ path: String, seconds: Int) {
    let url = URL(fileURLWithPath: path)
    try? FileManager.default.removeItem(at: url)
    guard let writer = try? AVAssetWriter(outputURL: url, fileType: .mp4) else {
        fail("no writer for \(path)")
    }
    let video = AVAssetWriterInput(mediaType: .video, outputSettings: [
        AVVideoCodecKey: AVVideoCodecType.h264,
        AVVideoWidthKey: width,
        AVVideoHeightKey: height,
    ])
    video.expectsMediaDataInRealTime = false
    let adaptor = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: video, sourcePixelBufferAttributes: [
        kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
        kCVPixelBufferWidthKey as String: width,
        kCVPixelBufferHeightKey as String: height,
    ])
    let audio = AVAssetWriterInput(mediaType: .audio, outputSettings: [
        AVFormatIDKey: kAudioFormatMPEG4AAC,
        AVSampleRateKey: rate,
        AVNumberOfChannelsKey: 2,
        AVEncoderBitRateKey: 128_000,
    ])
    audio.expectsMediaDataInRealTime = false
    writer.add(video)
    writer.add(audio)
    guard writer.startWriting() else { fail("startWriting: \(String(describing: writer.error))") }
    writer.startSession(atSourceTime: .zero)

    // One video frame.
    func appendVideo(_ frame: Int) {
        var buffer: CVPixelBuffer?
        CVPixelBufferPoolCreatePixelBuffer(nil, adaptor.pixelBufferPool!, &buffer)
        guard let buffer else { fail("no pixel buffer") }
        CVPixelBufferLockBaseAddress(buffer, [])
        let base = CVPixelBufferGetBaseAddress(buffer)!.assumingMemoryBound(to: UInt8.self)
        let stride = CVPixelBufferGetBytesPerRow(buffer)
        let (b, g, r) = color(second: frame / Int(fps))
        for y in 0..<height {
            for x in 0..<width {
                let pixel = base + y * stride + x * 4
                pixel[0] = b; pixel[1] = g; pixel[2] = r; pixel[3] = 255
            }
        }
        CVPixelBufferUnlockBaseAddress(buffer, [])
        let time = CMTime(value: CMTimeValue(frame), timescale: fps)
        if !adaptor.append(buffer, withPresentationTime: time) {
            fail("video append: \(String(describing: writer.error))")
        }
    }

    // Audio: interleaved Float32 stereo in chunks of 1024 frames.
    var format = AudioStreamBasicDescription(
        mSampleRate: rate, mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 8, mFramesPerPacket: 1, mBytesPerFrame: 8, mChannelsPerFrame: 2,
        mBitsPerChannel: 32, mReserved: 0)
    var description: CMAudioFormatDescription?
    CMAudioFormatDescriptionCreate(
        allocator: nil, asbd: &format, layoutSize: 0, layout: nil, magicCookieSize: 0,
        magicCookie: nil, extensions: nil, formatDescriptionOut: &description)
    let total = Int(rate) * seconds
    // One chunk of audio from frame `start`; returns the frames it took.
    func appendAudio(_ start: Int) -> Int {
        let frames = min(1024, total - start)
        var samples = [Float](repeating: 0, count: frames * 2)
        for i in 0..<frames {
            let n = start + i
            let second = n / Int(rate)
            if second % 3 == 1 {
                let value = Float(0.5 * sin(2 * Double.pi * 1000 * Double(n) / rate))
                samples[2 * i] = value
                samples[2 * i + 1] = value
            }
        }
        var block: CMBlockBuffer?
        let bytes = frames * 8
        CMBlockBufferCreateWithMemoryBlock(
            allocator: nil, memoryBlock: nil, blockLength: bytes, blockAllocator: nil,
            customBlockSource: nil, offsetToData: 0, dataLength: bytes, flags: 0,
            blockBufferOut: &block)
        samples.withUnsafeBytes { raw in
            _ = CMBlockBufferReplaceDataBytes(
                with: raw.baseAddress!, blockBuffer: block!, offsetIntoDestination: 0,
                dataLength: bytes)
        }
        var sample: CMSampleBuffer?
        CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            allocator: nil, dataBuffer: block!, formatDescription: description!,
            sampleCount: frames, presentationTimeStamp: CMTime(value: CMTimeValue(start), timescale: Int32(rate)),
            packetDescriptions: nil, sampleBufferOut: &sample)
        if !audio.append(sample!) { fail("audio append: \(String(describing: writer.error))") }
        return frames
    }

    // Roughly in the order of time. The writer interleaves the two and may hold one input back
    // until the other is further along, so whichever is ready is fed.
    let videoFrames = Int(fps) * seconds
    var frame = 0, start = 0
    while frame < videoFrames || start < total {
        let videoLeft = frame < videoFrames, audioLeft = start < total
        let videoFirst = !audioLeft || Double(frame) / Double(fps) <= Double(start) / rate
        let videoReady = videoLeft && video.isReadyForMoreMediaData
        let audioReady = audioLeft && audio.isReadyForMoreMediaData
        if videoReady && (videoFirst || !audioReady) {
            appendVideo(frame)
            frame += 1
            if frame == videoFrames { video.markAsFinished() }
        } else if audioReady {
            start += appendAudio(start)
            if start >= total { audio.markAsFinished() }
        } else {
            usleep(1000)
        }
    }

    let done = DispatchSemaphore(value: 0)
    writer.finishWriting { done.signal() }
    done.wait()
    if writer.status != .completed { fail("finishWriting: \(String(describing: writer.error))") }
}

func gif(_ path: String) {
    let url = URL(fileURLWithPath: path) as CFURL
    guard let destination = CGImageDestinationCreateWithURL(url, UTType.gif.identifier as CFString, 4, nil) else {
        fail("no GIF destination")
    }
    CGImageDestinationSetProperties(destination, [
        kCGImagePropertyGIFDictionary: [kCGImagePropertyGIFLoopCount: 0],
    ] as CFDictionary)
    let side = 64
    let colors: [(UInt8, UInt8, UInt8)] = [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255)]
    for (r, g, b) in colors {
        var pixels = [UInt8](repeating: 255, count: side * side * 4)
        for i in 0..<(side * side) {
            pixels[4 * i] = r; pixels[4 * i + 1] = g; pixels[4 * i + 2] = b
        }
        let context = CGContext(
            data: &pixels, width: side, height: side, bitsPerComponent: 8, bytesPerRow: side * 4,
            space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
        CGImageDestinationAddImage(destination, context.makeImage()!, [
            kCGImagePropertyGIFDictionary: [kCGImagePropertyGIFDelayTime: 0.1],
        ] as CFDictionary)
    }
    if !CGImageDestinationFinalize(destination) { fail("the GIF was not written") }
}

let arguments = CommandLine.arguments
switch arguments.count > 2 ? arguments[1] : "" {
case "movie": movie(arguments[2], seconds: arguments.count > 3 ? Int(arguments[3]) ?? 3 : 3)
case "gif": gif(arguments[2])
default: fail("usage: make_media.swift movie <out.mp4> [seconds] | gif <out.gif>")
}
