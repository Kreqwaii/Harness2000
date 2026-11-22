import type { ComposerImage } from '../types';

export const MAX_ATTACHMENT_BYTES = 50 * 1024 * 1024;
export const MAX_TOTAL_ATTACHMENTS_BYTES = 100 * 1024 * 1024;
export const UNSUPPORTED_ATTACHMENT_ERROR =
  'Supported files: PNG, JPEG, WEBP, GIF, PDF, WAV, MP3, OGG, FLAC, M4A, MP4, WEBM, and MOV';
export const ATTACHMENT_FILE_INPUT_ACCEPT =
  'image/*,application/pdf,audio/*,video/*,.png,.jpg,.jpeg,.webp,.gif,.pdf,.wav,.mp3,.ogg,.flac,.m4a,.mp4,.webm,.mov';

const PASSTHROUGH_MIMES = new Set([
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/gif',
  'application/pdf',
  'audio/wav',
  'audio/mpeg',
  'audio/ogg',
  'audio/flac',
  'audio/mp4',
  'video/mp4',
  'video/webm',
  'video/quicktime',
]);

const MIME_ALIASES: Record<string, string> = {
  'image/jpg': 'image/jpeg',
  'audio/x-wav': 'audio/wav',
  'audio/wave': 'audio/wav',
  'audio/mp3': 'audio/mpeg',
  'audio/x-flac': 'audio/flac',
  'audio/x-m4a': 'audio/mp4',
  'audio/m4a': 'audio/mp4',
  'video/x-m4v': 'video/mp4',
  'video/mov': 'video/quicktime',
};

const EXT_TO_MIME: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  webp: 'image/webp',
  gif: 'image/gif',
  heic: 'image/heic',
  heif: 'image/heif',
  bmp: 'image/bmp',
  avif: 'image/avif',
  tif: 'image/tiff',
  tiff: 'image/tiff',
  ico: 'image/x-icon',
  svg: 'image/svg+xml',
  pdf: 'application/pdf',
  wav: 'audio/wav',
  mp3: 'audio/mpeg',
  ogg: 'audio/ogg',
  flac: 'audio/flac',
  m4a: 'audio/mp4',
  mp4: 'video/mp4',
  m4v: 'video/mp4',
  webm: 'video/webm',
  mov: 'video/quicktime',
};

function createLocalAttachmentId(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID();
  }
  return `att_${Date.now()}_${Math.random().toString(36).slice(2, 10)}`;
}

function inferMimeType(file: File): string {
  const baseRaw = (file.type.split(';')[0] ?? '').trim().toLowerCase();
  const normalized = MIME_ALIASES[baseRaw] ?? baseRaw;

  if (PASSTHROUGH_MIMES.has(normalized) || normalized.startsWith('image/')) {
    return normalized;
  }

  const dotIdx = file.name.lastIndexOf('.');
  if (dotIdx !== -1) {
    const ext = file.name.slice(dotIdx + 1).toLowerCase();
    if (ext in EXT_TO_MIME) {
      return EXT_TO_MIME[ext];
    }
  }
  return '';
}

export function isSupportedAttachmentFile(file: File): boolean {
  const mime = inferMimeType(file);
  return PASSTHROUGH_MIMES.has(mime) || mime.startsWith('image/');
}

