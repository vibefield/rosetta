// A stored video fed to AVFoundation: an `AVURLAsset` whose bytes this client reads, by range, through its own
// `URLSession`, credential header, protocol check and origin pin. A player on a transport of its own (a tailnet
// node's netstack) can reach no address, and a credential never rides a URL, so AVFoundation is handed an address
// of the loader's own scheme (`rosetta-member://<digest>.<ext>`) and asks the loader for every byte. Each ask is
// read as sequential ranged GETs: the first of an ask small, each next one twice as large, none larger than
// `mediaChunkBytes`, so a transport that buffers a whole answer never holds more than 1 MiB, and an ask that
// AVFoundation cancels once it has what it needs has cost little.

@preconcurrency import AVFoundation
import CoreGraphics
import Foundation
import Synchronization
import UniformTypeIdentifiers

/// A stored video as AVFoundation plays it. Keep it alive while the asset is in use: the asset's loader is held
/// here, and AVFoundation holds it only weakly.
public final class PlayableMember: @unchecked Sendable {
  /// The video, at an address of the loader's own scheme. Hand it to an `AVPlayerItem` or an image generator.
  public let asset: AVURLAsset
  let loader: MemberLoader

  init(asset: AVURLAsset, loader: MemberLoader) {
    self.asset = asset
    self.loader = loader
    asset.resourceLoader.setDelegate(loader, queue: loader.queue)
  }

  deinit { loader.close() }

  /// Every byte the loader has received for this video: a host's budget, or a test's.
  public var bytesRead: Int64 { loader.bytesRead }

  /// Stop every read and refuse every later one. An ask in flight fails with `CancellationError`.
  public func cancel() {
    loader.close()
    asset.cancelLoading()
  }
}

extension RosettaClient {
  /// The most one ranged GET of a played video asks for.
  public static let mediaChunkBytes = 1024 * 1024

  /// A stored video (`video/mp4` or `video/quicktime`) as an asset AVFoundation can play and seek, read by range
  /// as it is asked. Another member is refused before any request, and so is an address on another origin. A 401
  /// `expired` calls `renew` once for that GET, which answers whether it set a fresh credential on this client; the
  /// GET is then asked again with the client's credential. A 200 to a ranged ask (a daemon that does not serve
  /// byte ranges) fails the ask.
  public func playableMember(
    _ asset: AssetRef, renew: (@Sendable () async -> Bool)? = nil
  ) throws -> PlayableMember {
    let type = try playableType(asset)
    let url = try memberURL(asset.url, of: "video")
    guard let address = URL(string: "\(memberScheme)://\(url.lastPathComponent)") else {
      throw RosettaError.request(status: 0, code: .badRequest, message: "the stored video has an unsupported address")
    }
    let loader = MemberLoader(client: self, url: url, contentType: type, renew: renew)
    return PlayableMember(asset: AVURLAsset(url: address), loader: loader)
  }

  /// A stored video's first frame, drawn on this device from a few small ranged reads (the daemon decodes no
  /// video), no larger than `maximumSize` and turned as the track says. Another member is refused before any
  /// request. When the read failed, the client's own error is thrown, not AVFoundation's.
  public func firstFrame(
    _ asset: AssetRef, maximumSize: CGSize, renew: (@Sendable () async -> Bool)? = nil
  ) async throws -> CGImage {
    let member = try playableMember(asset, renew: renew)
    defer { member.cancel() }
    let generator = AVAssetImageGenerator(asset: member.asset)
    generator.appliesPreferredTrackTransform = true
    generator.maximumSize = maximumSize
    do {
      return try await withTaskCancellationHandler {
        try await generator.image(at: .zero).image
      } onCancel: {
        member.cancel()
      }
    } catch {
      if let failure = member.loader.failure { throw failure }
      throw error
    }
  }

  /// The uniform type AVFoundation is told for a video member, or the refusal of any other member.
  private func playableType(_ asset: AssetRef) throws -> String {
    switch mediaEssence(asset.mediaType) {
    case "video/mp4": return UTType.mpeg4Movie.identifier
    case "video/quicktime": return UTType.quickTimeMovie.identifier
    default: throw RosettaError.request(status: 0, code: .badRequest, message: "the stored member is not a video")
    }
  }
}

