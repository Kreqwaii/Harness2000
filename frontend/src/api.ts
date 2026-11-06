// Typed REST client for the Harness2000 backend.

import type { Agent, Layout, Message, PluginInfo, Project, Provider } from './types';

const API_BASE = '/api';

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const response = await fetch(`${API_BASE}${path}`, {
    headers: { 'Content-Type': 'application/json' },
    ...init,
  });
  if (!response.ok) {
    const text = await response.text();
    throw new Error(`API ${path} failed: ${response.status} ${text}`);
  }
  if (response.status === 204) {
    return undefined as T;
  }
  return response.json() as Promise<T>;
}

// --- Providers ---

export const listProviders = () => request<Provider[]>('/providers');
export const createProvider = (data: Omit<Provider, 'id' | 'created_at'>) =>
  request<Provider>('/providers', { method: 'POST', body: JSON.stringify(data) });
export const updateProvider = (id: string, data: Omit<Provider, 'id' | 'created_at'>) =>
  request<void>(`/providers/${id}`, { method: 'PUT', body: JSON.stringify(data) });
export const deleteProvider = (id: string) =>
  request<void>(`/providers/${id}`, { method: 'DELETE' });

// --- Provider models ---

export const listProviderModels = (id: string) =>
  request<{ id: string }[]>(`/providers/${id}/models`);
export const setProviderModels = (id: string, models: string[]) =>
  request<void>(`/providers/${id}/models`, { method: 'PUT', body: JSON.stringify({ models }) });
export const getSelectedModels = (id: string) =>
  request<string[]>(`/providers/${id}/selected-models`);

// --- Agents ---

export const listAgents = (projectId?: string) =>
  request<Agent[]>(`/agents${projectId ? `?project_id=${projectId}` : ''}`);
export const createAgent = (data: {
  name: string;
  provider_id: string;
  model: string;
  reasoning?: 'low' | 'medium' | 'high';
  project_id?: string | null;
}) => request<Agent>('/agents', { method: 'POST', body: JSON.stringify(data) });
export const deleteAgent = (id: string) =>
  request<void>(`/agents/${id}`, { method: 'DELETE' });
export const renameAgent = (id: string, name: string) =>
  request<void>(`/agents/${id}/rename`, { method: 'POST', body: JSON.stringify({ name }) });
export const updateAgent = (
  id: string,
  data: { model?: string; reasoning?: 'low' | 'medium' | 'high'; project_id?: string | null; tools_mode?: 'standard' | 'omni' },
) => request<Agent>(`/agents/${id}`, { method: 'PATCH', body: JSON.stringify(data) });
export const getConversation = (agentId: string) =>
  request<Message[]>(`/agents/${agentId}/conversation`);
export const clearConversation = (agentId: string) =>
  request<void>(`/agents/${agentId}/conversation`, { method: 'DELETE' });
export const rewindConversation = (agentId: string, messageId: string) =>
  request<{ content: string }>(`/agents/${agentId}/rewind`, {
    method: 'POST',
    body: JSON.stringify({ message_id: messageId }),
  });
export const stopAgent = (agentId: string) =>
  request<void>(`/agents/${agentId}/stop`, { method: 'POST' });

// --- Projects ---

export const listProjects = () => request<Project[]>('/projects');
export const pickProjectFolder = () =>
  request<{ path: string | null }>('/projects/pick-folder', { method: 'POST' });
export const createProject = (data: { name: string; memory_path?: string | null }) =>
  request<Project>('/projects', { method: 'POST', body: JSON.stringify(data) });
export const deleteProject = (id: string) =>
  request<void>(`/projects/${id}`, { method: 'DELETE' });

// --- Layouts ---

export const listLayouts = () => request<Layout[]>('/layouts');
export const saveLayout = (name: string, configJson: string) =>
  request<Layout>('/layouts', { method: 'POST', body: JSON.stringify({ name, config_json: configJson }) });
export const deleteLayout = (id: string) =>
  request<void>(`/layouts/${id}`, { method: 'DELETE' });

// --- Plugins ---

export const listPlugins = () => request<{ plugins: PluginInfo[] }>('/plugins');
