// FLASH-P3-C：首次连接向导（任务书 FlashASR/collab/p3c-spec.md §2）。
// API.md v0.1.0：本机与远程 flashasr 均要求输入 user_id（无预填），远程终端同时需要 6 位数字配对码。
import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  errorText,
  PAIR_CODE_PATTERN,
  RemoteView,
  USER_ID_PATTERN,
} from './FeiyinServerPairing';

interface Props {
  t: Record<string, string>;
  config: any;
  updateConfig: (cfg: any) => void;
  /** 关闭向导（`done` = 已设好连接）。 */
  onClose: (done: boolean) => void;
}

type Busy = '' | 'local' | 'remote' | 'aliyun';

const ConnectionWizard: React.FC<Props> = ({ t, config, updateConfig, onClose }) => {
  const [localAvailable, setLocalAvailable] = useState(false);
  const [localUserId, setLocalUserId] = useState('');
  const [remoteUserId, setRemoteUserId] = useState('');
  const [pairCode, setPairCode] = useState('');
  const [code, setCode] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [busy, setBusy] = useState<Busy>('');
  const [err, setErr] = useState<{ which: Busy; text: string } | null>(null);

  useEffect(() => {
    invoke<boolean>('asr_local_detect').then((b) => setLocalAvailable(b === true)).catch(() => {});
  }, []);

  const run = async (which: Busy, fn: () => Promise<void>, failText: (code: string) => string) => {
    setBusy(which);
    setErr(null);
    try {
      await fn();
    } catch (e: any) {
      setErr({ which, text: failText(typeof e === 'string' ? e : 'io') });
    } finally {
      setBusy('');
    }
  };

  /** 选定「连 flashasr」档位（配对已由命令落盘，录音时 load_for_use 取用）。 */
  const selectServer = () => updateConfig({
    ...config,
    audio: { ...config.audio, asr_model: 'feiyin_server' },
  });

  // 1. 本机 flashasr（免配对码，需填 user_id）
  const chooseLocal = () => {
    const uid = localUserId.trim();
    if (!USER_ID_PATTERN.test(uid)) {
      setErr({ which: 'local', text: errorText(t, 'invalid_user_id') });
      return;
    }
    run('local', async () => {
      await invoke<RemoteView>('asr_local_use', { userId: uid });
      selectServer();
      await invoke('asr_remote_test');
      onClose(true);
    }, (c) => errorText(t, c));
  };

  // 2. 另一台电脑：user_id + 6 位配对码 + 连接码配对 → 测试连接 → 切档位
  const chooseRemote = () => {
    const uid = remoteUserId.trim();
    if (!USER_ID_PATTERN.test(uid)) {
      setErr({ which: 'remote', text: errorText(t, 'invalid_user_id') });
      return;
    }
    const pcode = pairCode.trim();
    if (!PAIR_CODE_PATTERN.test(pcode)) {
      setErr({ which: 'remote', text: errorText(t, 'invalid_pair_code') });
      return;
    }
    run('remote', async () => {
      await invoke<RemoteView>('asr_remote_pair_code', {
        code,
        userId: uid,
        pairCode: pcode,
      });
      await invoke('asr_remote_test');
      selectServer();
      onClose(true);
    }, (c) => errorText(t, c));
  };

  // 3. 直连阿里：测 Key → 通过才写档位 + Key
  const chooseAliyun = () => run('aliyun', async () => {
    await invoke<string>('test_qwen3_asr_connection', { apiKey: apiKey.trim() });
    updateConfig({
      ...config,
      audio: {
        ...config.audio,
        asr_model: 'fun_asr_realtime',
        asr_online_model: 'fun-asr-realtime',
        asr_online_api_key: apiKey.trim(),
      },
    });
    onClose(true);
  }, () => t.wizard_aliyun_failed);

  const errFor = (which: Busy) => err && err.which === which && (
    <div className="feiyin-alert feiyin-alert-error" role="alert">{err.text}</div>
  );

  return (
    <div className="modal-overlay">
      <div className="modal-dialog wizard-dialog" role="dialog" aria-modal="true" aria-label={t.wizard_title}>
        <div className="modal-header">
          <svg className="modal-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
            <path d="M12 1a3 3 0 00-3 3v8a3 3 0 006 0V4a3 3 0 00-3-3z" />
            <path d="M19 10v2a7 7 0 01-14 0v-2" />
          </svg>
          <span className="modal-title">{t.wizard_title}</span>
          <button className="modal-close" onClick={() => onClose(false)}>×</button>
        </div>
        <div className="modal-body wizard-body">
          <p className="wizard-intro">{t.wizard_intro}</p>

          <section className="wizard-card" data-testid="wizard-local-card">
            <div className="wizard-card-head">
              <div className="section-subtitle">{t.wizard_local_title}</div>
              <span className={`wizard-card-badge ${localAvailable ? 'ready' : 'muted'}`}>
                {localAvailable ? t.wizard_local_found : t.wizard_local_missing}
              </span>
            </div>
            {localAvailable && (
              <div className="feiyin-field">
                <label className="feiyin-field-label" htmlFor="wizard-local-user-id">
                  {t.feiyin_user_id}
                </label>
                <input
                  id="wizard-local-user-id"
                  className="input"
                  value={localUserId}
                  maxLength={12}
                  autoComplete="off"
                  placeholder={t.feiyin_user_id_placeholder}
                  onChange={(e) => setLocalUserId(e.target.value)}
                />
                <p className="feiyin-field-hint">{t.feiyin_user_id_hint}</p>
              </div>
            )}
            <div className="feiyin-actions-bar">
              <button
                type="button"
                className="btn btn-primary btn-sm"
                onClick={chooseLocal}
                disabled={!localAvailable || !localUserId.trim() || busy !== ''}
              >
                {busy === 'local' ? t.wizard_connecting : t.wizard_use}
              </button>
            </div>
            {errFor('local')}
          </section>

          <section className="wizard-card" data-testid="wizard-remote-card">
            <div className="wizard-card-head">
              <div className="section-subtitle">{t.wizard_remote_title}</div>
            </div>
            <p className="feiyin-field-hint">{t.wizard_remote_hint}</p>
            <div className="feiyin-grid-2">
              <div className="feiyin-field">
                <label className="feiyin-field-label" htmlFor="wizard-remote-user-id">
                  {t.feiyin_user_id}
                </label>
                <input
                  id="wizard-remote-user-id"
                  className="input"
                  value={remoteUserId}
                  maxLength={12}
                  autoComplete="off"
                  placeholder={t.feiyin_user_id_placeholder}
                  onChange={(e) => setRemoteUserId(e.target.value)}
                />
              </div>
              <div className="feiyin-field">
                <label className="feiyin-field-label" htmlFor="wizard-remote-pair-code">
                  {t.feiyin_pair_code}
                </label>
                <input
                  id="wizard-remote-pair-code"
                  className="input feiyin-paircode-input"
                  inputMode="numeric"
                  maxLength={6}
                  autoComplete="off"
                  value={pairCode}
                  placeholder={t.feiyin_pair_code_placeholder}
                  onChange={(e) => setPairCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
                />
              </div>
            </div>
            <p className="feiyin-field-hint">{t.feiyin_user_id_hint}</p>
            <textarea
              className="input feiyin-textarea"
              rows={3}
              value={code}
              placeholder={t.feiyin_code_placeholder}
              aria-label={t.wizard_remote_title}
              onChange={(e) => setCode(e.target.value)}
            />
            <div className="feiyin-actions-bar">
              <button
                type="button"
                className="btn btn-primary btn-sm"
                onClick={chooseRemote}
                disabled={!code.trim() || !remoteUserId.trim() || !pairCode.trim() || busy !== ''}
              >
                {busy === 'remote' ? t.wizard_connecting : t.wizard_connect}
              </button>
            </div>
            {errFor('remote')}
          </section>

          <section className="wizard-card" data-testid="wizard-aliyun-card">
            <div className="wizard-card-head">
              <div className="section-subtitle">{t.wizard_aliyun_title}</div>
            </div>
            <p className="feiyin-field-hint">{t.wizard_aliyun_hint}</p>
            <input
              type="password"
              className="input asr-key-input"
              value={apiKey}
              placeholder={t.voice_asr_online_api_key_placeholder}
              aria-label={t.wizard_aliyun_title}
              onChange={(e) => setApiKey(e.target.value)}
            />
            <div className="feiyin-actions-bar">
              <button
                type="button"
                className="btn btn-primary btn-sm"
                onClick={chooseAliyun}
                disabled={!apiKey.trim() || busy !== ''}
              >
                {busy === 'aliyun' ? t.wizard_connecting : t.wizard_connect}
              </button>
            </div>
            {errFor('aliyun')}
          </section>
        </div>
        <div className="modal-footer">
          <button type="button" className="btn btn-secondary" onClick={() => onClose(false)} disabled={busy !== ''}>
            {t.wizard_later}
          </button>
        </div>
      </div>
    </div>
  );
};

export default ConnectionWizard;
