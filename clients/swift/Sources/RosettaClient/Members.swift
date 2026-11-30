// A stored member read by byte range: the asset route's `Range` answers (docs/AUTH.md §5.4 for who may read one;
// `crates/server/tests/fixtures/ranges.json` for how it answers), under the client's request rules. A 64 MiB video is
// read a slice at a time, and a 200 to a ranged ask is a daemon that does not serve ranges: it is refused before its
// body is read, never taken whole.

import Foundation

/// A slice of a stored member, as the daemon answered it.
public struct MemberBytes: Sendable, Hashable {
  public var bytes: Data
  /// Where the slice starts in the member.
  public var offset: Int64
  /// The member's whole length.
  public var total: Int64
  public var contentType: String
  /// The answer's validator: the member's digest, quoted.
  public var etag: String?

  public init(bytes: Data, offset: Int64, total: Int64, contentType: String, etag: String?) {
    self.bytes = bytes
    self.offset = offset
    self.total = total
    self.contentType = contentType
    self.etag = etag
  }
}

/// A `Content-Range` value of the `bytes` unit: `bytes first-last/total`, or `bytes */total` (a range that met no
/// byte: `last` is nil and `first` is 0). A value of another unit, an unknown total or a range that is not inside
/// the total reads nil.
public struct ContentRange: Sendable, Hashable {
  public var first: Int64
  public var last: Int64?
  public var total: Int64

  public init?(_ header: String) {
    let value = header.trimmingCharacters(in: .whitespaces)
    guard let space = value.firstIndex(of: " "), value[..<space].lowercased() == "bytes" else { return nil }
    let rest = value[value.index(after: space)...]
    let halves = rest.split(separator: "/", maxSplits: 1, omittingEmptySubsequences: false)
    guard halves.count == 2, let total = Self.number(halves[1]) else { return nil }
    if halves[0] == "*" {
      self.init(first: 0, last: nil, total: total)
      return
    }
    let ends = halves[0].split(separator: "-", maxSplits: 1, omittingEmptySubsequences: false)
    guard ends.count == 2, let first = Self.number(ends[0]), let last = Self.number(ends[1]), first <= last,
      last < total
    else { return nil }
    self.init(first: first, last: last, total: total)
  }

  init(first: Int64, last: Int64?, total: Int64) {
    self.first = first
    self.last = last
    self.total = total
  }

  /// A count of decimal digits only: no sign, no space.
  private static func number(_ text: Substring) -> Int64? {
    guard !text.isEmpty, text.allSatisfy({ $0.isASCII && $0.isNumber }) else { return nil }
    return Int64(text)
  }
}

extension RosettaClient {
  /// The most one `readMember` holds, unless the caller names another bound.
  public static let defaultRangeBytes = 4 * 1024 * 1024

  /// The bytes of `range` of a stored member, whatever its type. `range` is half-open, as Swift counts, and is sent
  /// as `Range: bytes=<lower>-<upper - 1>`; the daemon clamps an end past the member's, so the answer may be shorter
  /// than the ask, never longer. An ask wider than `maxBytes` throws `RosettaError.tooLarge` before any request. The
  /// member's address must be on the client's own origin. A 200 (a daemon that does not serve byte ranges) is refused
  /// without its body; a 416 (a range past the end) is the daemon's `bad_request`.
  public func readMember(
    _ asset: AssetRef, range: Range<Int64>, maxBytes: Int = RosettaClient.defaultRangeBytes
  ) async throws -> MemberBytes {
    guard range.lowerBound >= 0, !range.isEmpty else {
      throw RosettaError.request(status: 0, code: .badRequest, message: "the member range \(range) holds no byte")
    }
    let width = range.upperBound - range.lowerBound
    guard width <= Int64(maxBytes) else { throw tooLarge(width, maxBytes, "the member range") }
    let url = try memberURL(asset.url, of: "member")
    let slice = try await openRange(url, first: range.lowerBound, last: range.upperBound - 1)
    do {
      let length = slice.range.last.map { $0 - slice.range.first + 1 } ?? 0
      if let stated = slice.http.value(forHTTPHeaderField: "content-length"), let declared = Int64(stated),
        declared != length
      {
        throw RosettaError.request(
          status: 206, code: nil, message: "\(slice.path) stated \(declared) bytes for a range of \(length)")
      }
      guard let data = try await RosettaClient.collect(slice.stream, upTo: Int(length)), Int64(data.count) == length
      else {
        throw RosettaError.request(
          status: 206, code: nil, message: "\(slice.path) did not answer the \(length) bytes its range names")
      }
      return MemberBytes(
        bytes: data, offset: slice.range.first, total: slice.range.total,
        contentType: slice.http.value(forHTTPHeaderField: "content-type") ?? "",
        etag: slice.http.value(forHTTPHeaderField: "etag"))
    } catch {
      slice.stream.task.cancel()
      throw error
    }
  }

  /// One ranged GET of `first...last` of the member at `url`, admitted under the request rules and held to the
  /// range rules: a 206 whose `Content-Range` starts at `first` and ends at `last`, or at the member's last byte
  /// when `last` is past it. Anything else is refused and its transfer cancelled. The body is the caller's.
  func openRange(_ url: URL, first: Int64, last: Int64) async throws -> RangedAnswer {
    let path = said(url)
    let (stream, http) = try await self.stream(url, said: path, headers: ["range": "bytes=\(first)-\(last)"])
    guard http.statusCode == 206 else {
      stream.task.cancel()
      if http.statusCode == 200 {
        throw RosettaError.request(status: 200, code: nil, message: "\(path) does not serve byte ranges")
      }
      throw RosettaError.request(status: http.statusCode, code: nil, message: "\(path) answered no byte range")
    }
    let stated = http.value(forHTTPHeaderField: "content-range")
    guard let stated, let range = ContentRange(stated), let end = range.last, range.first == first, end <= last,
      end == last || end == range.total - 1
    else {
      stream.task.cancel()
      throw RosettaError.request(
        status: 206, code: nil,
        message: "\(path) answered \(stated ?? "no Content-Range") to bytes=\(first)-\(last)")
    }
    return RangedAnswer(stream: stream, http: http, range: range, path: path)
  }
}

/// A 206 the range rules admitted, its body not yet read.
struct RangedAnswer {
  let stream: URLSession.AsyncBytes
  let http: HTTPURLResponse
  let range: ContentRange
  /// How the request is named in an error.
  let path: String
}
