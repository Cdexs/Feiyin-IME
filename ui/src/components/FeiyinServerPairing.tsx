// ASR-SERVER-491 S8：语音页「flashasr 识别服务」配对面板。
// API.md v0.1.0：强制要求 user_id（无预填）+ 远程终端 6 位配对码 + 即时 pair-terminal 绑定 + 声纹清空。
import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';

type NetMode = 'auto' | 'lan' | 'wan';

export interface RemoteView {
  paired: boolean;
  bound?: boolean;
  needs_user_id?: boolean;
  lan: string;
  wan: string;
  fingerprint: string;
  mode: NetMode;
  user_id?: string;
  device_name: string;
  computer_name: string;
  /** FLASH-P3-C：连的是本机 flashasr。 */
  local?: boolean;
}

interface Probed {
  fingerprint: string;
  endpoint: string;
}

interface TestResultView {
  net: string;
  ms: number;
  max_sessions?: number | null;
  active_sessions?: number | null;
  free_sessions?: number | null;
}

interface Props {
  t: Record<string, string>;
  /** 配对状态变化（语音页离开时据此决定是否回落档位）。 */
  onPairedChange: (paired: boolean) => void;
}

export const USER_ID_PATTERN = /^[A-Za-z][A-Za-z0-9]{0,11}$/;
export const PAIR_CODE_PATTERN = /^\d{6}$/;

/** 指纹每 4 位一组，方便与对方窗口逐段核对。 */
export function formatFingerprint(fp: string): string {
  return (fp.match(/.{1,4}/g) || []).join(' ');
}

/** 后端错误码 → 文案键（不把内部错误原文上屏）。FLASH-P3-C：导出给首次连接向导 / 输出优化页共用。 */
export function errorText(t: Record<string, string>, code: string): string {
  switch (code) {
    case 'bad_code': return t.feiyin_err_bad_code;
    case 'bad_address': return t.feiyin_err_bad_address;
    case 'missing_key': return t.feiyin_err_missing_key;
    case 'bad_fingerprint': return t.feiyin_err_bad_fingerprint;
    case 'invalid_user_id':
    case 'InvalidUserId': return t.feiyin_err_invalid_user_id;
    case 'invalid_pair_code':
    case 'InvalidPairCode': return t.feiyin_err_invalid_pair_code;
    case 'UserMismatch': return t.feiyin_err_user_mismatch;
    case 'MissingDeviceInfo': return t.feiyin_err_device_info;
    case 'DeviceMismatch': return t.feiyin_err_device_mismatch;
    case 'protocol_mismatch': return t.feiyin_err_protocol_mismatch;
    case 'unreachable': return t.feiyin_err_unreachable;
    case 'fingerprint_mismatch': return t.feiyin_err_fingerprint_mismatch;
    case 'InvalidKey':
    case 'KeyRevoked':
    case 'KeyExpired': return t.feiyin_err_key;
    case 'ServicePaused': return t.feiyin_err_paused;
    case 'not_paired': return t.feiyin_not_paired;
    case 'no_local': return t.feiyin_err_no_local;
    default: return t.feiyin_err_io;
  }
}

