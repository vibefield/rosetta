// A session read by turns: the three reads against the HTTP stub (their paths, the grant, a rewritten session, and a
// daemon without the turn routes, with a grant and with the bearer), and the turns view of the session socket against
// a scripted socket and the golden's own frames.

import Foundation
import Testing

@testable import RosettaClient

extension ClientTests {
  @Suite("A session is read by turns, under the read rules", .serialized)
  struct TurnReads {
    private static let base = "http://127.0.0.1:4640"

    private func client(_ credential: RosettaCredential? = .grant("g1")) -> RosettaClient {
      RosettaClient(
        baseURL: URL(string: Self.base)!, session: StubHTTP.session(), credential: credential,
        sockets: ScriptedSockets())
    }

    private var asked: URLRequest? { StubHTTP.requests.withLock { $0.last } }

    @Test("a page of turns is asked at its encoded path and query, with the grant, and reads as the golden")
    func page() async throws {
      StubHTTP.answer = { _ in StubHTTP.json(200, golden("turn_page")) }
      let page = try await client().turns("s/1", limit: 20, before: 812, since: 700, watermark: "3.9.120")
      #expect(
        asked?.url?.absoluteString
          == Self.base + "/api/sessions/s%2F1/turns?limit=20&before=812&since=700&watermark=3.9.120")
      #expect(asked?.value(forHTTPHeaderField: "authorization") == "Rosetta-Grant g1")
      #expect(page.sessionId == "s1" && page.watermark == "3.9.120" && page.moreBefore && !page.withheld)
      let turn = try #require(page.turns.first)
      #expect(turn.key == "t-41" && turn.prompt?.timelineId == "t-41")
      #expect(turn.outcome == TurnOutcome(state: .finished, reason: nil, at: 1_764_100_000_000))

      _ = try await client().turns("s1")
      #expect(asked?.url?.absoluteString == Self.base + "/api/sessions/s1/turns")
    }

    @Test("the outline is asked at its path and reads every mark")
    func outline() async throws {
      StubHTTP.answer = { _ in StubHTTP.json(200, golden("turn_outline")) }
      let outline = try await client().turnOutline("s1")
      #expect(asked?.url?.absoluteString == Self.base + "/api/sessions/s1/turns/outline")
      #expect(outline.turns.map(\.key) == ["t-38", "t-41", "t-48"])
      #expect(outline.turns.map(\.state) == [.cutOff, .finished, .open])
      #expect(outline.turns.map(\.media) == [1, 0, 0])
      #expect(outline.turns.first?.preview == "Read the failing test")
      #expect(outline.watermark == "3.9.120" && !outline.withheld)
    }

