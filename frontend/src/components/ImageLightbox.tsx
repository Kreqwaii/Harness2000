import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
} from 'react';
import {
  ChevronLeft,
  ChevronRight,
  Download,
  Volume2,
  X,
  ZoomIn,
  ZoomOut,
} from 'lucide-react';
import type { LightboxImage } from '../types';

export interface ImageLightboxProps {
  images: LightboxImage[];
  initialIndex: number;
  onClose: () => void;
}

const MIN_SCALE = 1;
const MAX_SCALE = 5;
const DOUBLE_TAP_SCALE = 2.5;
const ZOOM_STEP = 1.35;
const DOUBLE_TAP_DELAY_MS = 300;
const DOUBLE_TAP_DISTANCE_PX = 32;
const DRAG_THRESHOLD_PX = 4;

interface Point {
  x: number;
  y: number;
}

function clampScale(value: number): number {
  return Math.min(Math.max(value, MIN_SCALE), MAX_SCALE);
}

function getDownloadFilename(image: LightboxImage, index: number): string {
  const rawName = (image.alt || '').trim().replace(/[\\/:*?"<>|]+/g, '_');
  if (rawName && /\.[a-z0-9]{2,5}$/i.test(rawName)) {
    return rawName;
  }

  let ext = 'png';
  const mime = (image.mimeType || '').toLowerCase();
  const mimeMatch = /^(?:image|video|audio)\/([a-z0-9+.-]+)/i.exec(mime);
  const srcMatch = /^data:(?:image|video|audio)\/([a-z0-9+.-]+)[;,]/i.exec(image.src);
  const subtype = (mimeMatch?.[1] ?? srcMatch?.[1] ?? '').toLowerCase();
  if (subtype) {
    if (subtype === 'jpeg') ext = 'jpg';
    else if (subtype === 'mpeg') ext = 'mp3';
    else if (subtype.includes('svg')) ext = 'svg';
    else ext = subtype.split('+')[0];
  }

  const base = rawName || `generated-media-${index + 1}`;
  return `${base}.${ext}`;
}

export function ImageLightbox({ images, initialIndex, onClose }: ImageLightboxProps) {
  const [index, setIndex] = useState(() =>
    Math.min(Math.max(initialIndex, 0), Math.max(images.length - 1, 0)),
  );
  const [scale, setScale] = useState<number>(MIN_SCALE);
  const [offset, setOffset] = useState<Point>({ x: 0, y: 0 });
  const [isInteracting, setIsInteracting] = useState<boolean>(false);
  const [isAnimatingZoom, setIsAnimatingZoom] = useState<boolean>(false);

  const stageRef = useRef<HTMLDivElement | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);

  const scaleRef = useRef<number>(MIN_SCALE);
  const offsetRef = useRef<Point>({ x: 0, y: 0 });
  const suppressBackdropClickRef = useRef<boolean>(false);
  const suppressClearTimerRef = useRef<number | null>(null);
  const lastTapRef = useRef<{ time: number; x: number; y: number } | null>(null);
  const lastTouchZoomAtRef = useRef<number>(0);

  const safeIndex = Math.min(Math.max(index, 0), Math.max(images.length - 1, 0));
  const current = images[safeIndex];

  const hasMultiple = images.length > 1;
  const mimeType = current?.mimeType?.toLowerCase() ?? '';
  const isVideo =
    Boolean(current) &&
    (mimeType.startsWith('video/') || current.src.startsWith('data:video/'));
  const isAudio =
    Boolean(current) &&
    (mimeType.startsWith('audio/') || current.src.startsWith('data:audio/'));
  const isImage = Boolean(current) && !isVideo && !isAudio;

  const scheduleSuppressReset = useCallback(() => {
    if (suppressClearTimerRef.current !== null) {
      window.clearTimeout(suppressClearTimerRef.current);
    }
    suppressClearTimerRef.current = window.setTimeout(() => {
      suppressBackdropClickRef.current = false;
      suppressClearTimerRef.current = null;
    }, 60);
  }, []);

  useEffect(() => {
    return () => {
      if (suppressClearTimerRef.current !== null) {
        window.clearTimeout(suppressClearTimerRef.current);
      }
    };
  }, []);

  const applyZoomState = useCallback(
    (nextScale: number, nextOffset: Point, animate: boolean) => {
      scaleRef.current = nextScale;
      offsetRef.current = nextOffset;
      setIsAnimatingZoom(animate);
      setScale(nextScale);
      setOffset(nextOffset);
    },
    [],
  );

  const clampOffset = useCallback((x: number, y: number, targetScale: number): Point => {
    if (targetScale <= MIN_SCALE + 0.001) {
      return { x: 0, y: 0 };
    }
    const imgEl = imgRef.current;
    const stageEl = stageRef.current;
    if (!imgEl || !stageEl) {
      return { x: 0, y: 0 };
    }
    const baseW = imgEl.offsetWidth;
    const baseH = imgEl.offsetHeight;
    const stageRect = stageEl.getBoundingClientRect();
    const maxX = Math.max(0, (baseW * targetScale - stageRect.width) / 2);
    const maxY = Math.max(0, (baseH * targetScale - stageRect.height) / 2);
    return {
      x: Math.min(Math.max(x, -maxX), maxX),
      y: Math.min(Math.max(y, -maxY), maxY),
    };
  }, []);

  const zoomToPoint = useCallback(
    (rawNextScale: number, clientX: number, clientY: number, animate: boolean) => {
      const nextScale = clampScale(rawNextScale);
      if (nextScale <= MIN_SCALE + 0.001) {
        applyZoomState(MIN_SCALE, { x: 0, y: 0 }, animate);
        return;
      }
      const imgEl = imgRef.current;
      if (!imgEl) {
        applyZoomState(nextScale, { x: 0, y: 0 }, animate);
        return;
      }
      const prevScale = scaleRef.current;
      const prevOffset = offsetRef.current;
      const rect = imgEl.getBoundingClientRect();
      const centerX = rect.left + rect.width / 2 - prevOffset.x;
      const centerY = rect.top + rect.height / 2 - prevOffset.y;
      const ratio = nextScale / prevScale;
      const rawX = (clientX - centerX) * (1 - ratio) + prevOffset.x * ratio;
      const rawY = (clientY - centerY) * (1 - ratio) + prevOffset.y * ratio;
      const clamped = clampOffset(rawX, rawY, nextScale);
      applyZoomState(nextScale, clamped, animate);
    },
    [applyZoomState, clampOffset],
  );

  const zoomAtStageCenter = useCallback(
    (nextScale: number, animate: boolean) => {
      const stageEl = stageRef.current;
      if (!stageEl) {
        applyZoomState(clampScale(nextScale), { x: 0, y: 0 }, animate);
        return;
      }
      const rect = stageEl.getBoundingClientRect();
      zoomToPoint(nextScale, rect.left + rect.width / 2, rect.top + rect.height / 2, animate);
    },
    [applyZoomState, zoomToPoint],
  );

  const handleResetZoom = useCallback(() => {
    applyZoomState(MIN_SCALE, { x: 0, y: 0 }, true);
  }, [applyZoomState]);

  const handleZoomIn = useCallback(() => {
    zoomAtStageCenter(scaleRef.current * ZOOM_STEP, true);
  }, [zoomAtStageCenter]);

  const handleZoomOut = useCallback(() => {
    zoomAtStageCenter(scaleRef.current / ZOOM_STEP, true);
  }, [zoomAtStageCenter]);

  const resetZoomImmediate = useCallback(() => {
    scaleRef.current = MIN_SCALE;
    offsetRef.current = { x: 0, y: 0 };
    setScale(MIN_SCALE);
    setOffset({ x: 0, y: 0 });
    setIsInteracting(false);
    setIsAnimatingZoom(false);
    lastTapRef.current = null;
  }, []);

  const goToPrev = useCallback(() => {
    if (images.length <= 1) return;
    resetZoomImmediate();
    setIndex(
      (prev) => (Math.min(prev, images.length - 1) - 1 + images.length) % images.length,
    );
  }, [images.length, resetZoomImmediate]);

  const goToNext = useCallback(() => {
    if (images.length <= 1) return;
    resetZoomImmediate();
    setIndex((prev) => (Math.min(prev, images.length - 1) + 1) % images.length);
  }, [images.length, resetZoomImmediate]);

  // Keyboard shortcuts
  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        onClose();
        return;
      }
      if (event.key === 'ArrowLeft' && images.length > 1) {
        event.preventDefault();
        goToPrev();
        return;
      }
      if (event.key === 'ArrowRight' && images.length > 1) {
        event.preventDefault();
        goToNext();
        return;
      }
      if (!isImage || event.ctrlKey || event.metaKey || event.altKey) {
        return;
      }
      if (event.key === '+' || event.key === '=') {
        event.preventDefault();
        handleZoomIn();
      } else if (event.key === '-' || event.key === '_') {
        event.preventDefault();
        handleZoomOut();
      } else if (event.key === '0') {
        event.preventDefault();
        handleResetZoom();
      }
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [goToNext, goToPrev, handleResetZoom, handleZoomIn, handleZoomOut, images.length, isImage, onClose]);

  // Non-passive wheel zoom anchored to cursor
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage || !isImage) return;

    const handleWheel = (event: WheelEvent) => {
      event.preventDefault();
      event.stopPropagation();
      if (event.deltaY === 0) return;
      const modeFactor = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? 120 : 1;
      const normalizedDelta = -event.deltaY * modeFactor;
      const factor = Math.exp(normalizedDelta * 0.0022);
      zoomToPoint(scaleRef.current * factor, event.clientX, event.clientY, false);
    };

    stage.addEventListener('wheel', handleWheel, { passive: false });
    return () => {
      stage.removeEventListener('wheel', handleWheel);
    };
  }, [isImage, zoomToPoint]);

  // Touch pan (1 finger), pinch-to-zoom (2 fingers), and double-tap
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage || !isImage) return;

    const gesture = {
      mode: 'none' as 'none' | 'pan' | 'pinch',
      moved: false,
      hadMultiTouch: false,
      panStartX: 0,
      panStartY: 0,
      panStartOffsetX: 0,
      panStartOffsetY: 0,
      pinchStartDist: 1,
      pinchStartScale: MIN_SCALE,
      pinchStartLocalX: 0,
      pinchStartLocalY: 0,
      pinchImgCenterX: 0,
      pinchImgCenterY: 0,
    };

    const initPinch = (touches: TouchList) => {
      const t0 = touches[0];
      const t1 = touches[1];
      const dist = Math.max(Math.hypot(t1.clientX - t0.clientX, t1.clientY - t0.clientY), 1);
      const midX = (t0.clientX + t1.clientX) / 2;
      const midY = (t0.clientY + t1.clientY) / 2;
      const imgEl = imgRef.current;
      const curScale = scaleRef.current;
      const curOffset = offsetRef.current;

      if (imgEl) {
        const rect = imgEl.getBoundingClientRect();
        gesture.pinchImgCenterX = rect.left + rect.width / 2 - curOffset.x;
        gesture.pinchImgCenterY = rect.top + rect.height / 2 - curOffset.y;
      } else {
        const stageRect = stage.getBoundingClientRect();
        gesture.pinchImgCenterX = stageRect.left + stageRect.width / 2;
        gesture.pinchImgCenterY = stageRect.top + stageRect.height / 2;
      }

      gesture.pinchStartDist = dist;
      gesture.pinchStartScale = curScale;
      gesture.pinchStartLocalX = (midX - gesture.pinchImgCenterX - curOffset.x) / curScale;
      gesture.pinchStartLocalY = (midY - gesture.pinchImgCenterY - curOffset.y) / curScale;
      gesture.mode = 'pinch';
      gesture.hadMultiTouch = true;
      gesture.moved = true;
      suppressBackdropClickRef.current = true;
      setIsInteracting(true);
    };

    const handleTouchStart = (event: TouchEvent) => {
      if (event.touches.length >= 2) {
        event.preventDefault();
        initPinch(event.touches);
        return;
      }
      if (event.touches.length === 1) {
        const t = event.touches[0];
        gesture.mode = 'pan';
        gesture.moved = false;
        gesture.hadMultiTouch = false;
        gesture.panStartX = t.clientX;
        gesture.panStartY = t.clientY;
        gesture.panStartOffsetX = offsetRef.current.x;
        gesture.panStartOffsetY = offsetRef.current.y;
      }
    };

    const handleTouchMove = (event: TouchEvent) => {
      if (event.touches.length >= 2) {
        event.preventDefault();
        if (gesture.mode !== 'pinch') {
          initPinch(event.touches);
          return;
        }
        const t0 = event.touches[0];
        const t1 = event.touches[1];
        const dist = Math.max(Math.hypot(t1.clientX - t0.clientX, t1.clientY - t0.clientY), 1);
        const midX = (t0.clientX + t1.clientX) / 2;
        const midY = (t0.clientY + t1.clientY) / 2;
        const nextScale = clampScale(gesture.pinchStartScale * (dist / gesture.pinchStartDist));
        if (nextScale <= MIN_SCALE + 0.001) {
          applyZoomState(MIN_SCALE, { x: 0, y: 0 }, false);
        } else {
          const rawX = midX - gesture.pinchImgCenterX - nextScale * gesture.pinchStartLocalX;
          const rawY = midY - gesture.pinchImgCenterY - nextScale * gesture.pinchStartLocalY;
          const clamped = clampOffset(rawX, rawY, nextScale);
          applyZoomState(nextScale, clamped, false);
        }
        return;
      }

      if (event.touches.length === 1 && gesture.mode === 'pan') {
        const t = event.touches[0];
        const dx = t.clientX - gesture.panStartX;
        const dy = t.clientY - gesture.panStartY;
        if (!gesture.moved && Math.hypot(dx, dy) > DRAG_THRESHOLD_PX) {
          gesture.moved = true;
          suppressBackdropClickRef.current = true;
          if (scaleRef.current > MIN_SCALE) {
            setIsInteracting(true);
          }
        }
        if (scaleRef.current > MIN_SCALE && gesture.moved) {
          event.preventDefault();
          const clamped = clampOffset(
            gesture.panStartOffsetX + dx,
            gesture.panStartOffsetY + dy,
            scaleRef.current,
          );
          applyZoomState(scaleRef.current, clamped, false);
        }
      }
    };

    const handleTouchEnd = (event: TouchEvent) => {
      if (event.touches.length >= 2) {
        initPinch(event.touches);
        return;
      }
      if (event.touches.length === 1) {
        const t = event.touches[0];
        gesture.mode = 'pan';
        gesture.panStartX = t.clientX;
        gesture.panStartY = t.clientY;
        gesture.panStartOffsetX = offsetRef.current.x;
        gesture.panStartOffsetY = offsetRef.current.y;
        return;
      }

      setIsInteracting(false);
      if (gesture.moved || gesture.hadMultiTouch) {
        suppressBackdropClickRef.current = true;
        scheduleSuppressReset();
      } else if (event.changedTouches.length === 1) {
        const touch = event.changedTouches[0];
        const imgEl = imgRef.current;
        const tappedImage =
          Boolean(imgEl) &&
          (touch.target === imgEl || Boolean(imgEl?.contains(touch.target as Node)));
        if (tappedImage) {
          const now = Date.now();
          const prevTap = lastTapRef.current;
          if (
            prevTap &&
            now - prevTap.time < DOUBLE_TAP_DELAY_MS &&
            Math.hypot(touch.clientX - prevTap.x, touch.clientY - prevTap.y) <
              DOUBLE_TAP_DISTANCE_PX
          ) {
            event.preventDefault();
            lastTapRef.current = null;
            lastTouchZoomAtRef.current = now;
            const targetScale =
              scaleRef.current > MIN_SCALE + 0.05 ? MIN_SCALE : DOUBLE_TAP_SCALE;
            zoomToPoint(targetScale, touch.clientX, touch.clientY, true);
          } else {
            lastTapRef.current = { time: now, x: touch.clientX, y: touch.clientY };
          }
        }
      }
      gesture.mode = 'none';
    };

    const handleTouchCancel = () => {
      gesture.mode = 'none';
      setIsInteracting(false);
      if (gesture.moved || gesture.hadMultiTouch) {
        suppressBackdropClickRef.current = true;
        scheduleSuppressReset();
      }
    };

    stage.addEventListener('touchstart', handleTouchStart, { passive: false });
    stage.addEventListener('touchmove', handleTouchMove, { passive: false });
    stage.addEventListener('touchend', handleTouchEnd, { passive: false });
    stage.addEventListener('touchcancel', handleTouchCancel);

    return () => {
      stage.removeEventListener('touchstart', handleTouchStart);
      stage.removeEventListener('touchmove', handleTouchMove);
      stage.removeEventListener('touchend', handleTouchEnd);
      stage.removeEventListener('touchcancel', handleTouchCancel);
    };
  }, [applyZoomState, clampOffset, isImage, scheduleSuppressReset, zoomToPoint]);

  // Mouse drag panning when zoomed in
  const handleStageMouseDown = useCallback(
    (event: ReactMouseEvent<HTMLDivElement>) => {
      if (!isImage || event.button !== 0 || scaleRef.current <= MIN_SCALE) return;
      event.preventDefault();

      const startX = event.clientX;
      const startY = event.clientY;
      const startOffsetX = offsetRef.current.x;
      const startOffsetY = offsetRef.current.y;
      let moved = false;

      const handleMouseMove = (moveEvent: MouseEvent) => {
        const dx = moveEvent.clientX - startX;
        const dy = moveEvent.clientY - startY;
        if (!moved && Math.hypot(dx, dy) > DRAG_THRESHOLD_PX) {
          moved = true;
          suppressBackdropClickRef.current = true;
          setIsInteracting(true);
        }
        if (moved) {
          const clamped = clampOffset(
            startOffsetX + dx,
            startOffsetY + dy,
            scaleRef.current,
          );
          applyZoomState(scaleRef.current, clamped, false);
        }
      };

      const handleMouseUp = () => {
        window.removeEventListener('mousemove', handleMouseMove);
        window.removeEventListener('mouseup', handleMouseUp);
        setIsInteracting(false);
        if (moved) {
          suppressBackdropClickRef.current = true;
          scheduleSuppressReset();
        }
      };

      window.addEventListener('mousemove', handleMouseMove);
      window.addEventListener('mouseup', handleMouseUp);
    },
    [applyZoomState, clampOffset, isImage, scheduleSuppressReset],
  );

  const handleImageDoubleClick = useCallback(
    (event: ReactMouseEvent<HTMLImageElement>) => {
      if (!isImage) return;
      if (Date.now() - lastTouchZoomAtRef.current < 400) return;
      event.preventDefault();
      event.stopPropagation();
      const targetScale = scaleRef.current > MIN_SCALE + 0.05 ? MIN_SCALE : DOUBLE_TAP_SCALE;
      zoomToPoint(targetScale, event.clientX, event.clientY, true);
    },
    [isImage, zoomToPoint],
  );

  const handleBackdropClick = useCallback(
    (event: ReactMouseEvent<HTMLDivElement>) => {
      if (suppressBackdropClickRef.current) {
        suppressBackdropClickRef.current = false;
        return;
      }
      if (event.target === event.currentTarget || event.target === stageRef.current) {
        onClose();
      }
    },
    [onClose],
  );

  if (!current) return null;

  const downloadFilename = getDownloadFilename(current, safeIndex);
  const zoomPercent = Math.round(scale * 100);
  const isZoomed = scale > MIN_SCALE + 0.001;
  const imgClassName = [
    'lightbox-img',
    isZoomed ? 'zoomed' : '',
    isInteracting ? 'interacting' : '',
    isAnimatingZoom && !isInteracting ? 'animating' : '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <div
      className="lightbox-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label={current.alt || 'Media preview'}
      onClick={handleBackdropClick}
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
        <div className="lightbox-controls">
          {isImage && (
            <>
              <button
                type="button"
                className="lightbox-ctrl-btn"
                onClick={handleZoomOut}
                disabled={scale <= MIN_SCALE + 0.001}
                aria-label="Zoom out"
                title="Zoom out (-)"
              >
                <ZoomOut size={16} aria-hidden="true" />
              </button>
              <button
                type="button"
                className="lightbox-zoom-reset-btn tabular-nums"
                onClick={handleResetZoom}
                disabled={!isZoomed && offset.x === 0 && offset.y === 0}
                aria-label="Reset zoom"
                title="Reset zoom (0)"
              >
                {zoomPercent}%
              </button>
              <button
                type="button"
                className="lightbox-ctrl-btn"
                onClick={handleZoomIn}
                disabled={scale >= MAX_SCALE - 0.001}
                aria-label="Zoom in"
                title="Zoom in (+)"
              >
                <ZoomIn size={16} aria-hidden="true" />
              </button>
            </>
          )}
          <a
            className="lightbox-ctrl-btn"
            href={current.src}
            download={downloadFilename}
            target="_blank"
            rel="noopener noreferrer"
            aria-label="Download media"
            title="Download"
            onClick={(e) => e.stopPropagation()}
          >
            <Download size={16} aria-hidden="true" />
          </a>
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
      </div>

      {hasMultiple && (
        <button
          type="button"
          className="lightbox-nav-btn prev"
          onClick={(e) => {
            e.stopPropagation();
            goToPrev();
          }}
          aria-label="Previous image"
          title="Previous (Left Arrow)"
        >
          <ChevronLeft size={22} aria-hidden="true" />
        </button>
      )}

      <div
        ref={stageRef}
        className={isImage ? 'lightbox-stage lightbox-stage-zoomable' : 'lightbox-stage'}
        onMouseDown={handleStageMouseDown}
        onClick={handleBackdropClick}
      >
        {isVideo ? (
          <video
            key={current.src}
            className="lightbox-video"
            src={current.src}
            controls
            autoPlay
            playsInline
            onClick={(e) => e.stopPropagation()}
          />
        ) : isAudio ? (
          <div className="lightbox-audio-card" onClick={(e) => e.stopPropagation()}>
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
          <img
            ref={imgRef}
            className={imgClassName}
            src={current.src}
            alt={current.alt}
            draggable={false}
            style={{
              transform: `translate3d(${offset.x}px, ${offset.y}px, 0) scale(${scale})`,
            }}
            onDoubleClick={handleImageDoubleClick}
            onClick={(e) => e.stopPropagation()}
          />
        )}
      </div>

      {hasMultiple && (
        <button
          type="button"
          className="lightbox-nav-btn next"
          onClick={(e) => {
            e.stopPropagation();
            goToNext();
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
