import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  FolderOpen,
  Plus,
  RefreshCw,
  SlidersHorizontal,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import { harnessActions } from '../state/store';
import type { RuleOverrides, RulesCatalogResponse } from '../types';

export interface RuleProfilePopoverProps {
  chatId: string | null;
  projectId: string | null;
  ruleProfile: string | null;
  ruleOverrides: RuleOverrides | null;
}

const EMPTY_LIST: string[] = [];

function getPathBasename(rawPath: string): string {
  const normalized = rawPath.replace(/[\\/]+$/, '');
  const idx = Math.max(normalized.lastIndexOf('/'), normalized.lastIndexOf('\\'));
  return idx >= 0 ? normalized.slice(idx + 1) : normalized;
}

function normalizeOverrides(add: string[], exclude: string[]): RuleOverrides | null {
  if (add.length === 0 && exclude.length === 0) {
    return null;
  }
  return { add, exclude };
}

function formatOverrideBadge(addCount: number, excludeCount: number): string {
  const parts: string[] = [];
  if (addCount > 0) parts.push(`+${addCount}`);
  if (excludeCount > 0) parts.push(`−${excludeCount}`);
  return parts.join('/');
}

export const RuleProfilePopover = memo(function RuleProfilePopover({
  chatId,
  projectId,
  ruleProfile,
  ruleOverrides,
}: RuleProfilePopoverProps) {
  const [open, setOpen] = useState(false);
  const [catalog, setCatalog] = useState<RulesCatalogResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [picking, setPicking] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [pathInput, setPathInput] = useState('');

  const rootRef = useRef<HTMLDivElement>(null);
  const requestSeqRef = useRef(0);

  const activeProfile = ruleProfile && ruleProfile.trim() ? ruleProfile.trim() : null;
  const addedPaths = ruleOverrides?.add ?? EMPTY_LIST;
  const excludedNames = ruleOverrides?.exclude ?? EMPTY_LIST;
  const excludedSet = useMemo(() => new Set(excludedNames), [excludedNames]);

  const hasOverrides = addedPaths.length > 0 || excludedNames.length > 0;
  const hasCustomState = activeProfile !== null || hasOverrides;
  const badgeText = hasOverrides
    ? formatOverrideBadge(addedPaths.length, excludedNames.length)
    : null;

  const commitRuleConfig = useCallback(
    (patch: { rule_profile?: string | null; rule_overrides?: RuleOverrides | null }) => {
      if (chatId) {
        void harnessActions.updateChatConfig(chatId, patch);
      } else {
        harnessActions.setDraftRuleConfig(patch);
      }
    },
    [chatId],
  );

  const fetchCatalog = useCallback(
    async (profileOverride: string | null) => {
      const seq = ++requestSeqRef.current;
      setLoading(true);
      setError(null);
      try {
        const res = await api.getRulesCatalog({
          profile: profileOverride,
          project_id: projectId,
        });
        if (seq === requestSeqRef.current) {
          setCatalog(res);
        }
      } catch (err) {
        if (seq === requestSeqRef.current) {
          const raw = err instanceof Error ? err.message : 'Failed to load rules';
          const isHtmlOr404 =
            raw.includes('<!doctype') ||
            raw.includes('<html') ||
            raw.includes('404');
          setError(
            isHtmlOr404
              ? 'Restart backend to enable rule profiles catalog.'
              : raw.length > 160
                ? `${raw.slice(0, 160)}…`
                : raw,
          );
        }
      } finally {
        if (seq === requestSeqRef.current) {
          setLoading(false);
        }
      }
    },
    [projectId],
  );

  useEffect(() => {
    if (!open) return;
    void fetchCatalog(activeProfile);
  }, [open, activeProfile, fetchCatalog]);

  useEffect(() => {
    if (!open) return;
    const handleMouseDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        setOpen(false);
      }
    };
    document.addEventListener('mousedown', handleMouseDown);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handleMouseDown);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [open]);

  const handleSelectProfile = useCallback(
    (nextProfile: string | null) => {
      if (nextProfile === activeProfile) return;
      commitRuleConfig({ rule_profile: nextProfile });
      void fetchCatalog(nextProfile);
    },
    [activeProfile, commitRuleConfig, fetchCatalog],
  );

  const handleToggleRule = useCallback(
    (ruleName: string) => {
      const nextExclude = excludedSet.has(ruleName)
        ? excludedNames.filter((n) => n !== ruleName)
        : [...excludedNames, ruleName];
      commitRuleConfig({
        rule_overrides: normalizeOverrides(addedPaths, nextExclude),
      });
    },
    [addedPaths, excludedNames, excludedSet, commitRuleConfig],
  );

  const handleAddPath = useCallback(
    (rawPath: string) => {
      const trimmed = rawPath.trim();
      if (!trimmed) return;
      const lower = trimmed.toLowerCase();
      if (addedPaths.some((p) => p.toLowerCase() === lower)) {
        return;
      }
      commitRuleConfig({
        rule_overrides: normalizeOverrides([...addedPaths, trimmed], excludedNames),
      });
    },
    [addedPaths, excludedNames, commitRuleConfig],
  );

  const handleSubmitPath = useCallback(() => {
    if (!pathInput.trim()) return;
    handleAddPath(pathInput);
    setPathInput('');
  }, [pathInput, handleAddPath]);

  const handleBrowseFile = useCallback(async () => {
    if (picking) return;
    setPicking(true);
    setError(null);
    try {
      const res = await api.pickRuleFile();
      if (res.path) {
        handleAddPath(res.path);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to pick file');
    } finally {
      setPicking(false);
    }
  }, [picking, handleAddPath]);

  const handleRemovePath = useCallback(
    (targetPath: string) => {
      const nextAdd = addedPaths.filter((p) => p !== targetPath);
      commitRuleConfig({
        rule_overrides: normalizeOverrides(nextAdd, excludedNames),
      });
    },
    [addedPaths, excludedNames, commitRuleConfig],
  );

  const handleResetOverrides = useCallback(() => {
    commitRuleConfig({ rule_overrides: null });
  }, [commitRuleConfig]);

  const profileLabel = activeProfile ?? 'default';

  return (
    <div className="rule-profile-anchor" ref={rootRef}>
      <button
        type="button"
        className={`rule-profile-pill${hasCustomState ? ' active' : ''}${open ? ' open' : ''}`}
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
        aria-haspopup="dialog"
        title={`Rules profile: ${profileLabel}`}
      >
        <SlidersHorizontal size={13} aria-hidden="true" />
        <span className="rule-profile-pill-label">{profileLabel}</span>
        {badgeText ? (
          <span className="rule-profile-pill-badge tabular-nums">{badgeText}</span>
        ) : activeProfile !== null ? (
          <span className="rule-profile-pill-dot" aria-hidden="true" />
        ) : null}
      </button>

      {open && (
        <div className="rule-profile-popover" role="dialog" aria-label="Rule profile settings">
          <div className="rule-profile-popover-header">
            <span className="rule-profile-popover-title">Rules</span>
            <div className="rule-profile-popover-actions">
              {hasOverrides && (
                <button
                  type="button"
                  className="rule-profile-reset-btn"
                  onClick={handleResetOverrides}
                >
                  Reset
                </button>
              )}
              <button
                type="button"
                className="rule-profile-icon-btn"
                onClick={() => void fetchCatalog(activeProfile)}
                disabled={loading}
                title="Refresh rules catalog"
                aria-label="Refresh rules catalog"
              >
                <RefreshCw size={13} className={loading ? 'spin' : undefined} aria-hidden="true" />
              </button>
            </div>
          </div>

          {error && <div className="rule-profile-error">{error}</div>}

          <div className="rule-profile-section">
            <div className="rule-profile-section-label">Profile</div>
            <div className="rule-profile-list">
              <button
                type="button"
                className={`rule-profile-option${activeProfile === null ? ' selected' : ''}`}
                onClick={() => handleSelectProfile(null)}
              >
                <span className="rule-profile-option-name">default</span>
                {activeProfile === null && (
                  <Check size={13} className="rule-profile-option-check" aria-hidden="true" />
                )}
              </button>
              {(catalog?.profiles ?? []).map((prof) => {
                const isSelected = activeProfile === prof.name;
                return (
                  <button
                    key={prof.name}
                    type="button"
                    className={`rule-profile-option${isSelected ? ' selected' : ''}`}
                    onClick={() => handleSelectProfile(prof.name)}
                  >
                    <span className="rule-profile-option-main">
                      <span className="rule-profile-option-name">{prof.name}</span>
                      <span className={`rule-profile-tag mode-${prof.mode}`}>{prof.mode}</span>
                    </span>
                    {isSelected && (
                      <Check size={13} className="rule-profile-option-check" aria-hidden="true" />
                    )}
                  </button>
                );
              })}
            </div>
          </div>

          <div className="rule-profile-section">
            <div className="rule-profile-section-label">Rules (this chat)</div>
            <div className="rule-profile-rules-list">
              {loading && !catalog ? (
                <div className="rule-profile-empty">Loading…</div>
              ) : (catalog?.rules.length ?? 0) === 0 ? (
                <div className="rule-profile-empty">No rules found</div>
              ) : (
                catalog?.rules.map((rule) => {
                  const enabled = !excludedSet.has(rule.name);
                  return (
                    <label
                      key={`${rule.source}:${rule.path}`}
                      className={`rule-profile-rule-row${enabled ? '' : ' excluded'}`}
                      title={rule.description || rule.path}
                    >
                      <input
                        type="checkbox"
                        className="rule-profile-checkbox"
                        checked={enabled}
                        onChange={() => handleToggleRule(rule.name)}
                      />
                      <span className="rule-profile-rule-name">{rule.name}</span>
                      <span className="rule-profile-rule-tags">
                        {rule.trigger === 'model_decision' && (
                          <span className="rule-profile-tag tag-auto">auto</span>
                        )}
                        {rule.source === 'profile' && (
                          <span className="rule-profile-tag tag-profile">profile</span>
                        )}
                        {rule.source === 'project' && (
                          <span className="rule-profile-tag tag-project">project</span>
                        )}
                      </span>
                    </label>
                  );
                })
              )}
            </div>
          </div>

          <div className="rule-profile-section">
            <div className="rule-profile-section-label">Temporary files</div>
            {addedPaths.length > 0 && (
              <div className="rule-profile-temp-list">
                {addedPaths.map((filePath) => (
                  <div key={filePath} className="rule-profile-temp-item" title={filePath}>
                    <span className="rule-profile-temp-name">{getPathBasename(filePath)}</span>
                    <button
                      type="button"
                      className="rule-profile-temp-remove"
                      onClick={() => handleRemovePath(filePath)}
                      aria-label={`Remove ${getPathBasename(filePath)}`}
                      title="Remove file"
                    >
                      <X size={12} aria-hidden="true" />
                    </button>
                  </div>
                ))}
              </div>
            )}
            <div className="rule-profile-temp-actions">
              <button
                type="button"
                className="rule-profile-browse-btn"
                onClick={() => void handleBrowseFile()}
                disabled={picking}
                title="Browse rule file"
              >
                <FolderOpen size={12} aria-hidden="true" />
                <span>Browse</span>
              </button>
              <div className="rule-profile-path-group">
                <input
                  type="text"
                  className="rule-profile-path-input"
                  value={pathInput}
                  onChange={(e) => setPathInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') {
                      e.preventDefault();
                      handleSubmitPath();
                    }
                  }}
                  placeholder="Add file path…"
                  aria-label="Add rule file path"
                />
                <button
                  type="button"
                  className="rule-profile-add-btn"
                  onClick={handleSubmitPath}
                  disabled={!pathInput.trim()}
                  title="Add file path"
                  aria-label="Add file path"
                >
                  <Plus size={13} aria-hidden="true" />
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
});
