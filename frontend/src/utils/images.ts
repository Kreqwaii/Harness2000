import type { ComposerImage } from '../types';

const PASSTHROUGH_IMAGE_MIMES = new Set([
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/gif',
]);

const EXT_TO_MIME: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  webp: 'image/webp',
  gif: 'image/gif',
  bmp: 'image/bmp',
  avif: 'image/avif',
  tif: 'image/tiff',
  tiff: 'image/tiff',
  ico: 'image/x-icon',
  svg: 'image/svg+xml',
};

function createLocalImageId(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID();
  }
  return `img_${Date.now()}_${Math.random().toString(36).slice(2, 10)}`;
}

function inferMimeType(file: File): string {
  const raw = file.type.trim().toLowerCase();
  if (raw === 'image/jpg') return 'image/jpeg';
  if (raw.startsWith('image/')) return raw;

  const dotIdx = file.name.lastIndexOf('.');
  if (dotIdx !== -1) {
    const ext = file.name.slice(dotIdx + 1).toLowerCase();
    if (ext in EXT_TO_MIME) {
      return EXT_TO_MIME[ext];
    }
  }
  return '';
}

export function isImageFile(file: File): boolean {
  return inferMimeType(file).startsWith('image/');
}

export function dataTransferHasFiles(dt: DataTransfer | null | undefined): boolean {
  if (!dt) return false;
  if (dt.files && dt.files.length > 0) return true;
  if (dt.types) {
    for (let i = 0; i < dt.types.length; i += 1) {
      if (dt.types[i] === 'Files') return true;
    }
  }
  return false;
}

export function extractImageFilesFromDataTransfer(dt: DataTransfer | null | undefined): {
  imageFiles: File[];
  totalFileCount: number;
} {
  if (!dt) return { imageFiles: [], totalFileCount: 0 };

  const collected: File[] = [];
  let totalFileCount = 0;

  if (dt.items && dt.items.length > 0) {
    for (let i = 0; i < dt.items.length; i += 1) {
      const item = dt.items[i];
      if (item.kind !== 'file') continue;
      totalFileCount += 1;
      const file = item.getAsFile();
      if (file && isImageFile(file)) {
        collected.push(file);
      }
    }
  }

  if (collected.length === 0 && dt.files && dt.files.length > 0) {
    totalFileCount = Math.max(totalFileCount, dt.files.length);
    for (let i = 0; i < dt.files.length; i += 1) {
      const file = dt.files[i];
      if (isImageFile(file)) {
        collected.push(file);
      }
    }
  }

  return { imageFiles: collected, totalFileCount };
}

function readFileAsDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result === 'string') {
        resolve(reader.result);
      } else {
        reject(new Error(`Failed to read image '${file.name}'`));
      }
    };
    reader.onerror = () => {
      reject(reader.error ?? new Error(`Failed to read image '${file.name}'`));
    };
    reader.readAsDataURL(file);
  });
}

function convertImageFileToPngDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const objectUrl = URL.createObjectURL(file);
    const img = new Image();
    img.onload = () => {
      try {
        const canvas = document.createElement('canvas');
        canvas.width = img.naturalWidth || img.width || 1;
        canvas.height = img.naturalHeight || img.height || 1;
        const ctx = canvas.getContext('2d');
        if (!ctx) {
          reject(new Error(`Failed to initialize canvas for '${file.name}'`));
          return;
        }
        ctx.drawImage(img, 0, 0);
        resolve(canvas.toDataURL('image/png'));
      } finally {
        URL.revokeObjectURL(objectUrl);
      }
    };
    img.onerror = () => {
      URL.revokeObjectURL(objectUrl);
      reject(new Error(`Unsupported or unreadable image '${file.name}'`));
    };
    img.src = objectUrl;
  });
}

function replaceExtension(filename: string, ext: string): string {
  const clean = filename.trim() || `image.${ext}`;
  const dotIdx = clean.lastIndexOf('.');
  if (dotIdx > 0) {
    return `${clean.slice(0, dotIdx)}.${ext}`;
  }
  return `${clean}.${ext}`;
}

function splitDataUrl(dataUrl: string): { mimeType: string; dataBase64: string } {
  const commaIdx = dataUrl.indexOf(',');
  if (commaIdx === -1) {
    throw new Error('Malformed image data URL');
  }
  const header = dataUrl.slice(0, commaIdx);
  const dataBase64 = dataUrl.slice(commaIdx + 1);
  const mimeMatch = header.match(/^data:([^;]+);base64$/i);
  const mimeType = mimeMatch ? mimeMatch[1].toLowerCase() : 'image/png';
  return { mimeType, dataBase64 };
}

export async function readImageFilesToComposerImages(files: File[]): Promise<ComposerImage[]> {
  return Promise.all(
    files.map(async (file, index) => {
      const detectedMime = inferMimeType(file);
      const isPassthrough = PASSTHROUGH_IMAGE_MIMES.has(detectedMime);

      const dataUrl = isPassthrough
        ? await readFileAsDataUrl(file)
        : await convertImageFileToPngDataUrl(file);

      const { mimeType, dataBase64 } = splitDataUrl(dataUrl);
      const fallbackExt = mimeType === 'image/jpeg' ? 'jpg' : (mimeType.split('/')[1] ?? 'png');
      const rawName = file.name.trim() || `image_${index + 1}.${fallbackExt}`;
      const filename = isPassthrough ? rawName : replaceExtension(rawName, 'png');

      return {
        id: createLocalImageId(),
        filename,
        mimeType,
        dataBase64,
        previewUrl: dataUrl,
      };
    }),
  );
}
