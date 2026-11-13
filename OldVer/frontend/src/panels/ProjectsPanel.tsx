// Projects catalog: each project is bound to a real folder on disk.

import { useEffect, useState } from 'react';
import { FolderOpen, X } from 'lucide-react';
import * as api from '../api';
import { eventSocket } from '../eventSocket';
import type { Project } from '../types';

export function ProjectsPanel() {
  const [projects, setProjects] = useState<Project[]>([]);
  const [error, setError] = useState('');
  const [picking, setPicking] = useState(false);

  const reload = () => {
    api.listProjects().then(setProjects).catch((e) => setError(String(e)));
  };

  useEffect(() => {
    reload();
    return eventSocket.subscribe((event) => {
      if (event.type === 'projects_changed') {
        reload();
      }
    });
  }, []);

  const onPickFolder = async () => {
    setError('');
    setPicking(true);
    try {
      const { path } = await api.pickProjectFolder();
      if (path === null) {
        // User cancelled the dialog.
        return;
      }
      const name = path.split(/[\\/]/).filter(Boolean).pop() ?? path;
      await api.createProject({ name, memory_path: path });
      reload();
    } catch (e) {
      setError(String(e));
    } finally {
      setPicking(false);
    }
  };

  const onDelete = async (id: string) => {
    await api.deleteProject(id);
    reload();
  };

  return (
    <div className="fill-column">
      <div className="agent-create">
        <button onClick={onPickFolder} disabled={picking}>
          <FolderOpen size={13} strokeWidth={2} />
          {picking ? 'Picking…' : 'Add Folder'}
        </button>
      </div>
      {error && <div className="error-line">{error}</div>}
      <div className="scroll-fill">
        {projects.map((project) => (
          <div key={project.id} className="agent-row">
            <span className="agent-name">{project.name}</span>
            <span className="agent-model">{project.memory_path ?? ''}</span>
            <button className="panel-btn panel-btn-close" title="Delete project" onClick={() => onDelete(project.id)}>
              <X size={12} strokeWidth={2.2} />
            </button>
          </div>
        ))}
        {projects.length === 0 && <div className="empty-hint">No projects yet</div>}
      </div>
    </div>
  );
}
