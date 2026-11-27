// One session's live turns: the session socket's turns view (`/ws/sessions/{id}?view=turns`). The daemon sends the
// newest turns at a stamp (`turns_snapshot`), then each turn a committed change touched (`turn_changed`), between
// today's `hello`, `caught_up`, `resync` and `error`. The socket's law is `SessionSubscription`'s: a hello's protocol
// checked, a reconnect on the same backoff that resumes from the stamp (a resume replays its changes unstamped, then
// `caught_up`), a `resync` barrier answered by a fresh snapshot, and a socket that is not live in time redialled.
//
// The turns are the consumer's to hold: a changed turn replaces the held turn with its key, and a key newer than every
// held turn is appended. A daemon that has no turns view answers the socket with today's `timeline_snapshot`: the
// subscription then says `onUnsupported` once and closes, and never redials.

import Foundation

public struct TurnsSubscriptionHandlers {
  /// The newest turns, oldest first, with the generation they were read at, whether older turns exist and whether
  /// the session's rows are withheld (not public yet: its empty `turns` does not mean the session has none). Every
  /// snapshot replaces what the consumer holds.
  public var onSnapshot: (
    @MainActor ((turns: [ConversationTurn], watermark: String, moreBefore: Bool, withheld: Bool)) -> Void
  )?
  /// One turn, new or changed: it replaces the held turn with its key; a key newer than every held turn is appended.
  public var onTurn: (@MainActor (ConversationTurn) -> Void)?
  /// What is held is stale and a snapshot follows: the held turns stay shown until it comes. Said once per snapshot
  /// that replaces held turns, before it.
  public var onReset: (@MainActor () -> Void)?
  public var onStatus: (@MainActor (SubscriptionStatus) -> Void)?
  public var onError: (@MainActor (ApiError) -> Void)?
  /// The daemon reads no conversation by turns. Said once; the subscription is closed and never redials.
  public var onUnsupported: (@MainActor () -> Void)?

  public init(
    onSnapshot: (
      @MainActor ((turns: [ConversationTurn], watermark: String, moreBefore: Bool, withheld: Bool)) -> Void
    )? = nil,
    onTurn: (@MainActor (ConversationTurn) -> Void)? = nil, onReset: (@MainActor () -> Void)? = nil,
    onStatus: (@MainActor (SubscriptionStatus) -> Void)? = nil, onError: (@MainActor (ApiError) -> Void)? = nil,
    onUnsupported: (@MainActor () -> Void)? = nil
  ) {
    self.onSnapshot = onSnapshot
    self.onTurn = onTurn
    self.onReset = onReset
    self.onStatus = onStatus
    self.onError = onError
    self.onUnsupported = onUnsupported
  }
}

private let reconnectBase = Duration.milliseconds(500)
private let reconnectMax = Duration.seconds(10)
/// As `SessionSubscription`'s: a socket that is not live (or a resync not answered) by then is closed and redialled.
private let syncDeadline = Duration.seconds(15)

@MainActor
public final class TurnsSubscription {
  public let sessionId: String
  public private(set) var status: SubscriptionStatus?

  private let client: RosettaClient
  private let limit: Int
  private let handlers: TurnsSubscriptionHandlers
  private var stamp: Stamp?
  private var closed = false
  private var socket: (any RosettaSocket)?
  /// Which socket is current: a replaced socket's late frames and its close are not this subscription's.
  private var socketSerial = 0
  private var greeted = false
  private var attempts = 0
  /// A snapshot has been said since the last reset: a reset is then the consumer's to hear.
  private var holding = false
  private var reconnectTask: Task<Void, Never>?
  private var deadlineTask: Task<Void, Never>?

  init(client: RosettaClient, sessionId: String, limit: Int, handlers: TurnsSubscriptionHandlers) {
    self.client = client
    self.sessionId = sessionId
    self.limit = limit
    self.handlers = handlers
    connect()
  }

  deinit {
    socket?.close()
    reconnectTask?.cancel()
    deadlineTask?.cancel()
  }

  public func close() {
    guard !closed else { return }
    closed = true
    clearDeadline()
    reconnectTask?.cancel()
    reconnectTask = nil
    let old = socket
    socket = nil
    old?.close()
    setStatus(.closed)
  }

  // MARK: The socket