export function isLightboxMediaMime(mimeType: string): boolean {
  return (
    mimeType.startsWith('image/') ||
    mimeType.startsWith('video/') ||
    mimeType.startsWith('audio/')
  );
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

export function extractAttachmentFilesFromDataTransfer(dt: DataTransfer | null | undefined): {
  files: File[];
  totalFileCount: number;
} {
  if (!dt) return { files: [], totalFileCount: 0 };

  const collected: File[] = [];
  let totalFileCount = 0;

  if (dt.items && dt.items.length > 0) {
    for (let i = 0; i < dt.items.length; i += 1) {
      const item = dt.items[i];
      if (item.kind !== 'file') continue;
      totalFileCount += 1;
      const file = item.getAsFile();
      if (file && isSupportedAttachmentFile(file)) {
        collected.push(file);
      }
    }
  }

  if (collected.length === 0 && dt.files && dt.files.length > 0) {
    totalFileCount = Math.max(totalFileCount, dt.files.length);
    for (let i = 0; i < dt.files.length; i += 1) {
      const file = dt.files[i];
      if (isSupportedAttachmentFile(file)) {
        collected.push(file);
      }
    }
  }

  return { files: collected, totalFileCount };
}

export function extractAttachmentFilesFromFileList(
  fileList: FileList | readonly File[] | null | undefined,
): { files: File[]; totalFileCount: number } {
  if (!fileList || fileList.length === 0) {
    return { files: [], totalFileCount: 0 };
  }

  const collected: File[] = [];
  for (let i = 0; i < fileList.length; i += 1) {
    const file = fileList[i];
    if (file && isSupportedAttachmentFile(file)) {
      collected.push(file);
    }
  }

  return { files: collected, totalFileCount: fileList.length };
}

function readFileAsDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result === 'string') {
        resolve(reader.result);
      } else {
        reject(new Error(`Failed to read attachment '${file.name}'`));
      }
    };
    reader.onerror = () => {
      reject(reader.error ?? new Error(`Failed to read attachment '${file.name}'`));
    };
    reader.readAsDataURL(file);
  });
}

function convertImageFileToDataUrl(
  file: File,
  outputMime: 'image/png' | 'image/jpeg',
): Promise<string> {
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
        resolve(
          outputMime === 'image/jpeg'
            ? canvas.toDataURL('image/jpeg', 0.92)
            : canvas.toDataURL('image/png'),
        );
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
    throw new Error('Malformed attachment data URL');
  }
  const header = dataUrl.slice(0, commaIdx);
  const dataBase64 = dataUrl.slice(commaIdx + 1);
  const mimeMatch = header.match(/^data:([^;]+);base64$/i);
  const mimeType = mimeMatch ? mimeMatch[1].toLowerCase() : 'application/octet-stream';
  return { mimeType, dataBase64 };
}

function defaultExtensionForMime(mimeType: string): string {
  switch (mimeType) {
    case 'image/jpeg':
      return 'jpg';
    case 'video/quicktime':
      return 'mov';
    case 'audio/mpeg':
      return 'mp3';
    case 'audio/mp4':
      return 'm4a';
    case 'application/pdf':
      return 'pdf';
    default:
      return mimeType.split('/')[1] ?? 'bin';
  }
}

export async function readAttachmentFilesToComposerImages(
  files: File[],
): Promise<ComposerImage[]> {
  let totalBytes = 0;
  for (const file of files) {
    if (file.size === 0) {
      throw new Error(`Attachment '${file.name || 'file'}' is empty`);
    }
    if (file.size > MAX_ATTACHMENT_BYTES) {
      throw new Error(`Attachment '${file.name || 'file'}' exceeds the 50 MiB limit`);
    }
    totalBytes += file.size;
  }
  if (totalBytes > MAX_TOTAL_ATTACHMENTS_BYTES) {
    throw new Error('Combined attachments exceed the 100 MiB limit');
  }

  return Promise.all(
    files.map(async (file, index) => {
      const detectedMime = inferMimeType(file);
      if (!detectedMime) {
        throw new Error(UNSUPPORTED_ATTACHMENT_ERROR);
      }

      const isPassthrough = PASSTHROUGH_MIMES.has(detectedMime);
      const transcodeTargetMime: 'image/png' | 'image/jpeg' =
        detectedMime === 'image/heic' || detectedMime === 'image/heif'
          ? 'image/jpeg'
          : 'image/png';
      const rawDataUrl = isPassthrough
        ? await readFileAsDataUrl(file)
        : await convertImageFileToDataUrl(file, transcodeTargetMime);

      const parsed = splitDataUrl(rawDataUrl);
      const mimeType = isPassthrough ? detectedMime : parsed.mimeType;
      const previewUrl = isPassthrough
        ? `data:${mimeType};base64,${parsed.dataBase64}`
        : rawDataUrl;

      const fallbackExt = defaultExtensionForMime(mimeType);
      const rawName = file.name.trim() || `attachment_${index + 1}.${fallbackExt}`;
      const filename = isPassthrough ? rawName : replaceExtension(rawName, fallbackExt);

      return {
        id: createLocalAttachmentId(),
        filename,
        mimeType,
        dataBase64: parsed.dataBase64,
        previewUrl,
      };
    }),
  );
}
