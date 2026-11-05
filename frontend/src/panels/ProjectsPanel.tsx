// Projects catalog.

import { useEffect, useState } from 'react';
import { X } from 'lucide-react';
import * as api from '../api';
import type { Project } from '../types';

export function ProjectsPanel() {
  const [projects, setProjects] = useState<Project[]>([]);
  const [name, setName] = useState('');
  const [memoryPath, setMemoryPath] = useState('');
  const [error, setError] = useState('');

  const reload = () => {
    api.listProjects().then(setProjects).catch((e) => setError(String(e)));
  };

  useEffect(reload, []);

  const onCreate = async () => {
    setError('');
    if (name.trim() === '') {
      setError('Project name is required');
      return;
    }
    try {
      await api.createProject({ name: name.trim(), memory_path: memoryPath.trim() || null });
      setName('');
      setMemoryPath('');
      reload();
    } catch (e) {
      setError(String(e));
    }
  };

  const onDelete = async (id: string) => {
    await api.deleteProject(id);
    reload();
  };

  return (
    <div className="fill-column">
      <div className="agent-create">
        <input placeholder="Project name" value={name} onChange={(e) => setName(e.target.value)} />
        <input placeholder="Memory path (optional)" value={memoryPath} onChange={(e) => setMemoryPath(e.target.value)} />
        <button onClick={onCreate}>Add</button>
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
