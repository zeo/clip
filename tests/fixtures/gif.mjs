// Supply the exporter, not a file to decode. Each requested frame is already RGBA.
export async function encodeGif(gif, start, end, { fit = 0, still = false, width = 1, height = 1, pixels, onprogress } = {}) {
  let frame = 0;
  const video = {
    videoWidth: width,
    videoHeight: height,
    set src(_) { queueMicrotask(() => this.onloadeddata()); },
    set currentTime(_) { queueMicrotask(() => this.onseeked()); },
    removeAttribute() {},
    load() {}
  };
  const pen = {
    drawImage() {},
    getImageData: () => ({ data: pixels ? pixels(frame++) : [still ? 0 : (frame++ % 2) * 255, 0, 0, 255] })
  };
  const previous = globalThis.document;
  globalThis.document = { createElement: (tag) => tag === 'video' ? video : { getContext: () => pen } };
  let progress;
  try {
    const report = (pct) => {
      progress = pct;
      onprogress?.(pct);
    };
    const bytes = await gif('clip.mp4', { start, end, middle: null, fit }, report, () => false);
    return { data: Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength), progress };
  } finally {
    if (previous === undefined) delete globalThis.document;
    else globalThis.document = previous;
  }
}
