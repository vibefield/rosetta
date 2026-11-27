// A stored member read by byte range. The daemon answers one `bytes=` range
// of a member from its file, and its cases are shared with every client in
// crates/server/tests/fixtures/ranges.json. RosettaClient's `readAssetRange`
// and `mediaAssetUrl` read and address members with these.

/** The most one ranged read asks for: 16 MiB. */
export const MAX_RANGE_BYTES = 16 * 1024 * 1024;

/** One byte range of a stored member, as the daemon sent it. */
export interface AssetRange {
  bytes: Uint8Array;
  start: number;
  /** Inclusive. */
  end: number;
  /** The member's whole length. */
  total: number;
  mediaType: string;
  /** The member's strong ETag, quotes included, as the daemon sent it. */
  etag: string | null;
}

/**
 * A `Content-Range` value: the bytes a 206 sent and the member's length, or
 * the length alone, as a 416 states it. Null for anything else, a range that
 * does not fit its length or an unknown length included.
 */
export function parseContentRange(
  value: string,
): { start: number; end: number; total: number } | { unsatisfied: true; total: number } | null {
  const match = /^bytes (?:(\d+)-(\d+)|\*)\/(\d+)$/i.exec(value.trim());
  if (match === null) return null;
  const total = Number(match[3]);
  if (!Number.isSafeInteger(total)) return null;
  if (match[1] === undefined || match[2] === undefined) return { unsatisfied: true, total };
  const start = Number(match[1]);
  const end = Number(match[2]);
  if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || start > end || end >= total) return null;
  return { start, end, total };
}