    @Test("a turn's rows are asked by its encoded key, narrowed to a run, and read as a timeline page")
    func rows() async throws {
      StubHTTP.answer = { _ in StubHTTP.json(200, golden("timeline_page")) }
      let page = try await client().turnRows("s1", key: "t 41", first: 813, last: 845, limit: 200, cursor: "c1")
      #expect(
        asked?.url?.absoluteString
          == Self.base + "/api/sessions/s1/turns/t%2041/rows?first=813&last=845&limit=200&cursor=c1")
      #expect(page.entries.map(\.timelineId) == ["t1", "team-report-1"])
    }

    @Test("a watermark the session no longer has is cursorExpired; a missing session stays the daemon's 404")
    func refusals() async {
      StubHTTP.answer = { _ in
        StubHTTP.json(410, .object(["error": .object(["code": .string("cursor_expired"), "message": .string("moved")])]))
      }
      await #expect(throws: RosettaError.cursorExpired(message: "moved")) {
        _ = try await client().turns("s1", before: 812, watermark: "3.9.119")
      }
      StubHTTP.answer = { _ in
        StubHTTP.json(404, .object(["error": .object(["code": .string("not_found"), "message": .string("no such turn")])]))
      }
      await #expect(throws: RosettaError.request(status: 404, code: .notFound, message: "no such turn")) {
        _ = try await client().turnRows("s1", key: "t-9")
      }
      StubHTTP.answer = { _ in StubHTTP.json(401, .object([:]), headers: ["x-rosetta-auth": "expired"]) }
      await #expect(
        throws: RosettaError.unauthorized(reason: .expired, message: "The daemon refused /api/sessions/s1/turns/outline (expired).")
      ) {
        _ = try await client().turnOutline("s1")
      }
    }

    /// A daemon before the turn read: its router has every route but the turn routes. A grant on a route its auth
    /// layer does not list is `wrong-route`; the bearer on a route the router lacks is a 404 that names no code.
    private func olderDaemon() {
      StubHTTP.answer = { request in
        let path = request.url?.path ?? ""
        guard path.contains("/turns") else { return StubHTTP.json(200, golden("timeline_page")) }
        if request.value(forHTTPHeaderField: "authorization")?.hasPrefix("Rosetta-Grant ") == true {
          return StubHTTP.json(401, .object([:]), headers: ["x-rosetta-auth": "wrong-route"])
        }
        var bare = StubHTTP.json(404, .null)
        bare.body = Data()
        bare.headers["content-type"] = nil
        return bare
      }
    }

    @Test("a daemon without the turn routes is unsupported on each read, with a grant and with the bearer")
    func unsupported() async throws {
      olderDaemon()
      for credential in [RosettaCredential.grant("g1"), .bearer("b1")] {
        let reader = client(credential)
        await #expect(throws: TurnsUnsupportedError.self) { _ = try await reader.turns("s1") }
        await #expect(throws: TurnsUnsupportedError.self) { _ = try await reader.turnOutline("s1") }
        await #expect(throws: TurnsUnsupportedError.self) { _ = try await reader.turnRows("s1", key: "t-41") }
        // and the same daemon still answers what it has
        #expect(try await reader.timeline("s1").entries.count == 2)
      }
      do {
        _ = try await client().turns("s1", limit: 5)
        Issue.record("an older daemon answered a page of turns")
      } catch let error as TurnsUnsupportedError {
        #expect(error.message == "The daemon does not know /api/sessions/s1/turns: it predates reading sessions by turns.")
      }
    }

    @Test("the reads and their shapes cross tasks")
    func isolation() async throws {
      func sendable<T: Sendable>(_: T.Type) {}
      sendable(TurnPage.self)
      sendable(TurnOutline.self)
      sendable(TurnMark.self)
      sendable(ConversationTurn.self)
      sendable(TurnPart.self)
      sendable(TurnState.self)
      sendable(TurnOutcome.self)
      sendable(TurnsUnsupportedError.self)
      StubHTTP.answer = { _ in StubHTTP.json(200, golden("turn_outline")) }
      let reader = client()
      let read: @Sendable () async throws -> TurnOutline = { try await reader.turnOutline("s1") }
      #expect(try await Task.detached(operation: read).value.turns.count == 3)
    }
  }
}

/// A handler that closes the subscription that says it, as a consumer may.
enum ClosingHandler {
  case snapshot, turn, reset, error
}

/// What a turns subscription said, in order.
@MainActor
final class TurnRecorder {
  var snapshots: [(keys: [String], watermark: String, moreBefore: Bool, withheld: Bool)] = []
  var turns: [String] = []
  var statuses: [SubscriptionStatus] = []
  var errors: [ApiError] = []
  var resets = 0
  var unsupported = 0
  /// The handler that closes `sub` once it has been recorded; none by default.
  var closesIn: ClosingHandler?
  weak var sub: TurnsSubscription?

  var handlers: TurnsSubscriptionHandlers {
    TurnsSubscriptionHandlers(
      onSnapshot: { [self] in
        snapshots.append(($0.turns.map(\.key), $0.watermark, $0.moreBefore, $0.withheld))
        closing(.snapshot)
      },
      onTurn: { [self] in
        turns.append($0.key)
        closing(.turn)
      },
      onReset: { [self] in
        resets += 1
        closing(.reset)
      },
      onStatus: { [self] in statuses.append($0) },
      onError: { [self] in
        errors.append($0)
        closing(.error)
      },
      onUnsupported: { [self] in unsupported += 1 })
  }

