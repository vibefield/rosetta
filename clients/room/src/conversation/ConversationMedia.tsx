// A reply's or a run's pictures and videos, as the conversation view draws
// them:
//
// - one picture, as wide as the reply up to the host's `--tr-conv-media-max`,
//   drawn from its preview rendition;
// - two or more, or pictures with videos, as the room's own rail;
// - one video with its first frame, its length and its size, played in place
//   with the element's own controls, when the host's address honours byte
//   ranges and may be asked before play (`AssetSource.mediaFirstFrame`).
//   Otherwise, or when that address fails, the room's tile, which asks for
//   nothing until the reader presses play.
//
// A press on a picture is the host's (`onOpenMedia`). With none, the room's
// gallery opens, and its code (the file viewer's dialog and its sheet) is
// loaded only then: it is never in the view's static import graph.
import { createContext, lazy, Suspense, useCallback, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { CSSProperties, ReactNode } from "react";
import type { AssetRef, AttachmentRef } from "@vibefield/rosetta-protocol";
import { fmtBytes } from "../lib/format";
import type { AttachmentFact } from "../lib/transcript";
import { readAttachments } from "../lib/transcript";
import { useParts } from "../parts-context";
import { useImageUrl } from "../components/file-viewer/image-resource";
import { Attachments } from "../components/transcript/Attachments";
import { useAttachmentReader } from "../components/transcript/attachment-file-source";
import type { AttachmentReader } from "../components/transcript/attachment-file-source";
import { VideoFace, videoAspect } from "../components/transcript/VideoTile";
import { IDLE_VIDEO, createVideoSource } from "../components/transcript/video-source";
import type { VideoSource, VideoState } from "../components/transcript/video-source";
import type { ConversationMedia, ConversationViewWords } from "./ports";

/** One medium of a reply or a run, by the row that holds it. */
export interface ConversationMediaItem { readonly timelineId: string; readonly attachment: AttachmentRef }

/** The words the media draw themselves. */
export const CONVERSATION_MEDIA_WORDS = Object.freeze({
  failed: "Could not load image",
  retry: "Retry",
  play: "Play video",
});

/** The media's lines, each whole, as the view's `words` name them. */
export type MediaLines = Pick<ConversationViewWords, "mediaFailed" | "mediaRetry" | "mediaPlay">;

export const MEDIA_LINES: MediaLines = Object.freeze({
  mediaFailed: CONVERSATION_MEDIA_WORDS.failed,
  mediaRetry: CONVERSATION_MEDIA_WORDS.retry,
  mediaPlay: CONVERSATION_MEDIA_WORDS.play,
});

/** The room's fact for one medium, keyed as the room keys a message's own. */
export function mediaFactOf(sessionId: string, item: ConversationMediaItem): AttachmentFact {
  const [fact] = readAttachments(null, [item.attachment]).attachments;
  return { ...fact!, key: `${sessionId}:${item.timelineId}:attachment:${fact!.key}` };
}

/* ── the gallery, loaded on a press ──────────────────────────────────────── */

/** Opens the room's gallery on one picture among its row's. */
export type ConversationGalleryOpener = (reader: AttachmentReader, fact: AttachmentFact, row: readonly AttachmentFact[]) => void;

const GalleryContext = createContext<ConversationGalleryOpener | null>(null);

const LazyGallery = lazy(() => import("./ConversationGallery").then((module) => ({ default: module.ConversationGallery })));

/** Where the room's gallery opens for the view's pictures; the view mounts
 * one around its rows. */
export function ConversationGalleryHost({ children, homeDir, onReceipt }: {
  readonly children: ReactNode;
  readonly homeDir: string | null;
  readonly onReceipt: (message: string) => void;
}) {
  const [shown, setShown] = useState<{ reader: AttachmentReader; fact: AttachmentFact; row: readonly AttachmentFact[] } | null>(null);
  const open = useCallback<ConversationGalleryOpener>((reader, fact, row) => setShown({ reader, fact, row }), []);
  return (
    <GalleryContext.Provider value={open}>
      {children}
      {shown !== null && (
        <Suspense fallback={null}>
          <LazyGallery {...shown} homeDir={homeDir} onReceipt={onReceipt} onClose={() => setShown(null)} />
        </Suspense>
      )}
    </GalleryContext.Provider>
  );
}

/* ── one picture ─────────────────────────────────────────────────────────── */

function OnePicture({ fact, onOpen, words }: {
  readonly fact: AttachmentFact; readonly onOpen: (fact: AttachmentFact) => void; readonly words: MediaLines;
}) {
  const reader = useAttachmentReader();
  const resource = reader.imageResource(fact);
  const [attempt, setAttempt] = useState(0);
  const [failedUrl, setFailedUrl] = useState<string | null>(null);
  const { url, pending } = useImageUrl(resource, "preview", attempt);
  const label = fact.ref?.label ?? "Image";
  const failed = !pending && (url === null || failedUrl === url);
  const style = fact.width !== null && fact.height !== null && fact.width > 0 && fact.height > 0
    ? ({ "--tr-conv-media-aspect": `${fact.width} / ${fact.height}` } as CSSProperties)
    : undefined;
  return (
    <figure className="tr-conv-media" data-count="1" data-attachment-id={fact.key} style={style}>
      {failed ? (
        <div className="tr-conv-media__missing" role="status">
          <span>{words.mediaFailed}</span>
          <button type="button" onClick={() => { setFailedUrl(null); setAttempt((value) => value + 1); }}>{words.mediaRetry}</button>
        </div>
      ) : (
        <button type="button" className="tr-conv-media__open" aria-haspopup="dialog" aria-busy={pending}
          aria-label={`Open ${label}${fact.name ? `, ${fact.name}` : ""}`} onClick={() => onOpen(fact)}>
          {url !== null && <img key={url} src={url} alt={fact.name ?? label} decoding="async" onError={() => setFailedUrl(url)} />}
        </button>
      )}
    </figure>
  );
}

/* ── one video ───────────────────────────────────────────────────────────── */

/** A length in seconds as a clock: `0:07`, `12:30`, `1:02:03`; null when the
 * element could not say (a recording that names no duration). */
export function lengthText(seconds: number | null): string | null {
  if (seconds === null || !Number.isFinite(seconds) || seconds <= 0) return null;
  const whole = Math.max(1, Math.round(seconds));
  const h = Math.floor(whole / 3600);
  const m = Math.floor((whole % 3600) / 60);
  const s = String(whole % 60).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${s}` : `${m}:${s}`;
}

function PlayGlyph() {
  return (
    <svg width="32" height="32" viewBox="0 0 28 28" fill="none" aria-hidden="true">
      <circle cx="14" cy="14" r="12.5" stroke="currentColor" strokeWidth="1.3" />
      <path d="M11.5 9.2v9.6l8-4.8z" fill="currentColor" />
    </svg>
  );
}

/** The host's address, asked at mount: a first frame, a length and a size
 * before play, and the same element plays in place. */
function FirstFrame({ fact, asset, reader, onFallback, words }: {
  readonly fact: AttachmentFact;
  readonly asset: AssetRef;
  readonly reader: AttachmentReader;
  readonly onFallback: () => void;
  readonly words: MediaLines;
}) {
  const [url, setUrl] = useState<string | null>(null);
  const [phase, setPhase] = useState<"idle" | "frame" | "ready">("idle");
  const [length, setLength] = useState<number | null>(null);
  const element = useRef<HTMLVideoElement | null>(null);
  const fallback = useRef(onFallback);
  fallback.current = onFallback;
  useEffect(() => {
    let live = true;
    let answer: ReturnType<NonNullable<AttachmentReader["mediaAssetUrl"]>> = null;
    try {
      answer = reader.mediaAssetUrl?.(asset) ?? null;
    } catch {
      answer = null;
    }
    Promise.resolve(answer).then(
      (address) => {
        if (!live) return;
        if (typeof address === "string" && address !== "") setUrl(address);
        else fallback.current();
      },
      () => {
        if (live) fallback.current();
      },
    );
    return () => {
      live = false;
    };
  }, [asset.digest, reader]);
  const name = fact.name?.trim() || fact.ref?.label || "Video";
  const facts = [name, lengthText(length), fact.byteLen === null ? null : fmtBytes(fact.byteLen)].filter(Boolean).join(" · ");
  const style = { "--tr-video-aspect": videoAspect(fact.width, fact.height).toFixed(4) } as CSSProperties;
  const play = () => {
    const video = element.current;
    if (video === null) return;
    setPhase("ready");
    video.play().catch(() => fallback.current());
  };
  return (
    <figure className="tr-conv-video" data-video={phase} data-attachment-id={fact.key} style={style}>
      <div className="tr-conv-video__stage">
        {url !== null && (
          <video ref={element} src={`${url}#t=0.001`} preload="metadata" playsInline controls={phase === "ready"}
            aria-label={name}
            onLoadedMetadata={(event) => setLength(event.currentTarget.duration)}
            onLoadedData={() => setPhase((now) => (now === "idle" ? "frame" : now))}
            onError={() => fallback.current()} />
        )}
        {phase !== "ready" && (
          <button type="button" className="tr-conv-video__play" aria-label={`${words.mediaPlay}, ${facts}`}
            aria-busy={phase === "idle"} onClick={play}>
            <PlayGlyph />
          </button>
        )}
      </div>
      <figcaption className="tr-conv-video__facts">{facts}</figcaption>
    </figure>
  );
}

