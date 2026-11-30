// A stored video fed to AVFoundation, against the HTTP stub answering as the asset route does: the loader's rules
// with a scripted ask (its content information, its GETs, a cancel, a renewal, a daemon without ranges), then
// AVFoundation itself through the loader (the committed fixture's duration and first frame), and the first frame of a
// 64 MiB member read in under 1 MiB.

import AVFoundation
import CoreGraphics
import Foundation
import Synchronization
import Testing

@testable import RosettaClient

/// One loading request, as a test asks it: what it was told and handed, and how it ended.
final class ScriptedAsk: MemberLoadingRequest, @unchecked Sendable {
  struct Told: Equatable {
    var contentType: String
    var length: Int64
  }
  private struct State {
    var told: Told?
    var data = Data()
    var finished = false
    var failure: (any Error)?
  }
  let wantsInformation: Bool
  let wantsData: (offset: Int64, length: Int64, toEnd: Bool)?
  /// Called with each piece handed over, on the loader's task.
  var onData: (@Sendable (ScriptedAsk) -> Void)?
  private let state = Mutex(State())

  init(information: Bool = false, data: (offset: Int64, length: Int64, toEnd: Bool)?) {
    wantsInformation = information
    wantsData = data
  }

  var told: Told? { state.withLock { $0.told } }
  var data: Data { state.withLock { $0.data } }
  var finished: Bool { state.withLock { $0.finished } }
  var failure: (any Error)? { state.withLock { $0.failure } }

  func inform(contentType: String, length: Int64) {
    state.withLock { $0.told = Told(contentType: contentType, length: length) }
  }

  func respond(with data: Data) {
    state.withLock { $0.data.append(data) }
    onData?(self)
  }

  func finish() { state.withLock { $0.finished = true } }
  func fail(_ error: any Error) { state.withLock { $0.failure = error } }
}

extension ClientTests {
  @Suite("A stored video is fed to AVFoundation by range", .serialized, .timeLimit(.minutes(1)))
  struct MediaLoader {
    private static let base = "http://127.0.0.1:4640"
    private static let digest = String(repeating: "2", count: 64)
    private static let name = "/api/assets/\(digest).mp4"
    private static let video = AssetRef(url: name, digest: digest, mediaType: "video/mp4", byteLen: 1000)
    private static let member = Data((0..<1000).map { UInt8($0 % 251) })

    private func client(_ credential: RosettaCredential? = .grant("g1")) -> RosettaClient {
      RosettaClient(
        baseURL: URL(string: Self.base)!, session: StubHTTP.session(), credential: credential,
        sockets: ScriptedSockets())
    }

    private func serve(_ member: Data) {
      StubHTTP.answer = { request in StubHTTP.ranged(member, request) }
    }

    /// Every GET's `Range`, in order.
    private var ranges: [String] {
      StubHTTP.requests.withLock { $0.map { $0.value(forHTTPHeaderField: "range") ?? "none" } }
    }

    /// Ask `ask` of `member`'s loader and wait until it is answered. The member is held for the whole ask: a
    /// member let go closes its loader.
    private func read(_ ask: ScriptedAsk, of member: PlayableMember) async {
      await member.loader.begin(ask)?.value
    }

    @Test("the content information is the member's type and length, and the asked bytes follow it")
    func information() async throws {
      serve(Self.member)
      let reader = client()
      let member = try reader.playableMember(Self.video)
      let ask = ScriptedAsk(information: true, data: (0, 2, false))
      await read(ask, of: member)
      #expect(ask.told == ScriptedAsk.Told(contentType: "public.mpeg-4", length: 1000))
      #expect(ask.data == Self.member.subdata(in: 0..<2) && ask.finished)
      #expect(ranges == ["bytes=0-1"])
      #expect(StubHTTP.requests.withLock { $0.last }?.value(forHTTPHeaderField: "authorization") == "Rosetta-Grant g1")
      #expect(member.bytesRead == 2)
      #expect(member.asset.url.absoluteString == "rosetta-member://\(Self.digest).mp4")

      var movie = Self.video
      movie.mediaType = "video/quicktime"
      let alone = ScriptedAsk(information: true, data: nil)
      await read(alone, of: try reader.playableMember(movie))
      #expect(alone.told == ScriptedAsk.Told(contentType: "com.apple.quicktime-movie", length: 1000))
      #expect(alone.finished && alone.data.isEmpty)
      #expect(ranges.last == "bytes=0-1")
    }

