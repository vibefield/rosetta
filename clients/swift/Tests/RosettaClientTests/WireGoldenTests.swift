// The hand-written wire types against the Rust crate's own golden: every frame, mutation, page and row it pins
// decodes here (the turn read's page, outline and frames among them), a row comes back whole, and the protocol version
// is the crate's.

import Foundation
import Testing

@testable import RosettaClient

@Suite("The wire golden reads as the Rust crate wrote it")
struct WireGoldenTests {
  @Test("the protocol version is the Rust crate's PROTOCOL_VERSION")
  func protocolVersion() {
    #expect(golden("protocol_version") == .int(Int64(Rosetta.protocolVersion)))
  }

  @Test("every frame decodes to its own case; another subscription's frames are kept by their tag")
  func frames() throws {
    let frames = try golden("frames").arrayValue!.map { try decode(ServerFrame.self, $0) }
    #expect(frames.count == 10)
    let stamp = Stamp(epoch: 9, seq: 3)
    #expect(frames[0] == .hello(protocolVersion: 31, stamp: stamp))
    guard case .timelineSnapshot(let snapStamp, let entries, _, let cursor, let watermark) = frames[1] else {
      Issue.record("the second frame is the timeline snapshot: \(frames[1])")
      return
    }
    #expect(snapStamp == stamp)
    #expect(entries.map(\.timelineId) == ["t1", "team-report-1"])
    #expect(cursor == nil)
    #expect(watermark == "1.2.3")
    guard case .timelineMetaSnapshot(let metaStamp, let meta) = frames[2] else {
      Issue.record("the third frame is the meta snapshot: \(frames[2])")
      return
    }
    #expect(metaStamp == stamp)
    #expect(meta.artifacts.count == goldenFrame("timeline_meta_snapshot")["timeline_meta"]?["artifacts"]?.arrayValue?.count)
    #expect(frames[3] == .caughtUp(stamp: stamp))
    #expect(frames[4] == .other(frame: "collaboration_snapshot"))
    #expect(frames[5] == .other(frame: "response_runtime"))
    #expect(frames[6] == .other(frame: "meta_snapshot"))
    #expect(frames[7] == .mutation(stamp: stamp, mutation: .sessionSwept(sessionId: "s1")))
    #expect(frames[8] == .resync)
    #expect(frames[9] == .error(ApiError(code: .internal, message: "boom")))
  }

