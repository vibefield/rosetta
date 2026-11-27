# RosettaClient (Swift)

The Swift client of the daemon API, for a reader that is not a browser or Node: a phone reading one session's
recorded history and its live tail. It is the TypeScript client's session half (`clients/ts/client.ts`), ported rule
for rule.

## Package shape

- The manifest is the repository's root `Package.swift`. SwiftPM resolves a package by its repository, so a consumer
  pins a release tag of this repository, as npm consumers pin `@vibefield/rosetta-protocol`'s published version.
- One library product, `RosettaClient`, for iOS 18 and macOS 15. It has no dependencies.
- Sources are under `clients/swift/Sources/RosettaClient`, and tests under `clients/swift/Tests/RosettaClientTests`.

## What it reads

- `RosettaClient(baseURL:session:credential:sockets:requestTimeout:notificationInterval:)`. The `URLSession` is
  injected: a consumer whose network lives in-process (a tailnet node's netstack) hands in its own, and every request
  and WebSocket rides it.
- `session(_:)`, `timeline(_:limit:cursor:)` and `timelineEntry(_:timelineId:)`: the routes a grant opens
  (docs/AUTH.md).
- `subscribeSession(_:handlers:)`, the live timeline:
  - a snapshot at a stamp;
  - mutations keyed by `timeline_id`, patches into earlier rows included;
  - `resync` barriers;
  - a reconnect on the backoff (500 ms doubling to 10 s) that resumes from the stamp;
  - `fetchPage`, `reveal` and `loadEntry`, under the subscription's generation.
- A row's stored members (`/api/assets/{name}`, which any live read grant opens: docs/AUTH.md §5.4). A consumer
  reads one out of a row's JSON with `AssetRef(_:)`.
  - `imageAssetURL(_:variant:)` is the TypeScript client's `imageAssetUrl`, rule for rule. A WebP bundle is asked at
    its sized member's own address, and `full` at the asset's. A recorded original, or a bundle missing the variant,
    is asked through `?image=<variant>&v=1`. The variants are `full`, `rail`, `tile`, `tile2x` and `preview`.
  - `image(_:variant:maxBytes:)` reads that address and returns the bytes, never decoded, with their content type
    and the answer's `ETag` when it carried one. Every answer is a WebP the daemon encoded; anything else is refused
    before its body is read.
  - `readTextAsset(_:maxBytes:)` reads an oversized-text member (plain text or a canonical document) as a string.
  - A member's address must be http(s) on the client's own origin, so a row cannot send the credential elsewhere.
- `command(_:timelineId:maxBytes:)`: a command body the timeline deliberately omitted, recovered when its
  disclosure is opened.
- A stored member by byte range (the asset route's `Range` answers; `crates/server/tests/fixtures/ranges.json`
  holds every case):
  - `readMember(_:range:maxBytes:)` reads `range` of any member as `MemberBytes` (the bytes, where they start, the
    member's whole length, the content type and the `ETag`). `range` is half-open and is sent as one
    `Range: bytes=a-b`. The daemon clamps an end past the member's, so a slice may be shorter than its ask, never
    longer. An ask wider than `maxBytes` (4 MiB unless the caller says) is refused before any request. A 206 whose
    `Content-Range` is not the ask's is refused, a 416 is the daemon's `bad_request`, and a 200 is a daemon that
    does not serve byte ranges: refused without its body.
  - `ContentRange(_:)` parses a `Content-Range` value: `bytes a-b/total`, or `bytes */total` (no byte met: `last`
    nil).
  - `playableMember(_:renew:)` hands AVFoundation a stored video (`video/mp4` or `video/quicktime`) as an
    `AVURLAsset` it can play and seek. Its address is of the loader's own scheme, `rosetta-member://<digest>.<ext>`,
    so AVFoundation asks the loader for every byte, and the loader reads them through this client's `URLSession`,
    credential header, protocol check and origin pin. Each of AVFoundation's asks is read as sequential ranged GETs:
    the first 64 KiB, each next one twice as large, none over `mediaChunkBytes` (1 MiB). A transport that buffers a
    whole answer never holds more than 1 MiB, and an ask AVFoundation cancels once it has what it needs has cost
    little. Keep the `PlayableMember` alive while the asset is in use (AVFoundation holds its loader weakly);
    `bytesRead` counts every byte received, and `cancel()` stops every read.
  - `firstFrame(_:maximumSize:renew:)` draws a video's first frame on the device, from those ranged reads: the daemon
    decodes no video. The first frame of a 64 MiB video costs a few small reads, under 1 MiB in all when its index
    is at its front.
  - Both refuse any member that is not a video before any request. A 401 `expired` calls `renew` once for that GET;
    `renew` answers whether it set a fresh credential on this client, and the GET is then asked again with it.
  - The credential is a header, never part of an address: AVFoundation is never given an address it could fetch
    itself.
- The three reads above are bounded: 32 MiB for an image, 4 MiB for text and a command, unless `maxBytes` says
  otherwise. The answer's headers are judged first, then its `Content-Length` when it states one, then its counted
  body when it does not; past the bound the transfer is cancelled and `RosettaError.tooLarge` carries the size the
  member or the answer stated (nil when none was). `readTextAsset` also refuses by the member's own `byte_len`
  before any request. A read is cancelled with its task.
- Credentials, as in the TypeScript client: `.bearer` or `.grant`, as the `Authorization` header and as the
  WebSocket subprotocol pair. `setCredential(_:)` replaces one for later requests and reconnects. Minting stays in
  Node (`clients/ts/grants.ts`).
- Every answer's `x-rosetta-protocol-version` is checked, and so is every hello's `protocol_version`. A 401 names its
  reason (`x-rosetta-auth`). A rewritten session's cursor is `RosettaError.cursorExpired`. Redirects are refused.

## The wire types

The types are hand-written over `crates/protocol`.
- They are strict where the subscribe protocol keys: a row's `timeline_id`, `session_id` and `ordinal`, a stamp, a
  frame's and a mutation's tag.
- They are whole JSON everywhere else. A row's body, usage, tool and every field a newer daemon adds pass through as
  sent.
- No agent data is parsed here (iron rule 6): rows are the daemon's projection, and the consumer reads them.

They are held to the Rust types by the crate's own wire golden, `crates/protocol/tests/golden/wire.json`, which
`WireGoldenTests` reads. Every frame, mutation, page and row the golden pins must decode here, a row must re-encode to
the object the daemon sent, and `Rosetta.protocolVersion` must be the crate's `PROTOCOL_VERSION`. A wire change that
refreshes the golden therefore reaches this client's tests in the same commit.

## Where it differs from the TypeScript client

- It covers the session subscription alone. The meta and collaboration subscriptions, search and the ingestion
  controls are not ported, and their frames and mutations decode as `.other`.
- It says `syncing` at the daemon's hello. A URLSession WebSocket reports no open without a delegate, and the hello
  is the first thing an open socket hears.
- Its state is the main actor's, as the TypeScript client's is its one thread's, and its handlers are called there.
- Rows that share an ordinal are ordered by `timeline_id`'s code points, not `localeCompare`.
- It reads an image itself. The TypeScript client hands a browser the address; a consumer whose network lives
  in-process has no loader that can reach it. It sends no `If-None-Match`: a sized member's own address answers
  with no `ETag`, and both kinds of address are immutable, so an image is cached by its asset's digest and variant.
- `readTextAsset` is bounded and reads text members only. `readAsset` (any member's raw bytes, whole in memory),
  `readFileTarget` and `imageFileTargetUrl` (the recorded-file route, which needs the `files` scope) are not ported.
- It feeds a video to the player itself. The TypeScript client hands a browser the member's address and the host
  adds the credential header; a player on an in-process transport can reach no address, and a credential never
  rides one, so this client reads the bytes by range for AVFoundation. Its first frame is drawn here for the same
  reason.

## Tests

```sh
swift test
```

Run from the repository root (`swift test --filter RosettaClientTests` to name it). The tests read the golden and
the asset route's range cases from the checkout, so they run where the repository is. The member tests play a
committed synthetic video, `clients/swift/Tests/RosettaClientTests/Fixtures/frames.mp4` (ten 16×16 frames of one
colour each, H.264, its index at its front), through AVFoundation; `ROSETTA_WRITE_FIXTURES=1 swift test --filter
FixtureVideoTests/write` writes it again with AVFoundation's own writer.