const FeiyinServerPairing: React.FC<Props> = ({ t, onPairedChange }) => {
  const [view, setView] = useState<RemoteView | null>(null);
  const [repairing, setRepairing] = useState(false);
  const [tab, setTab] = useState<'code' | 'manual'>('code');
  // 按要求 user_id 绝不预填，直接留空让用户输入
  const [userId, setUserId] = useState('');
  const [pairCode, setPairCode] = useState('');
  const [code, setCode] = useState('');
  const [lan, setLan] = useState('');
  const [wan, setWan] = useState('');
  const [key, setKey] = useState('');
  const [probed, setProbed] = useState<Probed | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState('');
  const [deviceName, setDeviceName] = useState('');
  const [statusNotice, setStatusNotice] = useState('');
  const [copiedUid, setCopiedUid] = useState(false);
  const [confirmVoiceprintReset, setConfirmVoiceprintReset] = useState(false);
  // FLASH-P3-C：本机是否装了 flashasr（装了且当前连的不是本机 ⇒ 显示「改用本机」）。
  const [localAvailable, setLocalAvailable] = useState(false);

  const apply = (v: RemoteView) => {
    setView(v);
    setDeviceName(v.device_name);
    onPairedChange(v.paired);
  };

  useEffect(() => {
    invoke<RemoteView>('asr_remote_get').then((v) => { if (v) apply(v); }).catch(() => {});
    Promise.resolve()
      .then(() => invoke<boolean>('asr_local_detect'))
      .then((b) => setLocalAvailable(b === true))
      .catch(() => {});
  }, []);

  const run = async (fn: () => Promise<void>) => {
    setBusy(true);
    setErr('');
    try {
      await fn();
    } catch (e: any) {
      setErr(typeof e === 'string' ? e : 'io');
    } finally {
      setBusy(false);
    }
  };

  const finishPairing = (v: RemoteView) => {
    apply(v);
    setRepairing(false);
    setCode('');
    setPairCode('');
    setUserId('');
    setKey('');
    setProbed(null);
    setStatusNotice('');
  };

  const validateUserIdBeforeCall = (): string | null => {
    const uid = userId.trim();
    if (!USER_ID_PATTERN.test(uid)) {
      setErr('invalid_user_id');
      return null;
    }
    return uid;
  };

  const pairWithCode = () => {
    const uid = validateUserIdBeforeCall();
    if (!uid) return;
    const pcode = pairCode.trim();
    if (!PAIR_CODE_PATTERN.test(pcode)) {
      setErr('invalid_pair_code');
      return;
    }
    run(async () => {
      finishPairing(await invoke<RemoteView>('asr_remote_pair_code', {
        code,
        userId: uid,
        pairCode: pcode,
      }));
    });
  };

  const probe = () => {
    const uid = validateUserIdBeforeCall();
    if (!uid) return;
    const pcode = pairCode.trim();
    if (!PAIR_CODE_PATTERN.test(pcode)) {
      setErr('invalid_pair_code');
      return;
    }
    run(async () => {
      setProbed(await invoke<Probed>('asr_remote_probe', { lan, wan, key }));
    });
  };

  const confirmManual = () => {
    const uid = validateUserIdBeforeCall();
    if (!uid) return;
    const pcode = pairCode.trim();
    if (!PAIR_CODE_PATTERN.test(pcode)) {
      setErr('invalid_pair_code');
      return;
    }
    run(async () => {
      finishPairing(await invoke<RemoteView>('asr_remote_pair_manual', {
        lan,
        wan,
        key,
        fingerprint: probed!.fingerprint,
        userId: uid,
        pairCode: pcode,
      }));
    });
  };

  const update = (mode: NetMode, name: string) => run(async () => {
    apply(await invoke<RemoteView>('asr_remote_update', { mode, deviceName: name }));
  });

  const test = () => run(async () => {
    setStatusNotice('');
    const r = await invoke<TestResultView>('asr_remote_test');
    const net = view?.local ? t.feiyin_local : r.net === 'lan' ? t.asr_net_lan : t.asr_net_wan;
    if (typeof r.free_sessions === 'number' && typeof r.max_sessions === 'number') {
      setStatusNotice(
        t.feiyin_test_ok_cap
          .replace('{net}', net)
          .replace('{ms}', String(r.ms))
          .replace('{free}', String(r.free_sessions))
          .replace('{max}', String(r.max_sessions))
      );
    } else {
      setStatusNotice(t.feiyin_test_ok.replace('{net}', net).replace('{ms}', String(r.ms)));
    }
  });

  // FLASH-P3-C：改用本机 flashasr（免配对码，但仍要求用户 ID）。
  const switchToLocal = () => {
    const uid = validateUserIdBeforeCall();
    if (!uid) return;
    run(async () => {
      finishPairing(await invoke<RemoteView>('asr_local_use', { userId: uid }));
    });
  };

  const handleResetVoiceprint = () => run(async () => {
    setStatusNotice('');
    await invoke('asr_reset_voiceprint');
    setConfirmVoiceprintReset(false);
    setStatusNotice(t.feiyin_voiceprint_reset_ok);
  });

  const handleCopyUserId = async () => {
    if (!view?.user_id) return;
    try {
      await navigator.clipboard?.writeText(view.user_id);
      setCopiedUid(true);
      setTimeout(() => setCopiedUid(false), 1800);
    } catch {
      // Clipboard API unavailable in non-DOM/restricted context
    }
  };

  if (!view) return null;
  const showForm = !view.paired || repairing;
  const canUseLocal = localAvailable && !view.local;

  const netOptions: [NetMode, string][] = [
    ['auto', t.feiyin_net_auto],
    ['lan', t.feiyin_net_lan],
    ['wan', t.feiyin_net_wan],
  ];

  const userIdField = (
    <div className="feiyin-identity-card">
      <label className="feiyin-field-label" htmlFor="feiyin-user-id-input">
        {t.feiyin_user_id}
      </label>
      <input
        id="feiyin-user-id-input"
        className="input"
        value={userId}
        maxLength={12}
        autoComplete="off"
        placeholder={t.feiyin_user_id_placeholder}
        aria-label={t.feiyin_user_id}
        onChange={(e) => setUserId(e.target.value)}
      />
      <p className="feiyin-field-hint">{t.feiyin_user_id_hint}</p>
    </div>
  );

  const pairCodeField = (
    <div className="feiyin-field">
      <label className="feiyin-field-label" htmlFor="feiyin-pair-code-input">
        {t.feiyin_pair_code}
      </label>
      <input
        id="feiyin-pair-code-input"
        className="input feiyin-paircode-input"
        inputMode="numeric"
        maxLength={6}
        autoComplete="off"
        value={pairCode}
        placeholder={t.feiyin_pair_code_placeholder}
        aria-label={t.feiyin_pair_code}
        onChange={(e) => setPairCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
      />
      <p className="feiyin-field-hint">{t.feiyin_pair_code_hint}</p>
    </div>
  );

  return (
    <div className="feiyin-panel">
      {!showForm && (
        <>
          <div className="feiyin-status-banner">
            <div className="feiyin-status-main">
              <span className="feiyin-status-dot" />
              <span className="feiyin-status-title">
                {view.local ? t.feiyin_local_paired : t.feiyin_remote_paired}
              </span>
              <span className="feiyin-status-badge">{t.feiyin_paired}</span>
            </div>

            {view.user_id && (
              <div className="feiyin-userid-chip">
                <span>{t.feiyin_user_id}{t.asr_colon}</span>
                <span className="feiyin-userid-value" data-testid="paired-user-id">{view.user_id}</span>
                <button
                  type="button"
                  className="feiyin-copy-btn"
                  onClick={handleCopyUserId}
                >
                  {copiedUid ? t.feiyin_copied_user_id : t.feiyin_copy_user_id}
                </button>
              </div>
            )}
          </div>

          {view.needs_user_id && (
            <div className="feiyin-alert feiyin-alert-warn" role="status">
              {t.feiyin_legacy_upgrade_hint}
            </div>
          )}

          {!view.local && (
            <div className="feiyin-meta-grid">
              {view.lan && (
                <div className="feiyin-meta-item">
                  <span className="feiyin-meta-label">{t.feiyin_lan}</span>
                  <span className="feiyin-meta-value">{view.lan}</span>
                </div>
              )}
              {view.wan && (
                <div className="feiyin-meta-item">
                  <span className="feiyin-meta-label">{t.feiyin_wan}</span>
                  <span className="feiyin-meta-value">{view.wan}</span>
                </div>
              )}
              {view.fingerprint && (
                <div className="feiyin-meta-item feiyin-meta-item-wide">
                  <span className="feiyin-meta-label">{t.asr_fingerprint}</span>
                  <code className="feiyin-fp-code">{formatFingerprint(view.fingerprint)}</code>
                </div>
              )}
            </div>
          )}

          {!view.local && (
            <div className="feiyin-field">
              <span className="feiyin-field-label">{t.feiyin_net_mode}</span>
              <div className="feiyin-segmented">
                {netOptions.map(([m, label]) => (
                  <label key={m} className={`feiyin-seg-item ${view.mode === m ? 'active' : ''}`}>
                    <input
                      type="radio"
                      name="feiyin_net_mode"
                      checked={view.mode === m}
                      onChange={() => update(m, deviceName)}
                    />
                    <span>{label}</span>
                  </label>
                ))}
              </div>
            </div>
          )}

          <div className="feiyin-field">
            <label className="feiyin-field-label" htmlFor="feiyin-device-name-input">
              {t.feiyin_device_name}
            </label>
            <input
              id="feiyin-device-name-input"
              className="input"
              value={deviceName}
              placeholder={view.computer_name}
              onChange={(e) => setDeviceName(e.target.value)}
              onBlur={() => { if (deviceName !== view.device_name) update(view.mode, deviceName); }}
            />
            <p className="feiyin-field-hint">{t.feiyin_device_name_hint}</p>
          </div>

          {canUseLocal && (
            <div className="feiyin-local-strip">
              <span className="feiyin-local-strip-text">{t.feiyin_local_connect_hint}</span>
              <div style={{ flex: '1 1 200px' }}>
                <input
                  className="input"
                  value={userId}
                  maxLength={12}
                  autoComplete="off"
                  placeholder={t.feiyin_user_id_placeholder}
                  aria-label={t.feiyin_user_id}
                  onChange={(e) => setUserId(e.target.value)}
                />
              </div>
              <button
                type="button"
                className="btn btn-secondary btn-sm"
                onClick={switchToLocal}
                disabled={busy || !userId.trim()}
              >
                {t.feiyin_use_local}
              </button>
            </div>
          )}

          <div className="feiyin-actions-bar">
            <button type="button" className="btn btn-primary btn-sm" onClick={test} disabled={busy}>
              {busy ? t.feiyin_testing : t.feiyin_test}
            </button>
            <button
              type="button"
              className="btn btn-secondary btn-sm"
              onClick={() => { setRepairing(true); setErr(''); setStatusNotice(''); }}
              disabled={busy}
            >
              {t.feiyin_repair}
            </button>
            <button
              type="button"
              className="feiyin-btn-danger-ghost"
              onClick={() => { setErr(''); setConfirmVoiceprintReset(true); }}
              disabled={busy}
            >
              {t.feiyin_voiceprint_reset}
            </button>
          </div>

          {statusNotice && (
            <div className="feiyin-result-pill success">{statusNotice}</div>
          )}
        </>
      )}

      {showForm && (
        <>
          {!view.paired && (
            <div className="feiyin-alert feiyin-alert-warn">
              {view.needs_user_id ? t.feiyin_legacy_upgrade_hint : t.feiyin_not_paired}
            </div>
          )}

          {userIdField}

          {canUseLocal && (
            <div className="feiyin-local-strip">
              <span className="feiyin-local-strip-text">{t.feiyin_local_connect_hint}</span>
              <button
                type="button"
                className="btn btn-primary btn-sm"
                onClick={switchToLocal}
                disabled={busy || !userId.trim()}
              >
                {t.feiyin_use_local}
              </button>
            </div>
          )}

          <div className="feiyin-segmented">
            {(['code', 'manual'] as const).map((k) => (
              <label key={k} className={`feiyin-seg-item ${tab === k ? 'active' : ''}`}>
                <input
                  type="radio"
                  name="feiyin_pair_tab"
                  checked={tab === k}
                  onChange={() => { setTab(k); setErr(''); setProbed(null); }}
                />
                <span>{k === 'code' ? t.feiyin_tab_code : t.feiyin_tab_manual}</span>
              </label>
            ))}
          </div>

          {tab === 'code' && (
            <>
              <div className="feiyin-field">
                <label className="feiyin-field-label" htmlFor="feiyin-code-input">
                  {t.feiyin_code_label}
                </label>
                <textarea
                  id="feiyin-code-input"
                  className="input feiyin-textarea"
                  rows={3}
                  value={code}
                  placeholder={t.feiyin_code_placeholder}
                  onChange={(e) => setCode(e.target.value)}
                />
              </div>

              {pairCodeField}

              <div className="feiyin-actions-bar">
                <button
                  type="button"
                  className="btn btn-primary btn-sm"
                  onClick={pairWithCode}
                  disabled={busy || !userId.trim() || !code.trim() || !pairCode.trim()}
                >
                  {busy ? t.feiyin_testing : t.feiyin_pair}
                </button>
                {view.paired && (
                  <button
                    type="button"
                    className="btn btn-secondary btn-sm"
                    onClick={() => { setRepairing(false); setErr(''); setProbed(null); }}
                  >
                    {t.feiyin_cancel}
                  </button>
                )}
              </div>
            </>
          )}

          {tab === 'manual' && !probed && (
            <>
              <div className="feiyin-grid-2">
                <div className="feiyin-field">
                  <span className="feiyin-field-label">{t.feiyin_lan}</span>
                  <input
                    className="input"
                    value={lan}
                    placeholder={t.feiyin_addr_placeholder}
                    onChange={(e) => setLan(e.target.value)}
                  />
                </div>
                <div className="feiyin-field">
                  <span className="feiyin-field-label">{t.feiyin_wan}</span>
                  <input
                    className="input"
                    value={wan}
                    placeholder={t.feiyin_addr_placeholder}
                    onChange={(e) => setWan(e.target.value)}
                  />
                </div>
              </div>

              <div className="feiyin-grid-2">
                <div className="feiyin-field">
                  <span className="feiyin-field-label">{t.feiyin_key}</span>
                  <input
                    className="input"
                    type="password"
                    value={key}
                    onChange={(e) => setKey(e.target.value)}
                  />
                </div>
                {pairCodeField}
              </div>

              <div className="feiyin-actions-bar">
                <button
                  type="button"
                  className="btn btn-primary btn-sm"
                  onClick={probe}
                  disabled={busy || !userId.trim() || !key.trim() || !pairCode.trim() || (!lan.trim() && !wan.trim())}
                >
                  {busy ? t.feiyin_testing : t.feiyin_next}
                </button>
                {view.paired && (
                  <button
                    type="button"
                    className="btn btn-secondary btn-sm"
                    onClick={() => { setRepairing(false); setErr(''); setProbed(null); }}
                  >
                    {t.feiyin_cancel}
                  </button>
                )}
              </div>
            </>
          )}

          {tab === 'manual' && probed && (
            <div className="feiyin-fp-verify-card">
              <span className="feiyin-field-label">{t.feiyin_confirm_fp_title}</span>
              <span className="feiyin-meta-value">{probed.endpoint}</span>
              <code className="feiyin-fp-code">{formatFingerprint(probed.fingerprint)}</code>
              <p className="feiyin-field-hint">{t.feiyin_confirm_fp_hint}</p>
              <div className="feiyin-actions-bar">
                <button type="button" className="btn btn-primary btn-sm" onClick={confirmManual} disabled={busy}>
                  {t.feiyin_confirm}
                </button>
                <button
                  type="button"
                  className="btn btn-secondary btn-sm"
                  onClick={() => setProbed(null)}
                  disabled={busy}
                >
                  {t.feiyin_cancel}
                </button>
              </div>
            </div>
          )}
        </>
      )}

      {err && (
        <div className="feiyin-alert feiyin-alert-error" role="alert">
          {errorText(t, err)}
        </div>
      )}

      {confirmVoiceprintReset && (
        <div className="modal-overlay" onClick={() => !busy && setConfirmVoiceprintReset(false)}>
          <div className="modal-dialog" style={{ maxWidth: '420px' }} role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{t.feiyin_voiceprint_reset_title}</span>
              <button className="modal-close" onClick={() => !busy && setConfirmVoiceprintReset(false)}>×</button>
            </div>
            <div className="modal-body">
              <p className="feiyin-field-hint">{t.feiyin_voiceprint_reset_desc}</p>
            </div>
            <div className="modal-footer">
              <button type="button" className="btn btn-secondary" onClick={() => setConfirmVoiceprintReset(false)} disabled={busy}>
                {t.feiyin_cancel}
              </button>
              <button type="button" className="btn btn-primary btn-accent" onClick={handleResetVoiceprint} disabled={busy}>
                {busy ? t.feiyin_voiceprint_resetting : t.feiyin_voiceprint_reset_confirm}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};

export default FeiyinServerPairing;
