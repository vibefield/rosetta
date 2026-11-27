// A session read by turns: its newest turns a page at a time, the outline of every turn, and one turn's rows, over
// the routes a grant for that session opens. The shapes are hand-written over the Rust protocol crate's turn read
// (`ConversationTurn`, `TurnPage`, `TurnOutline` in `crates/protocol`) and held to it by the wire golden's
// `turn_page`, `turn_outline` and `turn_frames`. As the other wire types, they are strict where a reader keys (a
// turn's key, its session, its ordinals, its state) and whole JSON elsewhere: a turn's counts and every field a
// newer daemon adds travel in `json`, a run's figures in its part, an unknown state or part kind as `.other`.

import Foundation

/// How a turn ended, or why it has not: the protocol's `TurnState`, open to a state a newer daemon adds.
public enum TurnState: Sendable, Hashable {
  case finished
  case failed
  case stopped
  /// A later turn of the session has a recorded end and this one has none.
  case cutOff
  /// The session's newest turn, with no recorded end.
  case open
  /// No end is recorded, and the agent records none.
  case unknown
  /// A state this build does not name, kept as sent.
  case other(String)

  public init(rawValue: String) {
    switch rawValue {
    case "finished": self = .finished
    case "failed": self = .failed
    case "stopped": self = .stopped
    case "cut_off": self = .cutOff
    case "open": self = .open
    case "unknown": self = .unknown
    default: self = .other(rawValue)
    }
  }

  /// The wire's name for the state.
  public var rawValue: String {
    switch self {
    case .finished: "finished"
    case .failed: "failed"
    case .stopped: "stopped"
    case .cutOff: "cut_off"
    case .open: "open"
    case .unknown: "unknown"
    case .other(let state): state
    }
  }
}

extension TurnState: Decodable {
  public init(from decoder: any Decoder) throws {
    self.init(rawValue: try decoder.singleValueContainer().decode(String.self))
  }
}

/// A turn's end: its state, the reason a failed turn gave, and when it ended.
public struct TurnOutcome: Sendable, Hashable, Decodable {
  public var state: TurnState
  /// At most 512 bytes, for a failed turn; nil otherwise.
  public var reason: String?
  /// When the end was recorded, in epoch milliseconds.
  public var at: Int64?

  public init(state: TurnState, reason: String? = nil, at: Int64? = nil) {
    self.state = state
    self.reason = reason
    self.at = at
  }
}

/// One part of a turn, in ordinal order: a reply, a request or a compaction is its row, whole; a run (everything
/// between them: tools, thinking, collaboration, other notices) is its figures, as JSON. A part of a kind this build
/// does not name is `.other`, for the reader to skip.
public enum TurnPart: Sendable, Hashable {
  case reply(TimelineEntry)
  case request(TimelineEntry)
  case compaction(TimelineEntry)
  /// The run's range, times, counts and media (`TurnRun`), as sent.
  case run(JSONValue)
  case other(kind: String)
}

extension TurnPart: Decodable {
  public init(from decoder: any Decoder) throws {
    try self.init(json: JSONValue(from: decoder))
  }

  init(json: JSONValue) throws {
    guard let kind = json["kind"]?.stringValue else { throw turnShape("a turn part names its kind") }
    func row() throws -> TimelineEntry {
      guard let fields = json["row"]?.objectValue else { throw turnShape("a \(kind) part carries its row") }
      return try TimelineEntry(fields: fields)
    }
    switch kind {
    case "reply": self = .reply(try row())
    case "request": self = .request(try row())
    case "compaction": self = .compaction(try row())
    case "run":
      guard let run = json["run"], run.objectValue != nil else { throw turnShape("a run part carries its run") }
      self = .run(run)
    default: self = .other(kind: kind)
    }
  }
}