/** The room's tile over its own load: nothing is asked until play. */
function Tile({ fact, asset, reader }: { readonly fact: AttachmentFact; readonly asset: AssetRef | null; readonly reader: AttachmentReader }) {
  const [state, setState] = useState<VideoState>(IDLE_VIDEO);
  const source = useRef<VideoSource | null>(null);
  const target = useRef<HTMLElement | null>(null);
  const restoreFocus = useRef(false);
  useEffect(() => () => {
    source.current?.dispose();
    source.current = null;
    setState(IDLE_VIDEO);
  }, [asset?.digest, reader]);
  useLayoutEffect(() => {
    if (!restoreFocus.current) return;
    restoreFocus.current = false;
    target.current?.focus({ preventScroll: true });
  }, [state]);
  const play = () => {
    if (asset === null) return;
    restoreFocus.current = true;
    source.current ??= createVideoSource(asset, {
      mediaAssetUrl: reader.mediaAssetUrl,
      readAsset: reader.readAsset,
      createObjectURL: (bytes, mediaType) => URL.createObjectURL(new Blob([bytes as BlobPart], { type: mediaType })),
      revokeObjectURL: (url) => URL.revokeObjectURL(url),
      onChange: setState,
    });
    source.current.play();
  };
  const playable = asset !== null;
  const phase = !playable ? "uncaptured" : state.phase === "loading" ? "idle" : state.phase;
  return (
    <figure className="tr-conv-video" data-video={phase} data-attachment-id={fact.key}>
      <VideoFace fact={fact} index={0} playable={playable} state={state} onPlay={play}
        onElementError={(url) => source.current?.elementFailed(url)}
        focusRef={(element) => { target.current = element; }} />
    </figure>
  );
}

