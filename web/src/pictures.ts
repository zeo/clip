import { fileSrc } from './host';

// ceri keeps every picture an <img> or new Image() decoded, at full size, until the window
// closes. createImageBitmap's pixels go when it's closed, so a picture that is only ever drawn
// smaller is decoded that way, once, and only a copy of the size it's drawn at is kept.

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

const made = new Map<string, string>();
const making = new Map<string, Promise<string>>();

// the picture at `path` scaled to `width` device pixels, as an address an <img> can show; the
// file itself when it's no wider than that or can't be read this way
export function smaller(path: string, width: number): Promise<string> {
  const key = `${width} ${path}`;
  const done = made.get(key);
  if (done) return Promise.resolve(done);
  let pending = making.get(key);
  if (!pending) {
    pending = shrink(path, width)
      .catch(() => fileSrc(path))
      .then((src) => {
        made.set(key, src);
        making.delete(key);
        return src;
      });
    making.set(key, pending);
  }
  return pending;
}

// what smaller(path, width) already gave, so a card shown again draws without waiting a frame
export function madeSmaller(path: string, width: number): string | undefined {
  return made.get(`${width} ${path}`);
}

async function shrink(path: string, width: number): Promise<string> {
  const picture = await bitmap(path);
  try {
    if (picture.width <= width) return fileSrc(path);
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = Math.max(1, Math.round((picture.height * width) / picture.width));
    const context = canvas.getContext('2d');
    if (!context) throw new Error('no canvas');
    // a mipmapped draw, as the page itself shrinks a picture
    context.imageSmoothingQuality = 'high';
    context.drawImage(picture, 0, 0, canvas.width, canvas.height);
    // a photo stays a JPEG; anything else may have transparency, which a JPEG would fill with black
    const type = /\.jpe?g$/i.test(path) ? 'image/jpeg' : 'image/png';
    const blob = await encode(canvas, type, 0.92);
    if (!blob) throw new Error('no copy');
    return URL.createObjectURL(blob);
  } finally {
    picture.close();
  }
}
