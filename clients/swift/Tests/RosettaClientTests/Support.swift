// The tests' instruments: the Rust crate's wire golden (`crates/protocol/tests/golden/wire.json`, the serialized JSON
// of every wire type, pinned on the Rust side), the asset route's byte-range cases, a scripted socket, an HTTP stub
// (which also answers a stored member by range, as the route does) and a wait.

import Foundation
import Synchronization
import Testing

@testable import RosettaClient

// MARK: The wire golden

/// The golden, read where the Rust test writes it: this file is clients/swift/Tests/RosettaClientTests/Support.swift.
let wireGolden: JSONValue = {
  var root = URL(fileURLWithPath: #filePath)
  for _ in 0..<5 { root.deleteLastPathComponent() }
  let url = root.appendingPathComponent("crates/protocol/tests/golden/wire.json")
  do {
    return try JSONDecoder().decode(JSONValue.self, from: Data(contentsOf: url))
  } catch {
    fatalError("the wire golden at \(url.path) does not read: \(error)")
  }
}()

/// A file of the repository, found as the golden is: `relative` to the repository's root.
func repositoryFile(_ relative: String) -> URL {
  var root = URL(fileURLWithPath: #filePath)
  for _ in 0..<5 { root.deleteLastPathComponent() }
  return root.appendingPathComponent(relative)
}

/// The asset route's byte-range cases, read where the Rust route tests read them.
let rangesFixture: JSONValue = {
  let url = repositoryFile("crates/server/tests/fixtures/ranges.json")
  do {
    return try JSONDecoder().decode(JSONValue.self, from: Data(contentsOf: url))
  } catch {
    fatalError("the range cases at \(url.path) do not read: \(error)")
  }
}()

func golden(_ key: String) -> JSONValue {
  guard let value = wireGolden[key] else { fatalError("the wire golden has no \(key)") }
  return value
}

/// The golden's frame tagged `frame`.
func goldenFrame(_ frame: String) -> JSONValue {
  guard let found = golden("frames").arrayValue?.first(where: { $0["frame"] == .string(frame) }) else {
    fatalError("the wire golden has no \(frame) frame")
  }
  return found
}

/// The golden's mutations tagged `type`, in order.
func goldenMutations(_ type: String) -> [JSONValue] {
  golden("mutations").arrayValue?.filter { $0["type"] == .string(type) } ?? []
}

func text(_ value: JSONValue) -> String {
  String(decoding: try! JSONEncoder().encode(value), as: UTF8.self)
}

func decode<T: Decodable>(_ type: T.Type, _ value: JSONValue) throws -> T {
  try JSONDecoder().decode(type, from: JSONEncoder().encode(value))
}

/// A mutation frame carrying `mutation` at `stamp`.
func mutationFrame(_ mutation: JSONValue, epoch: Int64 = 9, seq: Int64) -> String {
  text(
    .object([
      "frame": .string("mutation"), "stamp": .object(["epoch": .int(epoch), "seq": .int(seq)]), "mutation": mutation,
    ]))
}

// MARK: A scripted socket

final class ScriptedSocket: RosettaSocket {
  private struct State {
    var queue: [String] = []
    var waiter: CheckedContinuation<String, any Error>?
    var closed = false
  }
  private let state = Mutex(State())

  func receive() async throws -> String {
    try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<String, any Error>) in
      let ready: Result<String, any Error>? = state.withLock { state in
        if !state.queue.isEmpty { return .success(state.queue.removeFirst()) }
        if state.closed { return .failure(CancellationError()) }
        state.waiter = continuation
        return nil
      }
      if let ready { continuation.resume(with: ready) }
    }
  }

  /// The daemon sends `frame`.
  func deliver(_ frame: String) {
    let waiter: CheckedContinuation<String, any Error>? = state.withLock { state in
      if let waiter = state.waiter {
        state.waiter = nil
        return waiter
      }
      state.queue.append(frame)
      return nil
    }
    waiter?.resume(returning: frame)
  }

  func close() {
    let waiter = state.withLock { state in
      state.closed = true
      let waiter = state.waiter
      state.waiter = nil
      return waiter
    }
    waiter?.resume(throwing: CancellationError())
  }

  var isClosed: Bool { state.withLock { $0.closed } }
}

final class ScriptedSockets: RosettaSocketFactory {
  struct Dial: Sendable {
    let url: URL
    let protocols: [String]
    let socket: ScriptedSocket
  }
  private let opened = Mutex<[Dial]>([])

  func open(url: URL, protocols: [String]) -> any RosettaSocket {
    let socket = ScriptedSocket()
    opened.withLock { $0.append(Dial(url: url, protocols: protocols, socket: socket)) }
    return socket
  }

  var dials: [Dial] { opened.withLock { $0 } }
  var latest: ScriptedSocket? { dials.last?.socket }
}

// MARK: An HTTP stub

/// Answers every request of a session built by `StubHTTP.session()`. One stub at a time: the suites that use it are
/// serialized.
final class StubHTTP: URLProtocol, @unchecked Sendable {
  struct Answer: Sendable {
    var status: Int
    var headers: [String: String]
    var body: Data
    /// An answer that never comes: the request is recorded and nothing is delivered.
    var stalls = false
  }
  nonisolated(unsafe) static var answer: @Sendable (URLRequest) -> Answer = { _ in Answer(status: 500, headers: [:], body: Data()) }
  static let requests = Mutex<[URLRequest]>([])
  /// Every body byte the stub has answered since the last `session()`: what the transport carried.
  static let served = Mutex<Int64>(0)

