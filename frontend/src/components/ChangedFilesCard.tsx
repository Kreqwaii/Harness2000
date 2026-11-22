import { memo, useState } from 'react';
import { ChevronDown, ChevronUp } from 'lucide-react';
import type { FileChange, OpenFileRequest } from '../types';
import { splitFilePath } from '../utils/filePaths';
import { FileTypeIcon } from './FileTypeIcon';

export interface ChangedFilesCardProps {
  files: FileChange[];
  projectPath?: string | null;
  onOpenFile: (req: OpenFileRequest) => void;
  variant?: 'inline' | 'docked';
  defaultExpanded?: boolean;
  spoilerId?: string;
  persistedOpen?: boolean;
  onToggleSpoiler?: (spoilerId: string, nextOpen: boolean) => void;
}

export const ChangedFilesCard = memo(function ChangedFilesCard({
  files,
  projectPath,
  onOpenFile,
  variant = 'inline',
  defaultExpanded,
  spoilerId,
  persistedOpen,
  onToggleSpoiler,
}: ChangedFilesCardProps) {
  const isDocked = variant === 'docked';
  const [localExpanded, setLocalExpanded] = useState<boolean | null>(null);
  const expanded =
    localExpanded !== null ? localExpanded : (persistedOpen ?? defaultExpanded ?? false);

  const handleToggle = () => {
    const nextExpanded = !expanded;
    setLocalExpanded(nextExpanded);
    if (spoilerId && onToggleSpoiler) {
      onToggleSpoiler(spoilerId, nextExpanded);
    }
  };

  if (files.length === 0) {
    return null;
  }

  let totalAdded = 0;
  let totalRemoved = 0;
  let allBinary = true;
  for (const file of files) {
    totalAdded += file.added_lines;
    totalRemoved += file.removed_lines;
    if (!file.is_binary) {
      allBinary = false;
    }
  }

  const showHeaderAdd = totalAdded > 0 || (totalAdded === 0 && totalRemoved === 0 && !allBinary);
  const showHeaderDel = totalRemoved > 0;

  return (
    <div className={`changed-files-card${isDocked ? ' docked' : ''}`}>
      <button
        type="button"
        className="changed-files-header"
        onClick={handleToggle}
        aria-expanded={expanded}
      >
        <span className="changed-files-header-left">
          <span className="changed-files-title">
            {files.length} {files.length === 1 ? 'file' : 'files'} changed
          </span>
          {(showHeaderAdd || showHeaderDel) && (
            <span className="changed-files-totals tabular-nums">
              {showHeaderAdd && <span className="diff-stat-add tabular-nums">+{totalAdded}</span>}
              {showHeaderDel && <span className="diff-stat-del tabular-nums">-{totalRemoved}</span>}
            </span>
          )}
        </span>
        {isDocked ? (
          <ChevronUp
            size={13}
            className={`changed-files-chevron${expanded ? ' flipped' : ''}`}
          />
        ) : (
          <ChevronDown
            size={13}
            className={`changed-files-chevron${expanded ? '' : ' collapsed'}`}
          />
        )}
      </button>

      {expanded && (
        <div className="changed-files-list">
          {files.map((file) => {
            const { fileName, directory, displayPath } = splitFilePath(file.path, projectPath);
            const isDeleted = file.change_kind === 'deleted';
            const showRowAdd =
              file.added_lines > 0 || (file.added_lines === 0 && file.removed_lines === 0);
            const showRowDel = file.removed_lines > 0;

            return (
              <button
                key={file.path}
                type="button"
                className="changed-file-row"
                onClick={() => onOpenFile({ path: file.path })}
                title={displayPath}
              >
                <span className="changed-file-left">
                  <FileTypeIcon fileName={fileName} size={14} />
                  <span className={`changed-file-name${isDeleted ? ' deleted' : ''}`}>
                    {fileName}
                  </span>
                  {directory && <span className="changed-file-dir">{directory}</span>}
                </span>

                <span className="changed-file-stats tabular-nums">
                  {file.is_binary ? (
                    <span className="changed-file-badge">{isDeleted ? 'Deleted' : 'Binary'}</span>
                  ) : isDeleted ? (
                    <>
                      <span className="changed-file-badge deleted">Deleted</span>
                      {showRowDel && <span className="diff-stat-del">-{file.removed_lines}</span>}
                    </>
                  ) : (
                    <>
                      {showRowAdd && <span className="diff-stat-add">+{file.added_lines}</span>}
                      {showRowDel && <span className="diff-stat-del">-{file.removed_lines}</span>}
                    </>
                  )}
                </span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
});