    @Test("an ask is read as sequential ranged GETs: the first small, each next twice as large, none over 1 MiB")
    func chunks() async throws {
      let member = Data((0..<(3 << 20) + 5).map { UInt8($0 % 241) })
      serve(member)
      let ask = ScriptedAsk(data: (0, 0, true))
      await read(ask, of: try client().playableMember(Self.video))
      #expect(ask.finished && ask.failure == nil)
      let whole = ask.data == member
      #expect(whole, "\(ask.data.count) of \(member.count) bytes")
      var next: Int64 = 0
      var size = MemberLoader.firstChunkBytes
      for range in ranges {
        let last = min(next + size - 1, Int64(member.count) - 1)
        #expect(range == "bytes=\(next)-\(next + size - 1)" || range == "bytes=\(next)-\(last)", "\(ranges)")
        next = last + 1
        size = min(size * 2, Int64(RosettaClient.mediaChunkBytes))
      }
      #expect(next == Int64(member.count), "\(ranges)")
      #expect(ranges.first == "bytes=0-65535")
    }

    @Test("an ask of a known length asks no byte past it, and one in the middle starts where it is asked")
    func knownLength() async throws {
      let member = Data((0..<(2 << 20)).map { UInt8($0 % 239) })
      serve(member)
      let ask = ScriptedAsk(data: (100_000, 200_000, false))
      await read(ask, of: try client().playableMember(Self.video))
      let asked = ask.data == member.subdata(in: 100_000..<300_000)
      #expect(asked && ask.finished, "\(ask.data.count) bytes")
      #expect(ranges == ["bytes=100000-165535", "bytes=165536-296607", "bytes=296608-299999"])
    }

    @Test("a cancelled ask asks for nothing more and is answered no more")
    func cancelled() async throws {
      let member = Data(count: 4 << 20)
      serve(member)
      let playable = try client().playableMember(Self.video)
      let loader = playable.loader
      let ask = ScriptedAsk(data: (0, Int64(member.count), false))
      ask.onData = { ask in loader.withdraw(ObjectIdentifier(ask)) }
      await read(ask, of: playable)
      #expect(ranges == ["bytes=0-65535"])
      #expect(!ask.finished && ask.failure == nil)
      #expect(ask.data.count == MemberLoader.pieceBytes)
    }

    @Test("an expired grant is renewed once for its GET, and the GET is asked again with the fresh grant")
    func renewed() async throws {
      StubHTTP.answer = { request in
        request.value(forHTTPHeaderField: "authorization") == "Rosetta-Grant g1"
          ? StubHTTP.json(401, .object([:]), headers: ["x-rosetta-auth": "expired"])
          : StubHTTP.ranged(MediaLoader.member, request)
      }
      let reader = client()
      let renewals = Mutex(0)
      let ask = ScriptedAsk(data: (0, 10, false))
      let member = try reader.playableMember(Self.video) {
        renewals.withLock { $0 += 1 }
        reader.setCredential(.grant("g2"))
        return true
      }
      await read(ask, of: member)
      #expect(renewals.withLock { $0 } == 1)
      #expect(ask.data == Self.member.subdata(in: 0..<10) && ask.finished)
      let grants = StubHTTP.requests.withLock { $0.map { $0.value(forHTTPHeaderField: "authorization") } }
      #expect(grants == ["Rosetta-Grant g1", "Rosetta-Grant g2"])
    }

