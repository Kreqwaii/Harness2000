import { useEffect, useId, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Trash2 } from 'lucide-react';
import './ConfirmModal.css';

export interface ConfirmModalProps {
  open: boolean;
  title: string;
  targetName?: string;
  description?: string;
  confirmLabel?: string;
  cancelLabel?: string;
  onConfirm: () => void | Promise<void>;
  onCancel: () => void;
}

type ConfirmDialogProps = Omit<ConfirmModalProps, 'open'>;

function ConfirmDialog({
  title,
  targetName,
  description,
  confirmLabel = 'Delete',
  cancelLabel = 'Cancel',
  onConfirm,
  onCancel,
}: ConfirmDialogProps) {
  const titleId = useId();
  const descId = useId();
  const cancelBtnRef = useRef<HTMLButtonElement | null>(null);
  const mountedRef = useRef(true);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const frame = window.requestAnimationFrame(() => {
      cancelBtnRef.current?.focus();
    });

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        if (!submitting) {
          onCancel();
        }
      }
    };

    window.addEventListener('keydown', handleKeyDown, true);
    return () => {
      window.cancelAnimationFrame(frame);
      window.removeEventListener('keydown', handleKeyDown, true);
    };
  }, [submitting, onCancel]);

  const handleConfirmClick = () => {
    if (submitting) return;
    const result = onConfirm();
    if (result && typeof (result as Promise<void>).then === 'function') {
      setSubmitting(true);
      void Promise.resolve(result).finally(() => {
        if (mountedRef.current) {
          setSubmitting(false);
        }
      });
    }
  };

  return createPortal(
    <div
      className="confirm-backdrop"
      role="alertdialog"
      aria-modal="true"
      aria-labelledby={titleId}
      aria-describedby={description ? descId : undefined}
      onMouseDown={(event) => {
        event.stopPropagation();
        if (event.target === event.currentTarget && !submitting) {
          onCancel();
        }
      }}
      onClick={(event) => event.stopPropagation()}
    >
      <div
        className="confirm-card"
        onMouseDown={(event) => event.stopPropagation()}
        onClick={(event) => event.stopPropagation()}
      >
        <div className="confirm-header">
          <div className="confirm-icon-badge" aria-hidden="true">
            <Trash2 size={15} strokeWidth={1.85} />
          </div>
          <div className="confirm-title-wrap">
            <h2 id={titleId} className="confirm-title">
              {title}
            </h2>
            {targetName && (
              <div className="confirm-target" title={targetName}>
                {targetName}
              </div>
            )}
          </div>
        </div>

        {description && (
          <p id={descId} className="confirm-desc">
            {description}
          </p>
        )}

        <div className="confirm-actions">
          <button
            ref={cancelBtnRef}
            type="button"
            className="confirm-btn confirm-btn-cancel"
            onClick={onCancel}
            disabled={submitting}
          >
            {cancelLabel}
          </button>
          <button
            type="button"
            className="confirm-btn confirm-btn-danger"
            onClick={handleConfirmClick}
            disabled={submitting}
          >
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>,
    document.body,
  );
}

export function ConfirmModal({ open, ...props }: ConfirmModalProps) {
  if (!open) {
    return null;
  }

  return <ConfirmDialog {...props} />;
}