/// The scheme of the addresses AVFoundation is handed: no transport answers it, so every byte is asked of the loader.
let memberScheme = "rosetta-member"

/// What the loader needs of one of AVFoundation's loading requests; a test hands in its own.
protocol MemberLoadingRequest: AnyObject, Sendable {
  /// The object AVFoundation names the ask by, when it cancels it.
  var identity: AnyObject { get }
  /// The content information is asked: the member's type, length and whether it can be read by range.
  var wantsInformation: Bool { get }
  /// The bytes asked: from `offset`, `length` of them, or (`toEnd`) every byte from `offset` on. Nil: none.
  var wantsData: (offset: Int64, length: Int64, toEnd: Bool)? { get }
  func inform(contentType: String, length: Int64)
  func respond(with data: Data)
  func finish()
  func fail(_ error: any Error)
}

extension MemberLoadingRequest {
  var identity: AnyObject { self }
}

/// The resource loader of one played video: each of AVFoundation's asks becomes a task that reads it by range.
final class MemberLoader: NSObject, AVAssetResourceLoaderDelegate, @unchecked Sendable {
  /// The first GET of an ask; each next one is twice as large, up to `RosettaClient.mediaChunkBytes`.
  static let firstChunkBytes: Int64 = 64 * 1024
  /// How much of an answer is gathered before it is handed to AVFoundation.
  static let pieceBytes = 64 * 1024

  let queue = DispatchQueue(label: "rosetta.member-loader")
  private let client: RosettaClient
  private let url: URL
  private let contentType: String
  private let renew: (@Sendable () async -> Bool)?
  private let state = Mutex(State())

  private struct State {
    var tasks: [ObjectIdentifier: Task<Void, Never>] = [:]
    var closed = false
    var read: Int64 = 0
    var total: Int64?
    var failure: RosettaError?
  }

  init(client: RosettaClient, url: URL, contentType: String, renew: (@Sendable () async -> Bool)?) {
    self.client = client
    self.url = url
    self.contentType = contentType
    self.renew = renew
    super.init()
  }

  var bytesRead: Int64 { state.withLock { $0.read } }
  /// The first refusal a read met, when it was the client's.
  var failure: RosettaError? { state.withLock { $0.failure } }

  // MARK: AVFoundation's side

  func resourceLoader(
    _ resourceLoader: AVAssetResourceLoader,
    shouldWaitForLoadingOfRequestedResource loadingRequest: AVAssetResourceLoadingRequest
  ) -> Bool {
    guard loadingRequest.request.url?.scheme == memberScheme else { return false }
    return begin(AVLoadingRequest(loadingRequest)) != nil
  }

  func resourceLoader(_ resourceLoader: AVAssetResourceLoader, didCancel loadingRequest: AVAssetResourceLoadingRequest) {
    withdraw(ObjectIdentifier(loadingRequest))
  }

  // MARK: The asks

  /// Start reading `request`, or nil once the loader is closed.
  @discardableResult
  func begin(_ request: any MemberLoadingRequest) -> Task<Void, Never>? {
    let id = ObjectIdentifier(request.identity)
    let task: Task<Void, Never>? = state.withLock { state in
      guard !state.closed else { return nil }
      let task = Task { [self] in await self.load(request, id) }
      state.tasks[id] = task
      return task
    }
    return task
  }

  /// The ask was cancelled by its asker: its reads stop and it is answered no more.
  func withdraw(_ id: ObjectIdentifier) {
    let task = state.withLock { $0.tasks.removeValue(forKey: id) }
    task?.cancel()
  }

  /// Stop every read; an ask in flight fails with `CancellationError`, and a later one is refused.
  func close() {
    let tasks: [Task<Void, Never>] = state.withLock { state in
      state.closed = true
      return Array(state.tasks.values)
    }
    for task in tasks { task.cancel() }
  }

  private func load(_ request: any MemberLoadingRequest, _ id: ObjectIdentifier) async {
    do {
      try await answer(request)
      if owns(id) { request.finish() }
    } catch {
      if let refusal = error as? RosettaError { state.withLock { $0.failure = $0.failure ?? refusal } }
      // An ask its asker withdrew is answered no more; one the loader stopped fails.
      if owns(id) { request.fail(error) }
    }
    _ = state.withLock { $0.tasks.removeValue(forKey: id) }
  }

