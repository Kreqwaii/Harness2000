const TARGET_SAMPLE_RATE = 16000;

const MIME_CANDIDATES = [
  'audio/webm;codecs=opus',
  'audio/webm',
  'audio/mp4',
] as const;

function pickSupportedMimeType(): string | undefined {
  if (typeof MediaRecorder === 'undefined' || typeof MediaRecorder.isTypeSupported !== 'function') {
    return undefined;
  }
  for (const candidate of MIME_CANDIDATES) {
    if (MediaRecorder.isTypeSupported(candidate)) {
      return candidate;
    }
  }
  return undefined;
}

function getAudioContextConstructor(): typeof AudioContext {
  const ctor =
    window.AudioContext ||
    (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
  if (!ctor) {
    throw new Error('Web Audio API is not supported in this browser.');
  }
  return ctor;
}

function mixToMono(buffer: AudioBuffer): Float32Array {
  const { numberOfChannels, length } = buffer;
  if (numberOfChannels <= 1) {
    return new Float32Array(buffer.getChannelData(0));
  }
  const mono = new Float32Array(length);
  for (let ch = 0; ch < numberOfChannels; ch++) {
    const channelData = buffer.getChannelData(ch);
    for (let i = 0; i < length; i++) {
      mono[i] += channelData[i];
    }
  }
  const inv = 1 / numberOfChannels;
  for (let i = 0; i < length; i++) {
    mono[i] *= inv;
  }
  return mono;
}

function resampleLinear(
  input: Float32Array,
  sourceRate: number,
  targetRate: number,
): Float32Array {
  if (sourceRate === targetRate || input.length === 0) {
    return input;
  }
  const ratio = sourceRate / targetRate;
  const outputLength = Math.max(1, Math.round(input.length / ratio));
  const output = new Float32Array(outputLength);
  for (let i = 0; i < outputLength; i++) {
    const srcIndex = i * ratio;
    const i0 = Math.floor(srcIndex);
    const i1 = Math.min(i0 + 1, input.length - 1);
    const frac = srcIndex - i0;
    output[i] = input[i0] + (input[i1] - input[i0]) * frac;
  }
  return output;
}

function writeAscii(view: DataView, offset: number, text: string): void {
  for (let i = 0; i < text.length; i++) {
    view.setUint8(offset + i, text.charCodeAt(i));
  }
}

function encodePcm16Wav(samples: Float32Array, sampleRate: number): Uint8Array {
  const dataLength = samples.length * 2;
  const buffer = new ArrayBuffer(44 + dataLength);
  const view = new DataView(buffer);

  // RIFF header
  writeAscii(view, 0, 'RIFF');
  view.setUint32(4, 36 + dataLength, true);
  writeAscii(view, 8, 'WAVE');

  // fmt subchunk
  writeAscii(view, 12, 'fmt ');
  view.setUint32(16, 16, true); // PCM subchunk size
  view.setUint16(20, 1, true); // PCM format
  view.setUint16(22, 1, true); // Mono
  view.setUint32(24, sampleRate, true);
  view.setUint32(28, sampleRate * 2, true); // Byte rate (sampleRate * channels * bytesPerSample)
  view.setUint16(32, 2, true); // Block align
  view.setUint16(34, 16, true); // Bits per sample

  // data subchunk
  writeAscii(view, 36, 'data');
  view.setUint32(40, dataLength, true);

  let offset = 44;
  for (let i = 0; i < samples.length; i++) {
    const clamped = Math.max(-1, Math.min(1, samples[i]));
    const pcm = clamped < 0 ? Math.round(clamped * 0x8000) : Math.round(clamped * 0x7fff);
    view.setInt16(offset, pcm, true);
    offset += 2;
  }

  return new Uint8Array(buffer);
}

function uint8ToBase64(bytes: Uint8Array): string {
  const chunkSize = 0x8000;
  const parts: string[] = [];
  for (let i = 0; i < bytes.length; i += chunkSize) {
    const slice = bytes.subarray(i, Math.min(i + chunkSize, bytes.length));
    parts.push(String.fromCharCode(...slice));
  }
  return btoa(parts.join(''));
}

export class BrowserAudioRecorder {
  private stream: MediaStream | null = null;
  private recorder: MediaRecorder | null = null;
  private chunks: Blob[] = [];
  private mimeType: string = '';
  private cancelled = false;

  async start(): Promise<void> {
    this.cancelled = false;
    this.chunks = [];

    if (!navigator.mediaDevices || typeof navigator.mediaDevices.getUserMedia !== 'function') {
      throw new Error('Microphone access requires HTTPS or a supported browser.');
    }
    if (typeof MediaRecorder === 'undefined') {
      throw new Error('Audio recording is not supported in this browser.');
    }

    let stream: MediaStream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    } catch (err) {
      if (err instanceof DOMException && (err.name === 'NotAllowedError' || err.name === 'PermissionDeniedError')) {
        throw new Error('Microphone permission denied.');
      }
      if (err instanceof DOMException && err.name === 'NotFoundError') {
        throw new Error('No microphone found on this device.');
      }
      throw new Error(
        err instanceof Error && err.message
          ? err.message
          : 'Failed to access browser microphone.',
      );
    }

    if (this.cancelled) {
      this.stopTracks(stream);
      throw new Error('Recording cancelled.');
    }

    this.stream = stream;

    try {
      const preferredMime = pickSupportedMimeType();
      const recorder = preferredMime
        ? new MediaRecorder(stream, { mimeType: preferredMime })
        : new MediaRecorder(stream);

      this.mimeType = recorder.mimeType || preferredMime || 'audio/webm';
      this.recorder = recorder;

      recorder.ondataavailable = (event: BlobEvent) => {
        if (event.data && event.data.size > 0) {
          this.chunks.push(event.data);
        }
      };

      recorder.start();
    } catch (err) {
      this.cleanup();
      throw new Error(
        err instanceof Error && err.message
          ? err.message
          : 'Failed to start browser audio recorder.',
      );
    }
  }

  async stop(): Promise<string> {
    const recorder = this.recorder;
    const stream = this.stream;

    if (!recorder) {
      this.cleanup();
      throw new Error('Recorder is not active.');
    }

    try {
      const blob = await new Promise<Blob>((resolve, reject) => {
        if (recorder.state === 'inactive') {
          resolve(new Blob(this.chunks, { type: this.mimeType || 'audio/webm' }));
          return;
        }

        recorder.onerror = () => {
          reject(new Error('Audio recording failed.'));
        };

        recorder.onstop = () => {
          resolve(new Blob(this.chunks, { type: this.mimeType || recorder.mimeType || 'audio/webm' }));
        };

        try {
          recorder.stop();
        } catch (err) {
          reject(err instanceof Error ? err : new Error('Failed to stop recording.'));
        }
      });

      this.stopTracks(stream);
      this.stream = null;
      this.recorder = null;

      if (this.cancelled) {
        throw new Error('Recording cancelled.');
      }
      if (blob.size === 0) {
        throw new Error('No audio captured.');
      }

      const arrayBuffer = await blob.arrayBuffer();
      const AudioCtx = getAudioContextConstructor();
      const audioCtx = new AudioCtx();
      try {
        const decoded = await audioCtx.decodeAudioData(arrayBuffer.slice(0));
        const mono = mixToMono(decoded);
        const resampled = resampleLinear(mono, decoded.sampleRate, TARGET_SAMPLE_RATE);
        const wavBytes = encodePcm16Wav(resampled, TARGET_SAMPLE_RATE);
        return uint8ToBase64(wavBytes);
      } finally {
        await audioCtx.close().catch(() => {});
      }
    } finally {
      this.cleanup();
    }
  }

  cancel(): void {
    this.cancelled = true;
    const recorder = this.recorder;
    if (recorder) {
      recorder.ondataavailable = null;
      recorder.onstop = null;
      recorder.onerror = null;
      if (recorder.state !== 'inactive') {
        try {
          recorder.stop();
        } catch {
          // Ignore stop errors during cancel
        }
      }
    }
    this.cleanup();
  }

  private stopTracks(stream: MediaStream | null): void {
    if (!stream) return;
    for (const track of stream.getTracks()) {
      try {
        track.stop();
      } catch {
        // Ignore track stop errors
      }
    }
  }

  private cleanup(): void {
    this.stopTracks(this.stream);
    this.stream = null;
    this.recorder = null;
    this.chunks = [];
  }
}