  static func session() -> URLSession {
    requests.withLock { $0.removeAll() }
    served.withLock { $0 = 0 }
    let configuration = URLSessionConfiguration.ephemeral
    configuration.protocolClasses = [StubHTTP.self]
    return URLSession(configuration: configuration)
  }

  /// An answer with this protocol's version header.
  static func json(_ status: Int, _ body: JSONValue, headers: [String: String] = [:]) -> Answer {
    var all = ["content-type": "application/json", Rosetta.protocolVersionHeader: String(Rosetta.protocolVersion)]
    all.merge(headers) { _, given in given }
    return Answer(status: status, headers: all, body: try! JSONEncoder().encode(body))
  }

  /// An answer of bytes with this protocol's version header.
  static func bytes(_ body: Data, contentType: String, headers: [String: String] = [:]) -> Answer {
    var all = ["content-type": contentType, Rosetta.protocolVersionHeader: String(Rosetta.protocolVersion)]
    all.merge(headers) { _, given in given }
    return Answer(status: 200, headers: all, body: body)
  }

  override class func canInit(with request: URLRequest) -> Bool { true }
  override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

  /// A stored member as the asset route answers it (`crates/server/tests/fixtures/ranges.json`, which the Rust route
  /// tests read): one `bytes=` range is a 206 of its slice, a range past the end a 416, and several ranges, another
  /// unit or a malformed range the whole member, 200.
  static func ranged(
    _ member: Data, _ request: URLRequest, contentType: String = "video/mp4", etag: String? = "\"member\""
  ) -> Answer {
    let total = Int64(member.count)
    var headers = [
      "content-type": contentType, "accept-ranges": "bytes", "cache-control": "private, max-age=31536000, immutable",
      Rosetta.protocolVersionHeader: String(Rosetta.protocolVersion),
    ]
    if let etag { headers["etag"] = etag }
    switch byteRange(request.value(forHTTPHeaderField: "range"), total: total) {
    case .whole:
      headers["content-length"] = String(total)
      return Answer(status: 200, headers: headers, body: member)
    case .unsatisfiable:
      let error: JSONValue = .object(["code": .string("bad_request"), "message": .string("range not satisfiable")])
      let body = try! JSONEncoder().encode(JSONValue.object(["error": error]))
      headers["content-type"] = "application/json"
      headers["content-range"] = "bytes */\(total)"
      headers["content-length"] = String(body.count)
      return Answer(status: 416, headers: headers, body: body)
    case .part(let first, let last):
      headers["content-range"] = "bytes \(first)-\(last)/\(total)"
      headers["content-length"] = String(last - first + 1)
      return Answer(status: 206, headers: headers, body: member.subdata(in: Int(first)..<Int(last + 1)))
    }
  }

  enum ByteRange: Equatable {
    case whole, unsatisfiable
    case part(Int64, Int64)
  }

  /// RFC 9110 §14 as the route reads it: `a-b`, `a-` and the suffix `-n`, an end past the member clamped.
  static func byteRange(_ header: String?, total: Int64) -> ByteRange {
    guard let header, header.hasPrefix("bytes="), !header.contains(",") else { return .whole }
    let ends = header.dropFirst("bytes=".count).split(separator: "-", maxSplits: 1, omittingEmptySubsequences: false)
    guard ends.count == 2 else { return .whole }
    if ends[0].isEmpty {
      guard let suffix = Int64(ends[1]) else { return .whole }
      return suffix == 0 || total == 0 ? .unsatisfiable : .part(max(0, total - suffix), total - 1)
    }
    guard let first = Int64(ends[0]) else { return .whole }
    var last = Int64.max
    if !ends[1].isEmpty {
      guard let end = Int64(ends[1]), end >= first else { return .whole }
      last = end
    }
    return first >= total ? .unsatisfiable : .part(first, min(last, total - 1))
  }

  override func startLoading() {
    Self.requests.withLock { $0.append(request) }
    let answer = Self.answer(request)
    if answer.stalls { return }
    Self.served.withLock { $0 += Int64(answer.body.count) }
    let response = HTTPURLResponse(
      url: request.url!, statusCode: answer.status, httpVersion: "HTTP/1.1", headerFields: answer.headers)!
    client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
    client?.urlProtocol(self, didLoad: answer.body)
    client?.urlProtocolDidFinishLoading(self)
  }

  override func stopLoading() {}
}

// MARK: Waiting

struct WaitTimeout: Error, CustomStringConvertible {
  let description: String
}

@MainActor
func waitUntil(_ what: String, timeout: Duration = .seconds(5), _ condition: @MainActor () -> Bool) async throws {
  let clock = ContinuousClock()
  let deadline = clock.now + timeout
  while !condition() {
    if clock.now >= deadline { throw WaitTimeout(description: "not within \(timeout): \(what)") }
    try await Task.sleep(for: .milliseconds(5))
  }
}