    @Test("a grant that expires again, or a renewal that fails, fails the ask with the refusal")
    func renewalFails() async throws {
      StubHTTP.answer = { _ in StubHTTP.json(401, .object([:]), headers: ["x-rosetta-auth": "expired"]) }
      let reader = client()
      let renewals = Mutex(0)
      let again = ScriptedAsk(data: (0, 10, false))
      let renewing = try reader.playableMember(Self.video) {
        renewals.withLock { $0 += 1 }
        return true
      }
      await read(again, of: renewing)
      #expect(renewals.withLock { $0 } == 1)
      #expect(StubHTTP.requests.withLock { $0.count } == 2)
      let refusal = again.failure as? RosettaError
      guard let refusal, case .unauthorized(.some(.expired), _) = refusal else {
        Issue.record("not the expired refusal: \(String(describing: again.failure))")
        return
      }
      #expect(renewing.loader.failure == refusal)

      let refused = ScriptedAsk(data: (0, 10, false))
      await read(refused, of: try reader.playableMember(Self.video) { false })
      #expect(StubHTTP.requests.withLock { $0.count } == 3, "no second ask after a failed renewal")
      guard case .unauthorized(.some(.expired), _)? = refused.failure as? RosettaError else {
        Issue.record("not the expired refusal: \(String(describing: refused.failure))")
        return
      }
    }

    @Test("a 200 to a ranged ask fails it: the daemon does not serve byte ranges")
    func wholeAnswer() async throws {
      StubHTTP.answer = { _ in StubHTTP.bytes(MediaLoader.member, contentType: "video/mp4") }
      let member = try client().playableMember(Self.video)
      let ask = ScriptedAsk(information: true, data: (0, 2, false))
      await read(ask, of: member)
      let expected = RosettaError.request(status: 200, code: nil, message: "\(Self.name) does not serve byte ranges")
      #expect(ask.failure as? RosettaError == expected)
      #expect(ask.told == nil && ask.data.isEmpty)
      #expect(member.loader.failure == expected)
    }