  private func connect() {
    guard !closed else { return }
    reconnectTask = nil
    var query = "?view=turns&limit=\(limit)"
    if let stamp { query += "&epoch=\(stamp.epoch)&seq=\(stamp.seq)" }
    setStatus(.connecting)
    guard let url = URL(string: client.socketURL("/ws/sessions/\(encodeComponent(sessionId))") + query) else {
      retry()
      return
    }
    let opened = client.sockets.open(url: url, protocols: client.credential?.webSocketProtocols ?? [])
    socketSerial += 1
    let serial = socketSerial
    socket = opened
    greeted = false
    armDeadline(opened)
    Task { [weak self] in
      while true {
        let text: String
        do { text = try await opened.receive() } catch { break }
        guard let self, self.socketSerial == serial, !self.closed else { break }
        self.receive(text, on: opened)
      }
      self?.socketClosed(serial)
    }
  }

  private func receive(_ text: String, on opened: any RosettaSocket) {
    do {
      let frame = try JSONDecoder().decode(ServerFrame.self, from: Data(text.utf8))
      if case .hello(let version, _) = frame {
        guard version == Rosetta.protocolVersion else {
          handlers.onError?(
            ApiError(
              code: .incompatibleProtocol,
              message: "Daemon protocol \(version) is incompatible with this app (expected "
                + "\(Rosetta.protocolVersion)). Restart with the matching daemon."))
          close()
          return
        }
        greeted = true
        setStatus(.syncing)
        return
      }
      guard greeted else { throw TurnsFrameError(message: "The daemon sent data before its protocol handshake.") }
      handle(frame)
    } catch {
      handlers.onError?(
        ApiError(code: .internal, message: (error as? TurnsFrameError)?.message ?? "Invalid daemon frame"))
      // A consumer that closed it in `onError` hears nothing more: no reset after `.closed`.
      guard !closed else { return }
      stamp = nil
      reset()
      opened.close()
    }
  }

  // Every handler may close the subscription. Once one has, nothing more is done: a closed subscription says no
  // status after `.closed` and hands over no further frame.
  private func handle(_ frame: ServerFrame) {
    switch frame {
    case .turnsSnapshot(let stamp, _, let turns, let watermark, let moreBefore, let withheld):
      // A snapshot over held turns (a changed watermark) is a reset, said once, as a resync's.
      reset()
      guard !closed else { return }
      self.stamp = stamp
      holding = true
      handlers.onSnapshot?((turns: turns, watermark: watermark, moreBefore: moreBefore, withheld: withheld))
      if !closed { live() }
    case .turnChanged(let stamp, let turn):
      handlers.onTurn?(turn)
      if let stamp, !closed {
        self.stamp = stamp
        live()
      }
    case .caughtUp(let stamp):
      // A partial replay leaves the stamp unchanged and is replayed again.
      self.stamp = stamp
      live()
    case .resync:
      stamp = nil
      reset()
      if !closed { setStatus(.resyncing) }
    case .error(let error):
      handlers.onError?(error)
    case .timelineSnapshot:
      // A daemon without the turns view ignored the ask and sent today's timeline.
      handlers.onUnsupported?()
      close()
    default:
      break
    }
  }

  private func reset() {
    guard holding else { return }
    holding = false
    handlers.onReset?()
  }

  private func socketClosed(_ serial: Int) {
    guard serial == socketSerial, socket != nil else { return }
    socket = nil
    clearDeadline()
    if !closed { retry() }
  }

  private func retry() {
    guard !closed else { return }
    setStatus(.connecting)
    let delay = min(reconnectMax, reconnectBase * (1 << min(attempts, 16)))
    attempts += 1
    reconnectTask = Task { [weak self] in
      try? await Task.sleep(for: delay)
      guard !Task.isCancelled else { return }
      self?.connect()
    }
  }

  private func armDeadline(_ opened: any RosettaSocket) {
    clearDeadline()
    deadlineTask = Task {
      try? await Task.sleep(for: syncDeadline)
      guard !Task.isCancelled else { return }
      opened.close()
    }
  }

  private func clearDeadline() {
    deadlineTask?.cancel()
    deadlineTask = nil
  }

  private func live() {
    attempts = 0
    clearDeadline()
    setStatus(.live)
  }

  private func setStatus(_ next: SubscriptionStatus) {
    guard status != next else { return }
    status = next
    if next == .resyncing, let socket { armDeadline(socket) }
    handlers.onStatus?(next)
  }
}

private struct TurnsFrameError: Error {
  let message: String
}