  private func closing(_ handler: ClosingHandler) {
    if closesIn == handler { sub?.close() }
  }
}

@MainActor
@Suite("A session's turns are followed live on the socket's turns view")
struct TurnsSubscriptionTests {
  private func subscribed(
    _ sockets: ScriptedSockets, limit: Int = 20, closesIn: ClosingHandler? = nil
  ) -> (TurnsSubscription, TurnRecorder) {
    let client = RosettaClient(
      baseURL: URL(string: "http://127.0.0.1:4640")!, credential: .grant("g1"), sockets: sockets,
      notificationInterval: .zero)
    let recorder = TurnRecorder()
    recorder.closesIn = closesIn
    let sub = client.subscribeTurns("s1", limit: limit, handlers: recorder.handlers)
    recorder.sub = sub
    return (sub, recorder)
  }

  /// A subscription a handler closed stays closed: `.closed` is the last status said, no handler speaks after it, and
  /// nothing redials.
  private func staysClosed(
    _ sub: TurnsSubscription, _ recorder: TurnRecorder, _ sockets: ScriptedSockets, _ socket: ScriptedSocket
  ) async throws {
    try await waitUntil("closed by the handler") { recorder.statuses.contains(.closed) }
    let said = (recorder.snapshots.count, recorder.turns, recorder.resets, recorder.errors)
    try await Task.sleep(for: .milliseconds(700))
    #expect(sub.status == .closed)
    #expect(recorder.statuses.last == .closed, "said \(recorder.statuses)")
    #expect(recorder.statuses.filter { $0 == .closed }.count == 1)
    #expect(recorder.snapshots.count == said.0 && recorder.turns == said.1)
    #expect(recorder.resets == said.2 && recorder.errors == said.3)
    #expect(socket.isClosed)
    #expect(sockets.dials.count == 1)
  }

  private func turnFrame(_ index: Int) -> String { text(golden("turn_frames").arrayValue![index]) }

  /// Hello, then the golden's turns snapshot (stamp 9/3, turn t-41), on `socket`.
  private func greetAndSnapshot(_ socket: ScriptedSocket, _ sub: TurnsSubscription) async throws {
    socket.deliver(text(goldenFrame("hello")))
    socket.deliver(turnFrame(0))
    try await waitUntil("live after the turns snapshot") { sub.status == .live }
  }

  @Test("it dials the session's socket asking for the turns view, and the snapshot is said with its window")
  func snapshot() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let dial = try #require(sockets.dials.first)
    #expect(dial.url.absoluteString == "ws://127.0.0.1:4640/ws/sessions/s1?view=turns&limit=20")
    #expect(dial.protocols == ["rosetta", "rosetta.grant.g1"])
    try await greetAndSnapshot(dial.socket, sub)
    #expect(recorder.statuses == [.connecting, .syncing, .live])
    #expect(recorder.snapshots.count == 1)
    #expect(recorder.snapshots.first?.keys == ["t-41"])
    #expect(recorder.snapshots.first?.watermark == "3.9.120" && recorder.snapshots.first?.moreBefore == true)
    #expect(recorder.snapshots.first?.withheld == false, "the golden's own snapshot")
    #expect(recorder.resets == 0 && recorder.errors.isEmpty)