    @Test("a member that is not a video, or on another origin, is refused before any request")
    func refusals() async {
      let reader = client()
      var picture = Self.video
      picture.mediaType = "image/png"
      #expect(throws: RosettaError.request(status: 0, code: .badRequest, message: "the stored member is not a video")) {
        _ = try reader.playableMember(picture)
      }
      await #expect(throws: RosettaError.request(status: 0, code: .badRequest, message: "the stored member is not a video")) {
        _ = try await reader.firstFrame(picture, maximumSize: CGSize(width: 64, height: 64))
      }
      var foreign = Self.video
      foreign.url = "http://127.0.0.1:4641" + Self.name
      #expect(
        throws: RosettaError.request(status: 0, code: .badRequest, message: "the stored video has an unsupported address")
      ) {
        _ = try reader.playableMember(foreign)
      }
      #expect(StubHTTP.requests.withLock { $0.isEmpty })
    }

    @Test("a cancelled member fails the ask in flight and refuses every later one")
    func closedMember() async throws {
      StubHTTP.answer = { _ in
        var never = StubHTTP.bytes(Data(), contentType: "video/mp4")
        never.stalls = true
        return never
      }
      let member = try client().playableMember(Self.video)
      let ask = ScriptedAsk(data: (0, 10, false))
      let reading = member.loader.begin(ask)
      let clock = ContinuousClock()
      let deadline = clock.now + .seconds(5)
      while StubHTTP.requests.withLock({ $0.isEmpty }), clock.now < deadline {
        try await Task.sleep(for: .milliseconds(5))
      }
      member.cancel()
      await reading?.value
      #expect(ask.failure != nil && !ask.finished)
      #expect(member.loader.begin(ScriptedAsk(data: (0, 2, false))) == nil)
    }

    // MARK: AVFoundation through the loader

    private static func fixture() throws -> AssetRef {
      let length = try FixtureVideo.bytes().count
      return AssetRef(url: name, digest: digest, mediaType: "video/mp4", byteLen: Int64(length))
    }

    @Test("AVFoundation reads the fixture through the loader: its duration and its picture's size are the fixture's")
    func playsTheFixture() async throws {
      let fixture = try FixtureVideo.bytes()
      serve(fixture)
      let member = try client().playableMember(try Self.fixture())
      let duration = try await member.asset.load(.duration)
      #expect(duration.seconds == FixtureVideo.duration.seconds, "\(duration.seconds)")
      let track = try #require(try await member.asset.loadTracks(withMediaType: .video).first)
      #expect(try await track.load(.naturalSize) == CGSize(width: FixtureVideo.width, height: FixtureVideo.height))
      #expect(member.bytesRead <= Int64(fixture.count) * 2, "\(ranges)")
    }

    @Test("the first frame is drawn on the device, at the video's size, in the first frame's colour")
    func firstFrame() async throws {
      serve(try FixtureVideo.bytes())
      let image = try await client().firstFrame(try Self.fixture(), maximumSize: CGSize(width: 840, height: 840))
      #expect(image.width == FixtureVideo.width && image.height == FixtureVideo.height)
      let (red, green, blue) = try centre(image)
      let want = FixtureVideo.colour(0)
      for (got, wanted) in [(red, want.red), (green, want.green), (blue, want.blue)] {
        #expect(abs(Int(got) - Int(wanted)) <= 32, "\((red, green, blue)) for \(want)")
      }
    }

    @Test("a daemon that answers a ranged ask whole fails the first frame with the client's own refusal")
    func firstFrameOfAWholeAnswer() async throws {
      let fixture = try FixtureVideo.bytes()
      StubHTTP.answer = { _ in StubHTTP.bytes(fixture, contentType: "video/mp4") }
      await #expect(
        throws: RosettaError.request(status: 200, code: nil, message: "\(Self.name) does not serve byte ranges")
      ) {
        _ = try await client().firstFrame(try Self.fixture(), maximumSize: CGSize(width: 64, height: 64))
      }
      #expect(ranges.first == "bytes=0-1")
    }

    @Test("an expired grant and no renewal fail the first frame with the client's expired refusal")
    func firstFrameExpired() async throws {
      StubHTTP.answer = { _ in StubHTTP.json(401, .object([:]), headers: ["x-rosetta-auth": "expired"]) }
      do {
        _ = try await client().firstFrame(try Self.fixture(), maximumSize: CGSize(width: 64, height: 64))
        Issue.record("an image came back from an expired grant")
      } catch {
        guard case .unauthorized(.some(.expired), _)? = error as? RosettaError else {
          Issue.record("not the client's expired refusal: \(error)")
          return
        }
      }
      #expect(StubHTTP.requests.withLock { $0.count } >= 1)
    }

    @Test("a 64 MiB video's first frame reads under 1 MiB")
    func firstFrameOfALargeMember() async throws {
      let total = 64 << 20
      let member = try FixtureVideo.padded(to: total)
      serve(member)
      var large = try Self.fixture()
      large.byteLen = Int64(total)
      let reader = client()
      let image = try await reader.firstFrame(large, maximumSize: CGSize(width: 840, height: 840))
      #expect(image.width == FixtureVideo.width)
      let served = StubHTTP.served.withLock { $0 }
      #expect(served < 1 << 20, "\(served) bytes carried: \(ranges)")
      print("measure: the first frame of a \(total)-byte video carried \(served) bytes in \(ranges.count) GETs: \(ranges)")

      let playable = try reader.playableMember(large)
      let generator = AVAssetImageGenerator(asset: playable.asset)
      _ = try await generator.image(at: .zero)
      #expect(playable.bytesRead < 1 << 20, "\(playable.bytesRead) bytes read: \(ranges)")
      print("measure: an image generator over the same video read \(playable.bytesRead) bytes")
      playable.cancel()
    }

    /// The colour at the image's centre, as red, green and blue.
    private func centre(_ image: CGImage) throws -> (UInt8, UInt8, UInt8) {
      var pixel = [UInt8](repeating: 0, count: 4)
      let drawn = pixel.withUnsafeMutableBytes { bytes -> Bool in
        guard
          let context = CGContext(
            data: bytes.baseAddress, width: 1, height: 1, bitsPerComponent: 8, bytesPerRow: 4,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else { return false }
        let x = CGFloat(image.width / 2)
        let y = CGFloat(image.height / 2)
        context.draw(image, in: CGRect(x: -x, y: -y, width: CGFloat(image.width), height: CGFloat(image.height)))
        return true
      }
      guard drawn else { throw FixtureError("no context to read a pixel") }
      return (pixel[0], pixel[1], pixel[2])
    }
  }
}
