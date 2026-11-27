// The committed synthetic video the member tests play (`Fixtures/frames.mp4`): ten frames of 16×16 pixels at ten a
// second, each one colour, encoded as H.264 by AVFoundation's own writer with its index (`moov`) before its samples,
// as a video made to be read over a network is. It is made once, on a Mac, and committed; this writes it again:
//
//     ROSETTA_WRITE_FIXTURES=1 swift test --filter FixtureVideo

import AVFoundation
import CoreGraphics
import CoreVideo
import Foundation
import Testing

enum FixtureVideo {
  static let width = 16
  static let height = 16
  static let frames = 10
  static let perSecond: Int32 = 10
  static var duration: CMTime { CMTime(value: CMTimeValue(frames), timescale: perSecond) }

  /// The fixture, read where it is committed: this file is clients/swift/Tests/RosettaClientTests/FixtureVideo.swift.
  static let url: URL = {
    var folder = URL(fileURLWithPath: #filePath)
    folder.deleteLastPathComponent()
    return folder.appendingPathComponent("Fixtures/frames.mp4")
  }()

  /// The committed bytes. A test that needs them fails alone when they do not read.
  static func bytes() throws -> Data {
    do {
      return try Data(contentsOf: url)
    } catch {
      throw FixtureError("the fixture video at \(url.path) does not read: \(error)")
    }
  }

  /// Frame `index`'s one colour, as red, green and blue.
  static func colour(_ index: Int) -> (red: UInt8, green: UInt8, blue: UInt8) {
    let palette: [(UInt8, UInt8, UInt8)] = [
      (200, 40, 40), (40, 200, 40), (40, 40, 200), (200, 200, 40), (40, 200, 200),
      (200, 40, 200), (230, 230, 230), (120, 120, 120), (230, 120, 40), (40, 120, 230),
    ]
    let (red, green, blue) = palette[index % palette.count]
    return (red, green, blue)
  }

  /// The fixture grown to `total` bytes by one top-level `free` box after it: the same video to every reader, with
  /// bytes behind it that nothing needs to draw its first frame.
  static func padded(to total: Int) throws -> Data {
    var member = try bytes()
    let box = total - member.count
    precondition(box >= 8 && box <= Int(UInt32.max), "a free box of \(box) bytes")
    withUnsafeBytes(of: UInt32(box).bigEndian) { member.append(contentsOf: $0) }
    member.append(contentsOf: Array("free".utf8))
    member.append(Data(count: box - 8))
    return member
  }

  /// Write the video to `destination`, through a fresh file of the system's temporary folder, removed after.
  static func write(to destination: URL) async throws {
    let scratch = FileManager.default.temporaryDirectory.appendingPathComponent("frames-\(UUID().uuidString).mp4")
    defer { try? FileManager.default.removeItem(at: scratch) }
    let writer = try AVAssetWriter(outputURL: scratch, fileType: .mp4)
    writer.shouldOptimizeForNetworkUse = true
    let input = AVAssetWriterInput(
      mediaType: .video,
      outputSettings: [AVVideoCodecKey: AVVideoCodecType.h264, AVVideoWidthKey: width, AVVideoHeightKey: height])
    input.expectsMediaDataInRealTime = false
    let adaptor = AVAssetWriterInputPixelBufferAdaptor(
      assetWriterInput: input,
      sourcePixelBufferAttributes: [
        kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
        kCVPixelBufferWidthKey as String: width, kCVPixelBufferHeightKey as String: height,
      ])
    writer.add(input)
    guard writer.startWriting() else { throw writer.error ?? FixtureError("the writer did not start") }
    writer.startSession(atSourceTime: .zero)
    for index in 0..<frames {
      while !input.isReadyForMoreMediaData { try await Task.sleep(for: .milliseconds(5)) }
      let at = CMTime(value: CMTimeValue(index), timescale: perSecond)
      let frame = try pixelBuffer(colour(index))
      guard adaptor.append(frame, withPresentationTime: at) else {
        throw writer.error ?? FixtureError("frame \(index) was not taken")
      }
    }
    input.markAsFinished()
    writer.endSession(atSourceTime: duration)
    await writer.finishWriting()
    guard writer.status == .completed else { throw writer.error ?? FixtureError("the writer did not finish") }
    try FileManager.default.createDirectory(
      at: destination.deletingLastPathComponent(), withIntermediateDirectories: true)
    try Data(contentsOf: scratch).write(to: destination, options: .atomic)
  }

  private static func pixelBuffer(_ colour: (red: UInt8, green: UInt8, blue: UInt8)) throws -> CVPixelBuffer {
    var made: CVPixelBuffer?
    let attributes = [kCVPixelBufferIOSurfacePropertiesKey as String: [String: Any]()] as CFDictionary
    let status = CVPixelBufferCreate(nil, width, height, kCVPixelFormatType_32BGRA, attributes, &made)
    guard status == kCVReturnSuccess, let buffer = made else { throw FixtureError("no pixel buffer (\(status))") }
    CVPixelBufferLockBaseAddress(buffer, [])
    defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
    guard let base = CVPixelBufferGetBaseAddress(buffer) else { throw FixtureError("no pixel memory") }
    let row = CVPixelBufferGetBytesPerRow(buffer)
    let pixels = base.assumingMemoryBound(to: UInt8.self)
    for y in 0..<height {
      for x in 0..<width {
        let at = y * row + x * 4
        pixels[at] = colour.blue
        pixels[at + 1] = colour.green
        pixels[at + 2] = colour.red
        pixels[at + 3] = 255
      }
    }
    return buffer
  }
}

struct FixtureError: Error, CustomStringConvertible {
  let description: String
  init(_ description: String) { self.description = description }
}

@Suite("The fixture video")
struct FixtureVideoTests {
  @Test(
    "is written again only when asked",
    .enabled(if: ProcessInfo.processInfo.environment["ROSETTA_WRITE_FIXTURES"] == "1"))
  func write() async throws {
    try await FixtureVideo.write(to: FixtureVideo.url)
  }

  @Test("is committed, a few KiB, an MPEG-4 file with its index before its samples")
  func committed() throws {
    let bytes = try FixtureVideo.bytes()
    #expect(bytes.count < 16 * 1024, "\(bytes.count) bytes")
    #expect(String(decoding: bytes[4..<8], as: UTF8.self) == "ftyp")
    let boxes = topLevelBoxes(bytes)
    let moov = try #require(boxes.firstIndex(of: "moov"), "\(boxes)")
    let mdat = try #require(boxes.firstIndex(of: "mdat"), "\(boxes)")
    #expect(moov < mdat, "\(boxes)")
    #expect(topLevelBoxes(try FixtureVideo.padded(to: 1 << 20)) == boxes + ["free"])
  }

  /// The names of the file's top-level boxes, in order. A size of 1 is followed by a 64-bit size; 0 runs to the end.
  private func topLevelBoxes(_ bytes: Data) -> [String] {
    func number(_ range: Range<Int>) -> Int { bytes[range].reduce(0) { $0 << 8 | Int($1) } }
    var names: [String] = []
    var at = 0
    while at + 8 <= bytes.count {
      names.append(String(decoding: bytes[at + 4..<at + 8], as: UTF8.self))
      var size = number(at..<at + 4)
      if size == 1, at + 16 <= bytes.count { size = number(at + 8..<at + 16) }
      if size == 0 { size = bytes.count - at }
      guard size >= 8 else { break }
      at += size
    }
    return names
  }
}