/// One turn of a session: from a prompt (an opener) to the row before the next one. Its identity, range, prompt,
/// parts and end are read; `json` is the whole turn as the daemon sent it: its counts (`tools`, `mcp` by server,
/// `kinds`, `thoughts`, `failed`, `running`, `parts_omitted`), its times (`first_at`, `last_at`) and every field a
/// newer daemon adds.
public struct ConversationTurn: Sendable, Hashable, Decodable {
  /// The opener's `timeline_id` (a session's prompt-less first turn: its first row's). Stable across pages and live
  /// changes: a changed turn replaces the turn with its key.
  public let key: String
  public let sessionId: String
  public let firstOrdinal: Int64
  public let lastOrdinal: Int64
  /// The opener's row; nil for a session's rows before its first prompt.
  public let prompt: TimelineEntry?
  /// At most 64, the newest kept.
  public let parts: [TurnPart]
  public let outcome: TurnOutcome
  public let json: JSONValue

  public init(from decoder: any Decoder) throws {
    try self.init(json: JSONValue(from: decoder))
  }

  public init(json: JSONValue) throws {
    guard let key = json["key"]?.stringValue, let sessionId = json["session_id"]?.stringValue,
      let firstOrdinal = json["first_ordinal"]?.intValue, let lastOrdinal = json["last_ordinal"]?.intValue
    else { throw turnShape("a turn names its key, session_id, first_ordinal and last_ordinal") }
    guard let outcome = json["outcome"], let state = outcome["state"]?.stringValue else {
      throw turnShape("a turn names its outcome's state")
    }
    self.key = key
    self.sessionId = sessionId
    self.firstOrdinal = firstOrdinal
    self.lastOrdinal = lastOrdinal
    if let prompt = json["prompt"]?.objectValue {
      self.prompt = try TimelineEntry(fields: prompt)
    } else {
      self.prompt = nil
    }
    self.parts = try (json["parts"]?.arrayValue ?? []).map(TurnPart.init(json:))
    self.outcome = TurnOutcome(
      state: TurnState(rawValue: state), reason: outcome["reason"]?.stringValue, at: outcome["at"]?.intValue)
    self.json = json
  }
}

/// The newest turns of a session, oldest first. The next older page: `before: turns[0].firstOrdinal` with the same
/// `watermark`.
public struct TurnPage: Sendable, Hashable, Decodable {
  public var sessionId: String
  /// The projection generation the page belongs to.
  public var watermark: String
  public var turns: [ConversationTurn]
  /// Older turns exist before this page.
  public var moreBefore: Bool
  /// The session's rows are not public yet: an empty `turns` does not mean the session has none.
  public var withheld: Bool

  public init(sessionId: String, watermark: String, turns: [ConversationTurn], moreBefore: Bool, withheld: Bool) {
    self.sessionId = sessionId
    self.watermark = watermark
    self.turns = turns
    self.moreBefore = moreBefore
    self.withheld = withheld
  }

  private enum CodingKeys: String, CodingKey {
    case sessionId = "session_id", watermark, turns, moreBefore = "more_before", withheld
  }
}

/// Every turn of a session, as marks: a reader's map of the whole thread. A turn's place in it is the reader's to
/// count; it is never sent.
public struct TurnOutline: Sendable, Hashable, Decodable {
  public var sessionId: String
  public var watermark: String
  public var turns: [TurnMark]
  public var withheld: Bool

  public init(sessionId: String, watermark: String, turns: [TurnMark], withheld: Bool) {
    self.sessionId = sessionId
    self.watermark = watermark
    self.turns = turns
    self.withheld = withheld
  }

  private enum CodingKeys: String, CodingKey {
    case sessionId = "session_id", watermark, turns, withheld
  }
}

/// One turn in the outline.
public struct TurnMark: Sendable, Hashable, Decodable {
  public var key: String
  public var firstOrdinal: Int64
  public var lastOrdinal: Int64
  public var firstAt: Int64?
  public var lastAt: Int64?
  /// The start of the prompt: at most 160 bytes, cut on a character boundary.
  public var preview: String?
  public var state: TurnState
  /// Every tool attachment of the turn.
  public var media: Int

  public init(
    key: String, firstOrdinal: Int64, lastOrdinal: Int64, firstAt: Int64? = nil, lastAt: Int64? = nil,
    preview: String? = nil, state: TurnState, media: Int
  ) {
    self.key = key
    self.firstOrdinal = firstOrdinal
    self.lastOrdinal = lastOrdinal
    self.firstAt = firstAt
    self.lastAt = lastAt
    self.preview = preview
    self.state = state
    self.media = media
  }

