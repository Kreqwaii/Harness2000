import { useEffect, useState } from 'react';
import { ChevronLeft, ChevronRight, Volume2, X } from 'lucide-react';
import type { LightboxImage } from '../types';

export interface ImageLightboxProps {
  images: LightboxImage[];
  initialIndex: number;
  onClose: () => void;
}

export function ImageLightbox({ images, initialIndex, onClose }: ImageLightboxProps) {
  const [index, setIndex] = useState(() =>
    Math.min(Math.max(initialIndex, 0), Math.max(images.length - 1, 0)),
  );

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        onClose();
      } else if (event.key === 'ArrowLeft' && images.length > 1) {
        event.preventDefault();
        setIndex((prev) => (Math.min(prev, images.length - 1) - 1 + images.length) % images.length);
      } else if (event.key === 'ArrowRight' && images.length > 1) {
        event.preventDefault();
        setIndex((prev) => (Math.min(prev, images.length - 1) + 1) % images.length);
      }
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [images.length, onClose]);

  const safeIndex = Math.min(Math.max(index, 0), Math.max(images.length - 1, 0));
  const current = images[safeIndex];
  if (!current) return null;

  const hasMultiple = images.length > 1;
  const mimeType = current.mimeType?.toLowerCase() ?? '';
  const isVideo =
    mimeType.startsWith('video/') || current.src.startsWith('data:video/');
  const isAudio =
    mimeType.startsWith('audio/') || current.src.startsWith('data:audio/');

  return (
    <div
      className="lightbox-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label={current.alt || 'Media preview'}
      onClick={onClose}
    >
      <div className="lightbox-topbar" onClick={(e) => e.stopPropagation()}>
        <div className="lightbox-caption">
          <span className="lightbox-filename" title={current.alt}>
            {current.alt || 'Image'}
          </span>
          {hasMultiple && (
            <span className="lightbox-counter tabular-nums">
              {safeIndex + 1} / {images.length}
            </span>
          )}
        </div>
        <button
          type="button"
          className="lightbox-close-btn"
          onClick={onClose}
          aria-label="Close image preview"
          title="Close (Esc)"
        >
          <X size={18} aria-hidden="true" />
        </button>
      </div>

      {hasMultiple && (
        <button
          type="button"
          className="lightbox-nav-btn prev"
          onClick={(e) => {
            e.stopPropagation();
            setIndex((prev) => (prev - 1 + images.length) % images.length);
          }}
          aria-label="Previous image"
          title="Previous (Left Arrow)"
        >
          <ChevronLeft size={22} aria-hidden="true" />
        </button>
      )}

      <div className="lightbox-stage" onClick={(e) => e.stopPropagation()}>
        {isVideo ? (
          <video
            key={current.src}
            className="lightbox-video"
            src={current.src}
            controls
            autoPlay
            playsInline
          />
        ) : isAudio ? (
          <div className="lightbox-audio-card">
            <div className="lightbox-audio-header">
              <Volume2 size={18} aria-hidden="true" />
              <span className="lightbox-audio-name" title={current.alt}>
                {current.alt || 'Audio'}
              </span>
            </div>
            <audio
              key={current.src}
              className="lightbox-audio-player"
              src={current.src}
              controls
              autoPlay
            />
          </div>
        ) : (
          <img className="lightbox-img" src={current.src} alt={current.alt} />
        )}
      </div>

      {hasMultiple && (
        <button
          type="button"
          className="lightbox-nav-btn next"
          onClick={(e) => {
            e.stopPropagation();
            setIndex((prev) => (prev + 1) % images.length);
          }}
          aria-label="Next image"
          title="Next (Right Arrow)"
        >
          <ChevronRight size={22} aria-hidden="true" />
        </button>
      )}
    </div>
  );
}
