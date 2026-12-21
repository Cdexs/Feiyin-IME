import React, { useState, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getTranslations } from '../i18n';
import { errorText } from '../components/FeiyinServerPairing';

interface Entry {
  id: number;
  word: string;
  source: 'system' | 'user';
  hit_count?: number;
}

interface WordbookSyncStatus {
  synced: boolean;
  feiyin_mode: boolean;
  user_id: string;
  error?: string | null;
}

interface Props {
  config: any;
  updateConfig: (cfg: any) => void;
}

interface ErrorDialogState {
  show: boolean;
  title: string;
  message: string;
}

const closeErrorDialogState: ErrorDialogState = {
  show: false,
  title: '',
  message: '',
};

const sanitizeDialogMessage = (message: string, fallback: string) => {
  const trimmed = message.trim();
  if (!trimmed) {
    return fallback;
  }
  return trimmed
    .replace(/^tauri\.localhost\s*(显示|says)?\s*[:：-]?\s*/i, '')
    .trim() || fallback;
};

const WordbookPage: React.FC<Props> = ({ config }) => {
  const t = getTranslations(config.ui_language);
  const [activeTab, setActiveTab] = useState<'system' | 'user'>('system');
  const [entries, setEntries] = useState<Entry[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadFailed, setLoadFailed] = useState(false);
  const [showAddModal, setShowAddModal] = useState(false);
  const [newWord, setNewWord] = useState('');
  const [errorDialog, setErrorDialog] = useState<ErrorDialogState>(closeErrorDialogState);
  const [syncState, setSyncState] = useState<WordbookSyncStatus | null>(null);
  const [syncing, setSyncing] = useState(false);

  useEffect(() => {
    loadEntries();
  }, []);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    listen<WordbookSyncStatus>('wordbook-sync-state', (event) => {
      if (!disposed && event?.payload) {
        setSyncState(event.payload);
      }
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const loadEntries = async () => {
    setLoading(true);
    setLoadFailed(false);
    try {
      const data = await invoke<Entry[]>('get_wordbook_entries');
      setEntries(data);
    } catch (e) {
      console.error('Failed to load wordbook entries:', e);
      setLoadFailed(true);
      setErrorDialog({
        show: true,
        title: t.wordbook_load_failed,
        message: sanitizeDialogMessage(
          e instanceof Error ? e.message : String(e ?? ''),
          t.wordbook_load_failed_fallback
        ),
      });
    } finally {
      setLoading(false);
    }
  };

  const handleManualSync = async () => {
    setSyncing(true);
    try {
      const st = await invoke<WordbookSyncStatus>('sync_wordbook');
      if (st) setSyncState(st);
      await loadEntries();
    } catch (e) {
      const rawCode = typeof e === 'string' ? e : (e instanceof Error ? e.message : 'io');
      setSyncState((prev) => ({
        synced: false,
        feiyin_mode: prev?.feiyin_mode ?? true,
        user_id: prev?.user_id ?? '',
        error: rawCode,
      }));
    } finally {
      setSyncing(false);
    }
  };

  const isFeiyinMode = syncState ? syncState.feiyin_mode : config?.audio?.asr_model === 'feiyin_server';
  const isSystemReadOnly = activeTab === 'system' && isFeiyinMode;

  const filteredEntries = entries.filter(e => e.source === activeTab);
  const systemCount = entries.filter(e => e.source === 'system').length;
  const userCount = entries.filter(e => e.source === 'user').length;
  const total = systemCount + userCount;

  const handleDelete = async (id: number) => {
    const entry = entries.find(e => e.id === id);
    if (!entry) return;

    try {
      await invoke('delete_wordbook_entry_by_id', { id });
      setEntries(prev => prev.filter(e => e.id !== id));
    } catch (e) {
      setErrorDialog({
        show: true,
        title: t.wordbook_delete_failed_title,
        message: sanitizeDialogMessage(
          e instanceof Error ? e.message : String(e ?? ''),
          t.wordbook_delete_failed
        ),
      });
    }
  };

  const handleAdd = async () => {
    const word = newWord.trim();
    if (!word) return;

    try {
      await invoke('add_wordbook_entry', { word });
      await loadEntries();
      setNewWord('');
      setShowAddModal(false);
    } catch (e) {
      setErrorDialog({
        show: true,
        title: t.wordbook_add_failed,
        message: sanitizeDialogMessage(
          e instanceof Error ? e.message : String(e ?? ''),
          t.wordbook_add_failed_fallback
        ),
      });
    }
  };

  const renderSyncLabel = () => {
    if (syncState?.error) {
      const msg = errorText(t, syncState.error);
      return t.wordbook_sync_err.replace('{err}', msg);
    }
    if (syncState?.synced && syncState.user_id) {
      return t.wordbook_sync_ok.replace('{user_id}', syncState.user_id);
    }
    return t.voice_asr_model_feiyin;
  };

  return (
    <div className="settings-page">
      <h2 className="page-title">{t.wordbook_title}</h2>

      <div className="wordbook-stats">
        <span className="wordbook-stat-total">
          {t.wordbook_total_prefix}
          <span className="wordbook-stat-num">{total}</span>
          {t.wordbook_total_suffix}
        </span>
        <span className="wordbook-stat-divider" />
        <span className="wordbook-stat">
          {t.wordbook_system + ' ' + systemCount}
        </span>
        <span className="wordbook-stat-divider" />
        <span className="wordbook-stat">
          {t.wordbook_user + ' ' + userCount}
        </span>
      </div>

      {isFeiyinMode && (
        <div className="wordbook-sync-bar">
          <div className={`wordbook-sync-info ${syncState?.error ? 'error' : ''}`}>
            <span
              className={`wordbook-sync-dot ${syncState?.error ? 'err' : syncState?.synced ? 'ok' : ''}`}
            />
            <span>{renderSyncLabel()}</span>
          </div>
          <button
            type="button"
            className="btn btn-secondary btn-sm"
            onClick={handleManualSync}
            disabled={syncing || loading}
          >
            {syncing ? t.wordbook_syncing : t.wordbook_sync_btn}
          </button>
        </div>
      )}

      <div className="wordbook-tabs">
        <button
          className={`wordbook-tab ${activeTab === 'system' ? 'active' : ''}`}
          onClick={() => setActiveTab('system')}
        >
          {t.wordbook_system}
        </button>
        <button
          className={`wordbook-tab ${activeTab === 'user' ? 'active' : ''}`}
          onClick={() => setActiveTab('user')}
        >
          {t.wordbook_user}
        </button>
        <button
          className={`wordbook-add-inline ${activeTab !== 'user' ? 'disabled' : ''}`}
          onClick={() => activeTab === 'user' && setShowAddModal(true)}
          disabled={activeTab !== 'user'}
          title={t.wordbook_add_entry}
        >
          +
        </button>
      </div>

      {isSystemReadOnly && (
        <div className="wordbook-readonly-banner">{t.wordbook_system_readonly_hint}</div>
      )}

      <div className="wordbook-content">
        {loading ? (
          <div className="wordbook-loading">{t.wordbook_loading}</div>
        ) : loadFailed ? (
          <div className="wordbook-empty wordbook-empty-failed">
            <div className="wordbook-empty-icon">⚠</div>
            <div className="wordbook-empty-title">{t.wordbook_load_failed}</div>
            <div className="wordbook-empty-desc">{t.wordbook_load_failed_hint}</div>
            <button className="btn btn-primary btn-accent" onClick={loadEntries}>
              {t.wordbook_retry}
            </button>
          </div>
        ) : filteredEntries.length === 0 ? (
          <div className="wordbook-empty">
            <div className="wordbook-empty-icon">📝</div>
            <div className="wordbook-empty-title">
              {activeTab === 'system' ? t.wordbook_empty_system : t.wordbook_empty_user}
            </div>
          </div>
        ) : (
          <div className="wordbook-labels">
            {filteredEntries.map(entry => (
              <span className="wordbook-label" key={entry.id}>
                <span className="wordbook-label-text">{entry.word}</span>
                {typeof entry.hit_count === 'number' && entry.hit_count > 0 && (
                  <span className="wordbook-label-hits">
                    {entry.hit_count}{t.wordbook_hits_suffix}
                  </span>
                )}
                {!isSystemReadOnly && (
                  <button
                    className="wordbook-label-delete"
                    onClick={() => handleDelete(entry.id)}
                    title={t.wordbook_delete}
                  >
                    ×
                  </button>
                )}
              </span>
            ))}
          </div>
        )}
      </div>

      {showAddModal && (
        <div className="modal-overlay">
          <div className="modal-dialog modal-wordbook-add" style={{ maxWidth: '420px' }} role="dialog" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <svg className="modal-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
                <line x1="8" y1="6" x2="21" y2="6" />
                <line x1="8" y1="12" x2="21" y2="12" />
                <line x1="8" y1="18" x2="21" y2="18" />
                <line x1="3" y1="6" x2="3.01" y2="6" />
                <line x1="3" y1="12" x2="3.01" y2="12" />
                <line x1="3" y1="18" x2="3.01" y2="18" />
              </svg>
              <span className="modal-title">{t.wordbook_add_entry}</span>
              <button className="modal-close" onClick={() => setShowAddModal(false)}>×</button>
            </div>
            <div className="modal-body">
              <div className="form-group">
                <label className="form-label">{t.wordbook_word}</label>
                <input
                  className="input"
                  type="text"
                  value={newWord}
                  onChange={e => setNewWord(e.target.value)}
                  placeholder={t.wordbook_word_placeholder}
                  autoFocus
                />
              </div>
              <div className="modal-hint">
                <span className="modal-hint-icon">ⓘ</span>
                <span>{t.wordbook_add_hint}</span>
              </div>
            </div>
            <div className="modal-footer">
              <button className="btn btn-secondary" onClick={() => setShowAddModal(false)}>{t.wordbook_cancel}</button>
              <button className="btn btn-primary btn-accent" onClick={handleAdd} disabled={!newWord.trim()}>{t.wordbook_add}</button>
            </div>
          </div>
        </div>
      )}

      {errorDialog.show && (
        <div className="modal-overlay" onClick={() => setErrorDialog(closeErrorDialogState)}>
          <div className="modal-dialog modal-error" role="dialog" onClick={e => e.stopPropagation()}>
            {errorDialog.title && <h3 className="modal-title">{errorDialog.title}</h3>}
            <div className="modal-body">
              <p>{errorDialog.message}</p>
            </div>
            <div className="modal-footer">
              <button className="btn btn-primary btn-accent" onClick={() => setErrorDialog(closeErrorDialogState)}>{t.wordbook_ok}</button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};

export default WordbookPage;
