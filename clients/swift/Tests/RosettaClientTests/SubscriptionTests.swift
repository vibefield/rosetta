// The subscribe state machine, against a scripted socket and the golden's own frames: the TypeScript client's
// semantics (`clients/ts/client.ts`), row by row.

import Foundation
import Testing

@testable import RosettaClient

/// A handler that closes the subscription that says it, as a consumer may. `connecting` closes it when it says
/// `.connecting` again after its first dial.
enum ClosingHandler {
  case snapshot, turn, change, reset, error, connecting
}

/// What a subscription said, in order.
@MainActor
final class Recorder {
  var changes: [[String]] = []
  var metas = 0
  var statuses: [SubscriptionStatus] = []
  var errors: [ApiError] = []
  var snapshots: [TimelinePage] = []
  var resets = 0
  /// The handler that closes `sub` once it has been recorded; none by default.
  var closesIn: ClosingHandler?
  weak var sub: SessionSubscription?

  var handlers: SessionSubscriptionHandlers {
    SessionSubscriptionHandlers(
      onReset: { [self] in
        resets += 1
        closing(.reset)
      },
      onSnapshot: { [self] in
        snapshots.append($0)
        closing(.snapshot)
      },
      onChange: { [self] in
        changes.append($0.map(\.timelineId))
        closing(.change)
      },
      onTimelineMetaChange: { [self] _ in metas += 1 },
      onStatus: { [self] in
        statuses.append($0)
        if $0 == .connecting { closing(.connecting) }
      },
      onError: { [self] in
        errors.append($0)
        closing(.error)
      })
  }

  private func closing(_ handler: ClosingHandler) {
    if closesIn == handler { sub?.close() }
  }
}

@MainActor
func subscribed(
  _ sockets: ScriptedSockets, session: URLSession = .shared, closesIn: ClosingHandler? = nil
) -> (RosettaClient, SessionSubscription, Recorder) {
  let client = RosettaClient(
    baseURL: URL(string: "http://127.0.0.1:4640")!, session: session, credential: .grant("g1"), sockets: sockets,
    notificationInterval: .zero)
  let recorder = Recorder()
  recorder.closesIn = closesIn
  let sub = client.subscribeSession("s1", handlers: recorder.handlers)
  recorder.sub = sub
  return (client, sub, recorder)
}

/// A subscription a handler closed stays closed: `.closed` is the last status said and said once, no handler speaks
/// after it, and nothing redials.
@MainActor
func staysClosed(
  _ sub: SessionSubscription, _ recorder: Recorder, _ sockets: ScriptedSockets, _ socket: ScriptedSocket
) async throws {
  try await waitUntil("closed by the handler") { recorder.statuses.contains(.closed) }
  let said = (recorder.snapshots.count, recorder.changes, recorder.metas, recorder.resets, recorder.errors)
  try await Task.sleep(for: .milliseconds(700))
  #expect(sub.status == .closed)
  #expect(recorder.statuses.last == .closed, "said \(recorder.statuses)")
  #expect(recorder.statuses.filter { $0 == .closed }.count == 1)
  #expect(recorder.snapshots.count == said.0 && recorder.changes == said.1 && recorder.metas == said.2)
  #expect(recorder.resets == said.3 && recorder.errors == said.4)
  #expect(socket.isClosed)
  #expect(sockets.dials.count == 1, "\(sockets.dials.count) dials")
}

/// Hello, then the golden snapshot (stamp 9/3, rows t1 and team-report-1), on `socket`.
@MainActor
func greetAndSnapshot(_ socket: ScriptedSocket, _ sub: SessionSubscription) async throws {
  socket.deliver(text(goldenFrame("hello")))
  socket.deliver(text(goldenFrame("timeline_snapshot")))
  try await waitUntil("live after the snapshot") { sub.status == .live }
}

