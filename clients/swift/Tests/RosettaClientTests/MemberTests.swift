// A stored member read by byte range, against an HTTP stub that answers as the asset route does: the route's own
// cases (`crates/server/tests/fixtures/ranges.json`), the bound, and the request rules on a ranged read.

import Foundation
import Testing

@testable import RosettaClient

extension ClientTests {
  @Suite("A stored member is read by range, as the asset route answers it", .serialized)
  struct Members {
    private static let base = "http://127.0.0.1:4640"
    private static let name = "/api/assets/\(String(repeating: "1", count: 64)).mp4"
    /// The route test's member: `member_len` bytes, byte i being i % 251.
    private static let member = Data((0..<1000).map { UInt8($0 % 251) })
    private static let video = AssetRef(
      url: name, digest: String(repeating: "1", count: 64), mediaType: "video/mp4", byteLen: 1000)

    private func client(_ credential: RosettaCredential? = .grant("g1")) -> RosettaClient {
      RosettaClient(
        baseURL: URL(string: Self.base)!, session: StubHTTP.session(), credential: credential,
        sockets: ScriptedSockets())
    }

    private func failure(_ ask: () async throws -> Void) async -> RosettaError? {
      do {
        try await ask()
        Issue.record("the request succeeded")
        return nil
      } catch let error as RosettaError {
        return error
      } catch {
        Issue.record("not the client's error: \(error)")
        return nil
      }
    }

    private func serve(_ member: Data = Members.member) {
      StubHTTP.answer = { request in StubHTTP.ranged(member, request) }
    }

    private static var cases: [JSONValue] { rangesFixture["cases"]?.arrayValue ?? [] }

    @Test("every Content-Range the route's cases name parses to their first and last byte, and the length")
    func contentRanges() throws {
      let total = try #require(rangesFixture["member_len"]?.intValue)
      var read = 0
      for item in Self.cases {
        guard let stated = item["content_range"]?.stringValue else { continue }
        let range = try #require(ContentRange(stated), "\(stated)")
        #expect(range.total == total, "\(stated)")
        if item["status"] == .int(416) {
          #expect(range.last == nil && range.first == 0, "\(stated)")
        } else {
          #expect(range.first == item["first"]?.intValue, "\(stated)")
          #expect(range.last == item["last"]?.intValue, "\(stated)")
        }
        read += 1
      }
      #expect(read == 5, "the cases with a Content-Range")
      #expect(ContentRange(" BYTES 0-1/1000 ") == ContentRange(first: 0, last: 1, total: 1000), "a unit is any case")
    }

    @Test("a value of another unit, an unknown length, a range outside its length or a malformed one reads nil")
    func notContentRanges() {
      for stated in [
        "items 0-1/1000", "bytes 5-2/1000", "bytes 0-1000/1000", "bytes 0-1/*", "bytes -1-2/1000", "bytes 0-1",
        "bytes=0-1/1000", "bytes 0 - 1/1000", "bytes +0-1/1000", "bytes */", "bytes 0-1/10x", "", "bytes",
      ] {
        #expect(ContentRange(stated) == nil, "\(stated)")
      }
    }

    @Test("the stub answers every one of the route's cases as the route does")
    func stubIsTheRoute() throws {
      for item in Self.cases {
        let header = try #require(item["range"]?.stringValue)
        var request = URLRequest(url: URL(string: Self.base + Self.name)!)
        request.setValue(header, forHTTPHeaderField: "range")
        let answer = StubHTTP.ranged(Self.member, request)
        #expect(answer.status == item["status"]?.intValue.map(Int.init), "\(header)")
        #expect(answer.headers["content-range"] == item["content_range"]?.stringValue, "\(header)")
        if let first = item["first"]?.intValue, let last = item["last"]?.intValue {
          #expect(answer.body == Self.member.subdata(in: Int(first)..<Int(last + 1)), "\(header)")
        }
      }
    }

    @Test("a range is asked as one bytes= range with the credential, and its slice comes back with the length")
    func slice() async throws {
      serve()
      let read = try await client().readMember(Self.video, range: 0..<2)
      #expect(
        read
          == MemberBytes(
            bytes: Self.member.subdata(in: 0..<2), offset: 0, total: 1000, contentType: "video/mp4",
            etag: "\"member\""))
      let asked = try #require(StubHTTP.requests.withLock { $0.last })
      #expect(asked.url?.absoluteString == Self.base + Self.name)
      #expect(asked.value(forHTTPHeaderField: "range") == "bytes=0-1")
      #expect(asked.value(forHTTPHeaderField: "authorization") == "Rosetta-Grant g1")
    }

    @Test("an end past the member is the daemon's to clamp: the slice is shorter than the ask, never refused")
    func clampedEnd() async throws {
      serve()
      let read = try await client().readMember(Self.video, range: 990..<5001)
      #expect(read.offset == 990 && read.total == 1000)
      #expect(read.bytes == Self.member.subdata(in: 990..<1000))
      #expect(StubHTTP.requests.withLock { $0.last }?.value(forHTTPHeaderField: "range") == "bytes=990-5000")
    }