  private func owns(_ id: ObjectIdentifier) -> Bool {
    state.withLock { $0.tasks[id] != nil }
  }

  private func answer(_ request: any MemberLoadingRequest) async throws {
    guard let wanted = request.wantsData else {
      guard request.wantsInformation else { return }
      // the content information alone: two bytes name the member's length
      let slice = try await get(first: 0, last: 1)
      let head = try? await RosettaClient.collect(slice.stream, upTo: 2)
      slice.stream.task.cancel()
      count(head?.count ?? 0)
      request.inform(contentType: contentType, length: slice.range.total)
      return
    }
    var offset = wanted.offset
    var end: Int64? = wanted.toEnd ? state.withLock { $0.total } : wanted.offset + wanted.length
    var chunk = Self.firstChunkBytes
    var informed = !request.wantsInformation
    while end.map({ offset < $0 }) ?? true {
      try Task.checkCancellation()
      let last = offset + chunk - 1
      let slice = try await get(first: offset, last: end.map { min(last, $0 - 1) } ?? last)
      if !informed {
        request.inform(contentType: contentType, length: slice.range.total)
        informed = true
      }
      end = min(end ?? slice.range.total, slice.range.total)
      try await deliver(slice, to: request)
      offset = (slice.range.last ?? offset) + 1
      chunk = min(chunk * 2, Int64(RosettaClient.mediaChunkBytes))
    }
  }

  /// Hand the slice's body to the asker in pieces as it arrives. Every byte received is counted, delivered or not.
  private func deliver(_ slice: RangedAnswer, to request: any MemberLoadingRequest) async throws {
    let expected = (slice.range.last ?? slice.range.first) - slice.range.first + 1
    var piece = Data()
    piece.reserveCapacity(Self.pieceBytes)
    var received: Int64 = 0
    defer { count(Int(received)) }
    do {
      for try await byte in slice.stream {
        received += 1
        guard received <= expected else {
          throw RosettaError.request(status: 206, code: nil, message: "\(slice.path) answered past its range")
        }
        piece.append(byte)
        if piece.count == Self.pieceBytes {
          try Task.checkCancellation()
          request.respond(with: piece)
          piece.removeAll(keepingCapacity: true)
        }
      }
      guard received == expected else {
        throw RosettaError.request(
          status: 206, code: nil, message: "\(slice.path) did not answer the \(expected) bytes its range names")
      }
      try Task.checkCancellation()
      if !piece.isEmpty { request.respond(with: piece) }
    } catch {
      slice.stream.task.cancel()
      throw error
    }
  }

  private func count(_ bytes: Int) {
    state.withLock { $0.read += Int64(bytes) }
  }

  /// One ranged GET, asked again once after `renew` when the grant had expired.
  private func get(first: Int64, last: Int64) async throws -> RangedAnswer {
    let slice: RangedAnswer
    do {
      slice = try await client.openRange(url, first: first, last: last)
    } catch let RosettaError.unauthorized(reason, message) where reason == .expired {
      guard let renew, await renew() else { throw RosettaError.unauthorized(reason: reason, message: message) }
      try Task.checkCancellation()
      slice = try await client.openRange(url, first: first, last: last)
    }
    state.withLock { $0.total = slice.range.total }
    return slice
  }
}

/// AVFoundation's loading request, as the loader reads it. AVFoundation takes its answers from any thread.
private final class AVLoadingRequest: MemberLoadingRequest, @unchecked Sendable {
  let request: AVAssetResourceLoadingRequest

  init(_ request: AVAssetResourceLoadingRequest) { self.request = request }

  var identity: AnyObject { request }

  var wantsInformation: Bool { request.contentInformationRequest != nil }

  var wantsData: (offset: Int64, length: Int64, toEnd: Bool)? {
    guard let data = request.dataRequest else { return nil }
    return (data.requestedOffset, Int64(data.requestedLength), data.requestsAllDataToEndOfResource)
  }

  func inform(contentType: String, length: Int64) {
    guard let information = request.contentInformationRequest else { return }
    information.contentType = contentType
    information.contentLength = length
    information.isByteRangeAccessSupported = true
  }

  func respond(with data: Data) { request.dataRequest?.respond(with: data) }
  func finish() { request.finishLoading() }
  func fail(_ error: any Error) { request.finishLoading(with: error) }
}
