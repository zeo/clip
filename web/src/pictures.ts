import { fileSrc } from './host';

// ceri keeps every picture an <img> or new Image() decoded, at full size, until the window
// closes. createImageBitmap's pixels go when it's closed, so a picture that is only ever drawn
// smaller is decoded that way and drawn into a canvas the size it shows at.

const left = new Error('left card before decoding');

export async function bitmap(path: string, cancelled?: () => boolean): Promise<ImageBitmap> {
  const response = await fetch(fileSrc(path));
  if (!response.ok) throw new Error(`can't read ${path}`);
  const bytes = await response.blob();
  // Scrolling can retire the card while its asset is being read. Don't
  // create a full-size bitmap that the caller would just close again.
  if (cancelled?.()) throw left;
  return createImageBitmap(bytes);
}

// a canvas keeps its pixels until it's collected, and an unattached one can wait the window's whole
// life, so one made only to write a file is emptied once the file is made
export async function encode(canvas: HTMLCanvasElement, type: string, quality?: number): Promise<Blob | null> {
  try {
    return await new Promise<Blob | null>((done) => canvas.toBlob(done, type, quality));
  } finally {
    canvas.width = canvas.height = 0;
  }
}

// The source and time belong to the pixels, not to the editor that still happens to be open.
export async function saveCapturedImage<T>(
  path: string,
  at: number,
  encode: () => Promise<Uint8Array>,
  save: (image: Uint8Array, headers: { clip: string; at: string }) => Promise<T>
): Promise<T> {
  const headers = { clip: encodeURIComponent(path), at: String(at) };
  return save(await encode(), headers);
}
