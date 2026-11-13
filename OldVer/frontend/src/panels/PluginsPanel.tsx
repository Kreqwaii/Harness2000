// Plugin manager: list registered plugins and their routes.

import { useEffect, useState } from 'react';
import * as api from '../api';
import type { PluginInfo } from '../types';

export function PluginsPanel() {
  const [plugins, setPlugins] = useState<PluginInfo[]>([]);
  const [error, setError] = useState('');

  useEffect(() => {
    api.listPlugins()
      .then((data) => setPlugins(data.plugins))
      .catch((e) => setError(String(e)));
  }, []);

  return (
    <div className="fill-column">
      {error && <div className="error-line">{error}</div>}
      <div className="scroll-fill">
        {plugins.map((plugin) => (
          <div key={plugin.name} className="plugin-row">
            <div className="plugin-head">
              <span className="agent-name">{plugin.name}</span>
              <span className="agent-model">v{plugin.version}</span>
            </div>
            {plugin.routes.map(([method, path]) => (
              <div key={`${method}${path}`} className="plugin-route">
                <span className="plugin-method">{method}</span>
                <span>{path}</span>
              </div>
            ))}
          </div>
        ))}
        {plugins.length === 0 && <div className="empty-hint">No plugins registered</div>}
      </div>
    </div>
  );
}
