// The room's gallery over the conversation view's pictures. Loaded only when
// a reader presses a picture and the host takes no press of its own: this
// module brings the file viewer's dialog and the room's sheet for it, which
// the view's own entry never imports.
import { useMemo } from "react";
import "../styles/room.css";
import { ImageGalleryDialog } from "../components/file-viewer/ImageGalleryDialog";
import type { AttachmentReader } from "../components/transcript/attachment-file-source";
import { attachmentGallery, createAttachmentGallerySource } from "../components/transcript/attachment-gallery";
import type { AttachmentFact } from "../lib/transcript";

export function ConversationGallery({ reader, fact, row, homeDir, onClose, onReceipt }: {
  readonly reader: AttachmentReader;
  readonly fact: AttachmentFact;
  readonly row: readonly AttachmentFact[];
  readonly homeDir: string | null;
  readonly onClose: () => void;
  readonly onReceipt: (message: string) => void;
}) {
  const source = useMemo(() => createAttachmentGallerySource(reader), [reader]);
  const { images, initialKey } = attachmentGallery(reader, fact, row);
  return (
    <ImageGalleryDialog images={images} initialKey={initialKey} source={source} tint={null} homeDirectory={homeDir}
      onClose={onClose} onReceipt={onReceipt} openInBrowser={null} />
  );
}
