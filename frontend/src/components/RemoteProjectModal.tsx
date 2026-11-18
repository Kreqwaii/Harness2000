import { useEffect, useRef, useState } from 'react';
import { FolderPlus, Loader2, X } from 'lucide-react';

export interface RemoteProjectModalProps {
  onClose: () => void;
  onSubmitPath: (path: string, name?: string) => Promise<void>;
}

export function RemoteProjectModal({
  onClose,
  onSubmitPath,
}: RemoteProjectModalProps) {
  const [path, setPath] = useState('');
  const [name, setName] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const pathInputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    pathInputRef.current?.focus();
  }, []);

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !submitting) {
        onClose();
      }
    };
    document.addEventListener('keydown', handleKeyDown);
    return () => document.removeEventListener('keydown', handleKeyDown);
  }, [onClose, submitting]);

  const handleSubmit = async (event: React.FormEvent) => {
    event.preventDefault();
    const trimmedPath = path.trim();
    if (!trimmedPath) {
      setError('Enter a folder path on the host PC.');
      return;
    }

    setSubmitting(true);
    setError(null);
    try {
      const trimmedName = name.trim();
      await onSubmitPath(trimmedPath, trimmedName ? trimmedName : undefined);
      onClose();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to add project.');
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-labelledby="remote-project-modal-title"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && !submitting) {
          onClose();
        }
      }}
    >
      <div className="settings-modal remote-project-modal">
        <div className="modal-header">
          <div className="remote-project-header-title">
            <FolderPlus size={16} aria-hidden="true" />
            <h2 id="remote-project-modal-title" className="modal-title">
              Add Project
            </h2>
          </div>
          <button
            type="button"
            className="icon-btn"
            onClick={onClose}
            disabled={submitting}
            aria-label="Close"
            title="Close"
          >
            <X size={18} aria-hidden="true" />
          </button>
        </div>

        <form className="remote-project-body" onSubmit={(e) => void handleSubmit(e)}>
          <div className="form-group">
            <label className="form-label" htmlFor="remote-project-path">
              Folder path on host PC
            </label>
            <input
              ref={pathInputRef}
              id="remote-project-path"
              type="text"
              className="form-input remote-project-input"
              placeholder="C:\Users\name\Projects\my-app"
              value={path}
              onChange={(e) => {
                setError(null);
                setPath(e.target.value);
              }}
              disabled={submitting}
            />
          </div>

          <div className="form-group">
            <label className="form-label" htmlFor="remote-project-name">
              Project name
            </label>
            <input
              id="remote-project-name"
              type="text"
              className="form-input remote-project-input"
              placeholder="Optional display name"
              value={name}
              onChange={(e) => setName(e.target.value)}
              disabled={submitting}
            />
            <div className="form-hint">
              Leave blank to use the folder name automatically.
            </div>
          </div>

          {error && <div className="settings-error">{error}</div>}

          <div className="form-actions">
            <button
              type="button"
              className="btn btn-secondary"
              onClick={onClose}
              disabled={submitting}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={submitting || !path.trim()}
            >
              {submitting ? (
                <>
                  <Loader2 size={14} className="spin" aria-hidden="true" />
                  <span>Adding...</span>
                </>
              ) : (
                <span>Add Project</span>
              )}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}

export default RemoteProjectModal;