  @Test("every mutation decodes: the five a session acts on by their case, the meta subscription's by their tag")
  func mutations() throws {
    let mutations = try golden("mutations").arrayValue!.map { try decode(Mutation.self, $0) }
    let tags = mutations.map { mutation -> String in
      switch mutation {
      case .message: "message"
      case .toolUpdated: "tool_updated"
      case .usage: "usage"
      case .sessionSwept: "session_swept"
      case .timelineMetaChanged: "timeline_meta_changed"
      case .other(let type, _): "other:\(type)"
      }
    }
    #expect(
      tags == [
        "message", "message", "message", "tool_updated", "usage", "session_swept", "timeline_meta_changed",
        "other:session", "other:project", "other:runtime", "other:artifacts_changed", "other:usage_moved",
        "other:usage_moved",
      ])
    #expect(mutations.prefix(3).map(\.timelineId) == ["t1", "t-command-output", "team-report-1"])
    let usage = goldenMutations("usage")[0]
    guard case .usage(_, let id, _, let model, let tokens, let cost) = mutations[4] else {
      Issue.record("the fifth mutation is the usage: \(mutations[4])")
      return
    }
    #expect(id == "t1")
    #expect(model == usage["model"]?.stringValue)
    #expect(tokens == usage["tokens"])
    #expect(cost == usage["cost"])
  }

  @Test("a message mutation's row is the row without its tag: every field kept as sent")
  func messageRowIsWhole() throws {
    let sent = goldenMutations("message")[0]
    guard case .message(let row) = try decode(Mutation.self, sent) else {
      Issue.record("the first message mutation reads as a message")
      return
    }
    var expected = sent.objectValue!
    expected["type"] = nil
    #expect(row.fields == expected)
  }

  @Test("the page and the exact row decode, and a row re-encodes to the object the daemon sent")
  func pageAndEntry() throws {
    let page = try decode(TimelinePage.self, golden("timeline_page"))
    #expect(page.watermark == "1.2.3")
    #expect(page.cursor == golden("timeline_page")["cursor"]?.stringValue)
    #expect(page.entries.map(\.timelineId) == ["t1", "team-report-1"])
    #expect(page.entries[0].body["type"] == .string("tool_use"))
    let exact = try decode(TimelineEntryResponse.self, golden("timeline_entry"))
    #expect(exact.watermark == "1.2.3")
    #expect(exact.entry.timelineId == "t1")
    let reencoded = try JSONDecoder().decode(JSONValue.self, from: JSONEncoder().encode(exact.entry))
    #expect(reencoded == golden("timeline_entry")["entry"])
  }

  @Test("every stored member the golden pins reads as an AssetRef, a WebP bundle with its sized members")
  func storedMembers() throws {
    /// Every `{"type": "asset", "asset": …}` source anywhere in the golden.
    func members(_ value: JSONValue) -> [JSONValue] {
      switch value {
      case .object(let fields):
        let own = fields["type"] == .string("asset") ? [fields["asset"]].compactMap { $0 } : []
        return own + fields.values.flatMap(members)
      case .array(let items): return items.flatMap(members)
      default: return []
      }
    }
    let pinned = members(wireGolden)
    let bundles = try pinned.map { json in
      let asset = try #require(AssetRef(json), "\(text(json))")
      #expect(try decode(AssetRef.self, json) == asset)
      #expect(asset.url == json["url"]?.stringValue)
      return asset
    }.filter { $0.imageVariants != nil }
    #expect(!bundles.isEmpty, "the golden pins an image with its renditions")
    let names = Set(ImageVariant.allCases.map(\.rawValue))
    #expect(names == ["full", "rail", "tile", "tile2x", "preview"])
    for bundle in bundles {
      #expect(bundle.mediaType == "image/webp")
      for (variant, member) in bundle.imageVariants ?? [:] {
        #expect(names.contains(variant), "\(variant)")
        #expect(member.mediaType == "image/webp")
        #expect(member.url == "/api/assets/\(member.digest).webp")
        #expect(member.imageVariants == nil, "a sized member holds no renditions of its own")
      }
    }
  }

  @Test("the recovered command decodes")
  func recoveredCommand() throws {
    let recovered = try decode(CommandResponse.self, golden("command"))
    #expect(recovered.command == golden("command")["command"]?.stringValue)
    #expect(!recovered.command.isEmpty)
  }

  @Test("every error code the golden names is one this client names")
  func errorCodes() throws {
    for value in golden("error_codes").arrayValue! {
      let code = try decode(ErrorCode.self, value)
      #expect(ErrorCode.known.contains(code), "\(code.rawValue)")
    }
    // and a code a newer daemon adds is kept as sent
    #expect(try decode(ErrorCode.self, .string("a_new_code")).rawValue == "a_new_code")
  }

  @Test("a row is strict on its identity: one without a timeline_id is refused")
  func rowIdentityIsStrict() {
    var fields = golden("timeline_entry")["entry"]!.objectValue!
    fields["timeline_id"] = nil
    #expect(throws: DecodingError.self) { try decode(TimelineEntry.self, .object(fields)) }
  }

  @Test("the turn read's shapes decode as the Rust crate wrote them; a turn's rows re-encode to the objects sent")
  func turnShapes() throws {
    let sent = try #require(golden("turn_page")["turns"]?.arrayValue?.first)
    let page = try decode(TurnPage.self, golden("turn_page"))
    #expect(page.sessionId == "s1" && page.watermark == "3.9.120" && page.moreBefore && !page.withheld)
    let turn = try #require(page.turns.first)
    #expect(turn.json == sent, "the whole turn travels as sent")
    #expect(turn.key == "t-41" && turn.sessionId == "s1" && turn.firstOrdinal == 812 && turn.lastOrdinal == 847)
    #expect(turn.json["tools"] == .int(9) && turn.json["mcp"] == sent["mcp"], "the counts are the turn's JSON")
    #expect(turn.outcome == TurnOutcome(state: .finished, reason: nil, at: 1_764_100_000_000))
    let prompt = try #require(turn.prompt)
    #expect(try reencoded(prompt) == sent["prompt"])
    #expect(turn.parts.count == 2)
    guard case .run(let run) = turn.parts[0], case .reply(let reply) = turn.parts[1] else {
      Issue.record("the golden turn is a run, then a reply: \(turn.parts)")
      return
    }
    #expect(run == sent["parts"]?.arrayValue?[0]["run"])
    #expect(try reencoded(reply) == sent["parts"]?.arrayValue?[1]["row"])

    let outline = try decode(TurnOutline.self, golden("turn_outline"))
    #expect(outline.sessionId == "s1" && outline.watermark == "3.9.120" && !outline.withheld)
    #expect(
      outline.turns.first
        == TurnMark(
          key: "t-38", firstOrdinal: 790, lastOrdinal: 811, firstAt: 1_764_099_000_000, lastAt: 1_764_099_900_000,
          preview: "Read the failing test", state: .cutOff, media: 1))
    #expect(outline.turns.map(\.state) == [.cutOff, .finished, .open])
  }

  @Test("the turns view's frames decode to their own cases, and are not among the frames the session socket pins")
  func turnFrames() throws {
    let frames = try golden("turn_frames").arrayValue!.map { try decode(ServerFrame.self, $0) }
    #expect(frames.count == 2)
    guard
      case .turnsSnapshot(let stamp, let sessionId, let turns, let watermark, let moreBefore, let withheld) = frames[0]
    else {
      Issue.record("the first turn frame is the snapshot: \(frames[0])")
      return
    }
    #expect(stamp == Stamp(epoch: 9, seq: 3) && sessionId == "s1" && watermark == "3.9.120")
    #expect(moreBefore && !withheld)
    #expect(turns.map(\.key) == ["t-41"])
    #expect(turns.first?.json == golden("turn_page")["turns"]?.arrayValue?.first)
    guard case .turnChanged(let changed, let turn) = frames[1] else {
      Issue.record("the second turn frame is a changed turn: \(frames[1])")
      return
    }
    #expect(changed == Stamp(epoch: 9, seq: 3))
    #expect(turn.key == "t-48" && turn.outcome == TurnOutcome(state: .open, reason: nil, at: nil))
    #expect(golden("frames").arrayValue?.count == 10, "the session socket's frames are unchanged")
  }

  @Test("an unknown state, an unknown part kind and an added field pass; a turn without its key is refused")
  func turnTolerance() throws {
    var turn = try #require(golden("turn_page")["turns"]?.arrayValue?.first?.objectValue)
    let prompt = try #require(turn["prompt"])
    turn["outcome"] = .object(["state": .string("paused"), "reason": .string("held"), "at": .int(7)])
    var parts = try #require(turn["parts"]?.arrayValue)
    parts.append(.object(["kind": .string("request"), "row": prompt]))
    parts.append(.object(["kind": .string("compaction"), "row": prompt]))
    parts.append(.object(["kind": .string("vote"), "ballot": .int(1)]))
    turn["parts"] = .array(parts)
    turn["novel"] = .string("kept")
    let read = try decode(ConversationTurn.self, .object(turn))
    #expect(read.outcome == TurnOutcome(state: .other("paused"), reason: "held", at: 7))
    let promptRow = try decode(TimelineEntry.self, prompt)
    #expect(Array(read.parts.suffix(3)) == [.request(promptRow), .compaction(promptRow), .other(kind: "vote")])
    #expect(read.json["novel"] == .string("kept"))

    var mark = try #require(golden("turn_outline")["turns"]?.arrayValue?.first?.objectValue)
    mark["state"] = .string("paused")
    mark["novel"] = .int(1)
    #expect(try decode(TurnMark.self, .object(mark)).state == .other("paused"))
    for state in ["finished", "failed", "stopped", "cut_off", "open", "unknown"] {
      #expect(TurnState(rawValue: state).rawValue == state)
      #expect(TurnState(rawValue: state) != .other(state), "\(state) is a state this build names")
    }

    turn["key"] = nil
    #expect(throws: DecodingError.self) { try decode(ConversationTurn.self, .object(turn)) }
    #expect(try decode(ServerFrame.self, .object(["frame": .string("turns_future")])) == .other(frame: "turns_future"))
  }

  /// A row as this client encodes it, read back as JSON.
  private func reencoded(_ row: TimelineEntry) throws -> JSONValue {
    try JSONDecoder().decode(JSONValue.self, from: JSONEncoder().encode(row))
  }

  @Test("a work index list a daemon omits reads empty, as the TypeScript client's normalizeTimelineMeta")
  func timelineMetaOmittedList() throws {
    let meta = try decode(TimelineMeta.self, .object(["tasks": .array([]), "plans": .array([])]))
    #expect(meta == .empty)
  }
}