function OneVideo({ fact, words }: { readonly fact: AttachmentFact; readonly words: MediaLines }) {
  const reader = useAttachmentReader();
  const { assets } = useParts();
  const asset = reader.videoAsset(fact);
  const early = asset !== null && assets.mediaFirstFrame === true && reader.mediaAssetUrl !== undefined;
  // A first frame needs the host's address; one that fails, or a host that
  // answers none, is the tile from then on.
  const [tile, setTile] = useState(false);
  if (!early || tile || asset === null) return <Tile fact={fact} asset={asset} reader={reader} />;
  return <FirstFrame fact={fact} asset={asset} reader={reader} onFallback={() => setTile(true)} words={words} />;
}

/* ── the media of one reply or run ───────────────────────────────────────── */

export interface ConversationMediaListProps {
  readonly sessionId: string;
  readonly items: readonly ConversationMediaItem[];
  readonly onOpenMedia?: ((media: ConversationMedia) => void) | undefined;
  /** The lines a picture or a video draws itself; rosetta's own when absent. */
  readonly words?: MediaLines;
}

/** A press on one of `items`' pictures: the host's, else the room's gallery. */
function useMediaOpener(sessionId: string, items: readonly ConversationMediaItem[], facts: readonly AttachmentFact[],
  onOpenMedia: ((media: ConversationMedia) => void) | undefined) {
  const reader = useAttachmentReader();
  const gallery = useContext(GalleryContext);
  return {
    reader,
    open(fact: AttachmentFact, row: readonly AttachmentFact[] = facts) {
      const item = items[facts.findIndex((each) => each.key === fact.key)];
      if (onOpenMedia !== undefined) {
        if (item !== undefined) onOpenMedia({ sessionId, timelineId: item.timelineId, attachment: item.attachment });
        return;
      }
      if (fact.kind === "image" && reader.canOpen(fact)) gallery?.(reader, fact, row);
    },
  };
}

/** Always the room's rail, however many: a prompt's own pictures. */
export function ConversationMediaRail({ sessionId, items, onOpenMedia }: ConversationMediaListProps) {
  const facts = items.map((item) => mediaFactOf(sessionId, item));
  const { open } = useMediaOpener(sessionId, items, facts, onOpenMedia);
  return facts.length === 0 ? null : <Attachments facts={facts} onOpenAttachment={open} />;
}

/** Draws nothing for no media. */
export function ConversationMediaList({ sessionId, items, onOpenMedia, words = MEDIA_LINES }: ConversationMediaListProps) {
  const facts = items.map((item) => mediaFactOf(sessionId, item));
  const { reader, open } = useMediaOpener(sessionId, items, facts, onOpenMedia);
  if (items.length === 0) return null;
  const [only] = facts;
  if (facts.length === 1 && only !== undefined) {
    if (only.kind === "image" && reader.imageResource(only) !== null) {
      return <OnePicture fact={only} onOpen={(fact) => open(fact)} words={words} />;
    }
    if (only.kind === "video") return <OneVideo fact={only} words={words} />;
  }
  return (
    <figure className="tr-conv-media" data-count={facts.length}>
      <Attachments facts={facts} onOpenAttachment={open} />
    </figure>
  );
}