@MainActor
@Suite("A session subscription keeps the TypeScript client's protocol")
struct SubscriptionTests {
  @Test("it dials the session's socket with the credential's pair, hears hello, and is live at the snapshot")
  func snapshotThenLive() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let dial = try #require(sockets.dials.first)
    #expect(dial.url.absoluteString == "ws://127.0.0.1:4640/ws/sessions/s1")
    #expect(dial.protocols == ["rosetta", "rosetta.grant.g1"])
    try await greetAndSnapshot(dial.socket, sub)
    #expect(recorder.statuses == [.connecting, .syncing, .live])
    #expect(recorder.snapshots.map { $0.entries.map(\.timelineId) } == [["t1", "team-report-1"]])
    #expect(recorder.snapshots.first?.watermark == "1.2.3")
    #expect(recorder.changes.last == ["t1", "team-report-1"])
    #expect(recorder.resets == 0, "the first snapshot replaces nothing")
  }

  @Test("a message adds its row in ordinal order; usage and a tool update patch the row they name")
  func mutationsApply() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)

    socket.deliver(mutationFrame(goldenMutations("message")[1], seq: 4))
    try await waitUntil("the new row") { sub.entries.count == 3 }
    #expect(sub.entries.map(\.timelineId) == ["t1", "t-command-output", "team-report-1"])

    let usage = goldenMutations("usage")[0]
    socket.deliver(mutationFrame(usage, seq: 5))
    try await waitUntil("the usage patch") { sub.entries.first?["cost"] == usage["cost"] }
    #expect(sub.entries.first?["usage"] == usage["tokens"])
    #expect(sub.entries.first?["model"] == usage["model"])

    let update = goldenMutations("tool_updated")[0]
    socket.deliver(mutationFrame(update, seq: 6))
    try await waitUntil("the tool patch") { sub.entries.first?.body["tool"] == update["tool"] }
    #expect(recorder.errors.isEmpty)
    #expect(sub.status == .live)
  }

  @Test("a dropped socket redials on the backoff, resuming from the stamp; a resync then drops the generation")
  func reconnectResumesThenResync() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let first = try #require(sockets.latest)
    try await greetAndSnapshot(first, sub)

    first.close()  // the daemon goes away
    try await waitUntil("the redial", timeout: .seconds(3)) { sockets.dials.count == 2 }
    let second = sockets.dials[1]
    #expect(second.url.query == "epoch=9&seq=3")
    #expect(recorder.statuses.suffix(2) == [.live, .connecting])

    second.socket.deliver(text(goldenFrame("hello")))
    second.socket.deliver(text(goldenFrame("resync")))
    try await waitUntil("resyncing") { sub.status == .resyncing }
    #expect(recorder.resets == 1)
    #expect(sub.entries.isEmpty)
    second.socket.deliver(text(goldenFrame("timeline_snapshot")))
    try await waitUntil("live again") { sub.status == .live }
    #expect(sub.entries.map(\.timelineId) == ["t1", "team-report-1"])
  }

  @Test("session_swept restarts at once with no stamp: a fresh snapshot, never a resume")
  func sweptRestarts() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let first = try #require(sockets.latest)
    try await greetAndSnapshot(first, sub)

    first.deliver(text(goldenFrame("mutation")))  // the golden's mutation frame is the sweep
    try await waitUntil("the restart's dial") { sockets.dials.count == 2 }
    #expect(sockets.dials[1].url.query == nil)
    #expect(first.isClosed)
    #expect(recorder.resets == 1)
    #expect(sub.entries.isEmpty)
  }

  @Test("a hello of another protocol closes the subscription, said as incompatible_protocol, and nothing redials")
  func incompatibleHello() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets)
    let socket = try #require(sockets.latest)
    var hello = goldenFrame("hello").objectValue!
    hello["protocol_version"] = .int(29)
    socket.deliver(text(.object(hello)))
    try await waitUntil("closed") { sub.status == .closed }
    #expect(recorder.errors.map(\.code) == [.incompatibleProtocol])
    #expect(socket.isClosed)
    try await Task.sleep(for: .milliseconds(700))
    #expect(sockets.dials.count == 1)
  }

  @Test("data before hello is the daemon's fault: said as internal, the socket dropped and redialled")
  func dataBeforeHello() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets)
    defer { sub.close() }
    let socket = try #require(sockets.latest)
    socket.deliver(text(goldenFrame("timeline_snapshot")))
    try await waitUntil("the error") { !recorder.errors.isEmpty }
    #expect(recorder.errors == [ApiError(code: .internal, message: "The daemon sent data before its protocol handshake.")])
    #expect(socket.isClosed)
    try await waitUntil("the redial", timeout: .seconds(3)) { sockets.dials.count == 2 }
    #expect(recorder.snapshots.isEmpty)
  }

  @Test("close() ends it: closed said once, the socket closed, no redial, and a read refused")
  func closeEndsIt() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    sub.close()
    sub.close()
    #expect(recorder.statuses.filter { $0 == .closed }.count == 1)
    #expect(socket.isClosed)
    try await Task.sleep(for: .milliseconds(700))
    #expect(sockets.dials.count == 1)
    await #expect(throws: RosettaError.self) { try await sub.fetchPage(cursor: "c") }
  }

  @Test("a consumer that closes it inside onSnapshot leaves it closed: live is not said after closed")
  func closedInSnapshot() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets, closesIn: .snapshot)
    let socket = try #require(sockets.latest)
    socket.deliver(text(goldenFrame("hello")))
    socket.deliver(text(goldenFrame("timeline_snapshot")))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.statuses == [.connecting, .syncing, .closed])
    #expect(recorder.snapshots.count == 1)
    #expect(recorder.changes.isEmpty && recorder.metas == 0)
  }

  @Test("a consumer that closes it inside onChange is not handed the work index the same snapshot changed")
  func closedInChange() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets, closesIn: .change)
    let socket = try #require(sockets.latest)
    socket.deliver(text(goldenFrame("hello")))
    socket.deliver(text(goldenFrame("timeline_snapshot")))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.statuses == [.connecting, .syncing, .live, .closed])
    #expect(recorder.changes == [["t1", "team-report-1"]])
    #expect(recorder.metas == 0)
  }

  @Test("a consumer that closes it inside onError, on a frame it cannot read, hears no reset after closed")
  func closedInError() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets, closesIn: .error)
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
    let (_, sub, recorder) = subscribed(sockets, closesIn: .reset)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver(text(goldenFrame("resync")))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.resets == 1)
    #expect(recorder.statuses == [.connecting, .syncing, .live, .closed])
  }

  @Test("a consumer that closes it inside onReset, before a snapshot over held rows, is not handed that snapshot")
  func closedInResetBeforeSnapshot() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets, closesIn: .reset)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    var rewritten = goldenFrame("timeline_snapshot").objectValue!
    rewritten["watermark"] = .string("1.2.4")
    socket.deliver(text(.object(rewritten)))
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.resets == 1)
    #expect(recorder.snapshots.map(\.watermark) == ["1.2.3"])
    #expect(recorder.statuses == [.connecting, .syncing, .live, .closed])
  }

  @Test("a consumer that closes it on the connecting a sweep's restart says is dialled no new socket")
  func closedOnConnectingAtRestart() async throws {
    let sockets = ScriptedSockets()
    let (_, sub, recorder) = subscribed(sockets, closesIn: .connecting)
    let socket = try #require(sockets.latest)
    try await greetAndSnapshot(socket, sub)
    socket.deliver(text(goldenFrame("mutation")))  // the golden's mutation frame is the sweep
    try await staysClosed(sub, recorder, sockets, socket)
    #expect(recorder.resets == 1)
    #expect(recorder.statuses == [.connecting, .syncing, .live, .connecting, .closed])
  }
}