    @Test("any member type is read by range")
    func anyType() async throws {
      serve()
      var text = Self.video
      text.mediaType = "text/plain; charset=utf-8"
      #expect(try await client().readMember(text, range: 10..<20).bytes == Self.member.subdata(in: 10..<20))
    }

    @Test("an ask wider than the bound, or one that holds no byte, is refused before any request")
    func refusedBeforeAsking() async {
      let reader = client()
      let wide = await failure { _ = try await reader.readMember(Self.video, range: 0..<(5 << 20)) }
      guard let wide, case .tooLarge(let byteLen, let limit, _) = wide else {
        Issue.record("not the bound: \(String(describing: wide))")
        return
      }
      #expect(byteLen == 5 << 20 && limit == RosettaClient.defaultRangeBytes)
      let named = await failure { _ = try await reader.readMember(Self.video, range: 0..<9, maxBytes: 8) }
      #expect(named?.code == nil && named?.message == "the member range is 9 bytes; the bound is 8")
      let empties: [Range<Int64>] = [5..<5, -1..<3]
      for empty in empties {
        let refused = await failure { _ = try await reader.readMember(Self.video, range: empty) }
        #expect(refused?.code == .badRequest, "\(empty)")
      }
      #expect(StubHTTP.requests.withLock { $0.isEmpty })
    }

    @Test("a 200 to a ranged ask is a daemon that does not serve ranges: refused")
    func wholeAnswer() async {
      StubHTTP.answer = { _ in StubHTTP.bytes(Members.member, contentType: "video/mp4") }
      let refused = await failure { _ = try await client().readMember(Self.video, range: 0..<2) }
      #expect(refused == .request(status: 200, code: nil, message: "\(Self.name) does not serve byte ranges"))
    }

    @Test("a range past the end is the daemon's 416, said with its code")
    func pastTheEnd() async {
      serve()
      let refused = await failure { _ = try await client().readMember(Self.video, range: 1000..<1002) }
      #expect(refused == .request(status: 416, code: .badRequest, message: "range not satisfiable"))
    }

    @Test("a 206 that is not the ask's range, or not as long as its range, is refused")
    func wrongSlice() async {
      let reader = client()
      for (stated, body) in [
        ("bytes 1-2/1000", Data([1, 2])), ("bytes 0-0/1000", Data([0])), ("bytes 0-9/1000", Data([0, 1, 2])),
      ] {
        StubHTTP.answer = { _ in
          StubHTTP.Answer(
            status: 206,
            headers: [
              "content-type": "video/mp4", "content-range": stated,
              Rosetta.protocolVersionHeader: String(Rosetta.protocolVersion),
            ], body: body)
        }
        let refused = await failure { _ = try await reader.readMember(Self.video, range: 0..<10) }
        #expect(refused?.code == nil && refused?.message.hasPrefix(Self.name) == true, "\(stated)")
      }
      StubHTTP.answer = { _ in
        StubHTTP.Answer(
          status: 206,
          headers: ["content-type": "video/mp4", Rosetta.protocolVersionHeader: String(Rosetta.protocolVersion)],
          body: Data([0, 1]))
      }
      let unstated = await failure { _ = try await reader.readMember(Self.video, range: 0..<2) }
      #expect(unstated?.message == "\(Self.name) answered no Content-Range to bytes=0-1")
    }

    @Test("the request rules hold on a ranged read: the protocol, a 401's reason, the origin")
    func requestRules() async {
      StubHTTP.answer = { request in
        var answer = StubHTTP.ranged(Members.member, request)
        answer.headers[Rosetta.protocolVersionHeader] = nil
        return answer
      }
      #expect(await failure { _ = try await client().readMember(Self.video, range: 0..<2) }?.code == .incompatibleProtocol)

      StubHTTP.answer = { _ in StubHTTP.json(401, .object([:]), headers: ["x-rosetta-auth": "expired"]) }
      #expect(
        await failure { _ = try await client().readMember(Self.video, range: 0..<2) }
          == .unauthorized(reason: .expired, message: "The daemon refused \(Self.name) (expired)."))

      let reader = client()
      var foreign = Self.video
      foreign.url = "http://127.0.0.1:4641" + Self.name
      #expect(
        await failure { _ = try await reader.readMember(foreign, range: 0..<2) }
          == .request(status: 0, code: .badRequest, message: "the stored member has an unsupported address"))
      #expect(StubHTTP.requests.withLock { $0.isEmpty })
    }

    @Test("what a ranged read takes and returns crosses tasks")
    func isolation() async throws {
      func sendable<T: Sendable>(_: T.Type) {}
      sendable(MemberBytes.self)
      sendable(ContentRange.self)
      sendable(PlayableMember.self)
      serve()
      let reader = client()
      let read: @Sendable () async throws -> MemberBytes = { try await reader.readMember(Self.video, range: 0..<4) }
      #expect(try await Task.detached(operation: read).value.bytes == Self.member.subdata(in: 0..<4))
    }
  }
}