  private enum CodingKeys: String, CodingKey {
    case key, firstOrdinal = "first_ordinal", lastOrdinal = "last_ordinal", firstAt = "first_at", lastAt = "last_at"
    case preview, state, media
  }
}

/// A daemon that reads no conversation by turns (a release before the turn routes). With a grant it refuses a turn
/// route as `wrong-route` (its auth layer lists no such route), and with the bearer it answers a 404 that names no
/// error code. A 404 that names `not_found` is a missing session or turn, and stays the daemon's own refusal.
public struct TurnsUnsupportedError: Error, Sendable, Hashable {
  public var message: String

  public init(message: String) {
    self.message = message
  }

  /// Whether `refusal`, on a turn route, is such a daemon's.
  static func says(_ refusal: RosettaError) -> Bool {
    switch refusal {
    case .unauthorized(reason: .wrongRoute?, _): true
    case .request(status: 404, code: nil, _): true
    default: false
    }
  }
}

extension RosettaClient {
  /// The newest `limit` turns (1 to 100; the daemon's default 20) whose opener's ordinal is below `before` and at or
  /// above `since`. A `watermark` that is no longer the session's throws `RosettaError.cursorExpired`: read again
  /// from the newest page. A daemon without the turn read throws `TurnsUnsupportedError`.
  public func turns(
    _ sessionId: String, limit: Int? = nil, before: Int64? = nil, since: Int64? = nil, watermark: String? = nil
  ) async throws -> TurnPage {
    var query: [(String, String)] = []
    if let limit { query.append(("limit", String(limit))) }
    if let before { query.append(("before", String(before))) }
    if let since { query.append(("since", String(since))) }
    if let watermark { query.append(("watermark", watermark)) }
    return try await turnRead("/api/sessions/\(encodeComponent(sessionId))/turns\(queryString(query))")
  }

  /// Every turn of the session, as marks. A daemon without the turn read throws `TurnsUnsupportedError`.
  public func turnOutline(_ sessionId: String) async throws -> TurnOutline {
    try await turnRead("/api/sessions/\(encodeComponent(sessionId))/turns/outline")
  }

  /// One turn's rows, oldest first, the newest `limit` of them first (pass the page's `cursor` to continue); `first`
  /// and `last` narrow the read to one run's ordinals and are clamped to the turn's own. A daemon without the turn
  /// read throws `TurnsUnsupportedError`.
  public func turnRows(
    _ sessionId: String, key: String, first: Int64? = nil, last: Int64? = nil, limit: Int? = nil,
    cursor: String? = nil
  ) async throws -> TimelinePage {
    var query: [(String, String)] = []
    if let first { query.append(("first", String(first))) }
    if let last { query.append(("last", String(last))) }
    if let limit { query.append(("limit", String(limit))) }
    if let cursor { query.append(("cursor", cursor)) }
    let path = "/api/sessions/\(encodeComponent(sessionId))/turns/\(encodeComponent(key))/rows"
    return try await turnRead(path + queryString(query))
  }

  /// Subscribe to a session read by turns: its newest `limit` turns at a stamp, then each changed turn, resumed from
  /// the stamp on every reconnect. The subscription connects at once and lives until `close()`.
  @MainActor
  public func subscribeTurns(
    _ sessionId: String, limit: Int = 20, handlers: TurnsSubscriptionHandlers
  ) -> TurnsSubscription {
    TurnsSubscription(client: self, sessionId: sessionId, limit: limit, handlers: handlers)
  }

  private func turnRead<T: Decodable>(_ path: String) async throws -> T {
    do {
      return try await get(path)
    } catch let refusal as RosettaError where TurnsUnsupportedError.says(refusal) {
      let route = path.split(separator: "?", maxSplits: 1).first.map(String.init) ?? path
      throw TurnsUnsupportedError(message: "The daemon does not know \(route): it predates reading sessions by turns.")
    }
  }
}

private func turnShape(_ what: String) -> DecodingError {
  DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: what))
}
