import { fileSrc } from './host';

// ceri keeps every picture an <img> or new Image() decoded, at full size, until the window
// closes. createImageBitmap's pixels go when it's closed, so a picture that is only ever drawn
// smaller is decoded that way, once, and only a copy of the size it's drawn at is kept.

export async function bitmap(path: string): Promise<ImageBitmap> {
  const response = await fetch(fileSrc(path));
  if (!response.ok) throw new Error(`can't read ${path}`);
  return createImageBitmap(await response.blob());
}