    let other = ScriptedSockets()
    let (narrow, _) = subscribed(other, limit: 5)
    defer { narrow.close() }
    #expect(other.dials.first?.url.query == "view=turns&limit=5")
  }

  @Test("a snapshot of a session whose rows are not public yet says withheld, so its empty window is not read as none")
  func withheldSnapshot() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let socket = try #require(sockets.latest)
    var withheld = golden("turn_frames").arrayValue![0].objectValue!
    withheld["turns"] = .array([])
    withheld["more_before"] = .bool(false)
    withheld["withheld"] = .bool(true)
    socket.deliver(text(goldenFrame("hello")))
    socket.deliver(text(.object(withheld)))
    try await waitUntil("live after the withheld snapshot") { sub.status == .live }
    #expect(recorder.snapshots.count == 1)
    #expect(recorder.snapshots.first?.keys == [] && recorder.snapshots.first?.withheld == true)
    #expect(recorder.snapshots.first?.watermark == "3.9.120" && recorder.snapshots.first?.moreBefore == false)

    socket.deliver(turnFrame(0))
    try await waitUntil("the golden's snapshot after it") { recorder.snapshots.count == 2 }
    #expect(recorder.snapshots.last?.keys == ["t-41"] && recorder.snapshots.last?.withheld == false)
  }

  @Test("a changed turn is said as it comes")
  func changedTurn() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver(turnFrame(1))
    try await waitUntil("the changed turn") { recorder.turns == ["t-48"] }
    #expect(sub.status == .live)
  }

  @Test("a dropped socket redials resuming from the stamp; the replay is said, and live comes at caught_up")
  func resume() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let first = try #require(sockets.latest)
    try await greetAndSnapshot(first, sub)

    first.close()
    try await waitUntil("the redial", timeout: .seconds(3)) { sockets.dials.count == 2 }
    let second = sockets.dials[1]
    #expect(second.url.query == "view=turns&limit=20&epoch=9&seq=3")
    second.socket.deliver(text(goldenFrame("hello")))
    var replayed = golden("turn_frames").arrayValue![1].objectValue!
    replayed["stamp"] = .null
    second.socket.deliver(text(.object(replayed)))
    try await waitUntil("the replayed turn") { recorder.turns == ["t-48"] }
    #expect(sub.status == .syncing, "a replay is not live until caught_up")
    second.socket.deliver(text(.object(["frame": .string("caught_up"), "stamp": .object(["epoch": .int(9), "seq": .int(5)])])))
    try await waitUntil("live at caught_up") { sub.status == .live }
    #expect(recorder.resets == 0, "a resume keeps what is held")
    #expect(recorder.snapshots.count == 1)

    second.socket.close()
    try await waitUntil("the second redial", timeout: .seconds(3)) { sockets.dials.count == 3 }
    #expect(sockets.dials[2].url.query == "view=turns&limit=20&epoch=9&seq=5")
  }

  @Test("a resync says reset once, keeps waiting for a snapshot, and the snapshot that follows is said")
  func resync() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver(text(goldenFrame("resync")))
    try await waitUntil("resyncing") { sub.status == .resyncing }
    #expect(recorder.resets == 1)
    socket.deliver(turnFrame(0))
    try await waitUntil("live again") { sub.status == .live }
    #expect(recorder.snapshots.count == 2)
  }

  @Test("a snapshot over held turns, with no resync between, says reset once before it")
  func snapshotOverHeld() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    #expect(recorder.resets == 0)
    var moved = golden("turn_frames").arrayValue![0].objectValue!
    moved["watermark"] = .string("3.9.121")
    socket.deliver(text(.object(moved)))
    try await waitUntil("the second snapshot") { recorder.snapshots.count == 2 }
    #expect(recorder.resets == 1)
    #expect(recorder.snapshots.last?.watermark == "3.9.121")
    #expect(sub.status == .live)
  }

  @Test("a daemon without the turns view sends today's timeline: unsupported, said once, closed, never redialled")
  func unsupported() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    let socket = try #require(sockets.latest)
    socket.deliver(text(goldenFrame("hello")))
    socket.deliver(text(goldenFrame("timeline_snapshot")))
    try await waitUntil("closed") { sub.status == .closed }
    #expect(recorder.unsupported == 1)
    #expect(recorder.snapshots.isEmpty && recorder.errors.isEmpty)
    #expect(socket.isClosed)
    try await Task.sleep(for: .milliseconds(700))
    #expect(sockets.dials.count == 1)
  }

  @Test("a frame this build does not name is passed over; a hello of another protocol closes it")
  func unknownFrameAndProtocol() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver(text(.object(["frame": .string("turns_future"), "stamp": .null])))
    socket.deliver(turnFrame(1))
    try await waitUntil("the turn after the unknown frame") { recorder.turns == ["t-48"] }
    #expect(recorder.errors.isEmpty && sub.status == .live)
    sub.close()

    let others = ScriptedSockets()
    let (old, said) = subscribed(others)
    var hello = goldenFrame("hello").objectValue!
    hello["protocol_version"] = .int(29)
    try #require(others.latest).deliver(text(.object(hello)))
    try await waitUntil("closed") { old.status == .closed }
    #expect(said.errors.map(\.code) == [.incompatibleProtocol])
    try await Task.sleep(for: .milliseconds(700))
    #expect(others.dials.count == 1)
  }

  @Test("data before hello is the daemon's fault: said as internal, a reset, the socket redialled with no stamp")
  func dataBeforeHello() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.close()
    try await waitUntil("the redial", timeout: .seconds(3)) { sockets.dials.count == 2 }
    sockets.dials[1].socket.deliver(turnFrame(1))
    try await waitUntil("the error") { !recorder.errors.isEmpty }
    #expect(recorder.errors == [ApiError(code: .internal, message: "The daemon sent data before its protocol handshake.")])
    #expect(recorder.resets == 1 && recorder.turns.isEmpty)
    try await waitUntil("the third dial", timeout: .seconds(3)) { sockets.dials.count == 3 }
    #expect(sockets.dials[2].url.query == "view=turns&limit=20")
  }

  @Test("close() ends it: closed said once, the socket closed, no redial")
  func closeEndsIt() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    sub.close()
    sub.close()
    #expect(recorder.statuses.filter { $0 == .closed }.count == 1)
    #expect(socket.isClosed)
    try await Task.sleep(for: .milliseconds(700))
    #expect(sockets.dials.count == 1)
  }

  @Test("a consumer that closes it inside onSnapshot leaves it closed: live is not said after closed")
  func closedInSnapshot() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets, closesIn: .snapshot)
    let socket = try #require(sockets.latest)
    socket.deliver(text(goldenFrame("hello")))
    socket.deliver(turnFrame(0))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.statuses == [.connecting, .syncing, .closed])
    #expect(recorder.snapshots.count == 1)
  }

  @Test("a consumer that closes it inside onTurn, on a stamped change, leaves it closed")
  func closedInTurn() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets, closesIn: .turn)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver(turnFrame(1))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.statuses == [.connecting, .syncing, .live, .closed])
    #expect(recorder.turns == ["t-48"])
  }

  @Test("a consumer that closes it inside onError, on a frame it cannot read, hears no reset after closed")
  func closedInError() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets, closesIn: .error)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver("{")
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.errors.map(\.code) == [.internal])
    #expect(recorder.resets == 0)
    #expect(recorder.statuses == [.connecting, .syncing, .live, .closed])
  }

  @Test("a consumer that closes it inside onReset, at a resync, leaves it closed: resyncing is not said after")
  func closedInResetAtResync() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets, closesIn: .reset)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver(text(goldenFrame("resync")))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.resets == 1)
    #expect(recorder.statuses == [.connecting, .syncing, .live, .closed])
  }

  @Test("a consumer that closes it inside onReset, before a snapshot over held turns, is not handed that snapshot")
  func closedInResetBeforeSnapshot() async throws {
    let sockets = ScriptedSockets()
    let (sub, recorder) = subscribed(sockets, closesIn: .reset)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    var moved = golden("turn_frames").arrayValue![0].objectValue!
    moved["watermark"] = .string("3.9.121")
    socket.deliver(text(.object(moved)))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.resets == 1)
    #expect(recorder.snapshots.map { $0.watermark } == ["3.9.120"])
    #expect(recorder.statuses == [.connecting, .syncing, .live, .closed])
  }
}
