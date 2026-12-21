import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';

const mockInvoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: any[]) => mockInvoke(...args),
}));

import FeiyinServerPairing, { errorText } from './FeiyinServerPairing';
import { zhHans } from '../i18n/zh-Hans';

const t = zhHans as unknown as Record<string, string>;

const UNPAIRED = {
  paired: false,
  bound: false,
  needs_user_id: false,
  lan: '',
  wan: '',
  fingerprint: '',
  mode: 'auto' as const,
  user_id: '',
  device_name: '',
  computer_name: 'OFFICE-PC',
  local: false,
};

const PAIRED_LOCAL = {
  paired: true,
  bound: true,
  needs_user_id: false,
  lan: '127.0.0.1:7860',
  wan: '',
  fingerprint: 'a'.repeat(64),
  mode: 'lan' as const,
  user_id: 'Gavin01',
  device_name: 'OFFICE-PC',
  computer_name: 'OFFICE-PC',
  local: true,
};

describe('FeiyinServerPairing（API.md v0.1.0）', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
  });

  it('未配对时展示空白 user_id 输入框（无预填）、指定小号提示、以及 6 位配对码输入框', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'asr_remote_get') return UNPAIRED;
      if (cmd === 'asr_local_detect') return false;
      return null;
    });

    const onPairedChange = vi.fn();
    render(<FeiyinServerPairing t={t} onPairedChange={onPairedChange} />);

    const uidInput = (await screen.findByLabelText(t.feiyin_user_id)) as HTMLInputElement;
    expect(uidInput.value).toBe('');
    expect(screen.getByText('用户ID作为跨终端词库等信息关联id，本人其他终端配对需输入相同用户ID')).toBeInTheDocument();

    const pairCodeInput = screen.getByLabelText(t.feiyin_pair_code) as HTMLInputElement;
    fireEvent.change(pairCodeInput, { target: { value: '12a34567' } });
    expect(pairCodeInput.value).toBe('123456');
    expect(onPairedChange).toHaveBeenCalledWith(false);
  });

  it('已本机配对时清晰显示并可一键复制 user_id，支持测试容量显示与清空云端声纹', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText },
      configurable: true,
    });

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'asr_remote_get') return PAIRED_LOCAL;
      if (cmd === 'asr_local_detect') return true;
      if (cmd === 'asr_remote_test') return { net: 'lan', ms: 4, free_sessions: 3, max_sessions: 4 };
      if (cmd === 'asr_reset_voiceprint') return null;
      return null;
    });

    render(<FeiyinServerPairing t={t} onPairedChange={vi.fn()} />);

    expect(await screen.findByTestId('paired-user-id')).toHaveTextContent('Gavin01');
    fireEvent.click(screen.getByRole('button', { name: t.feiyin_copy_user_id }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('Gavin01'));
    expect(screen.getByRole('button', { name: t.feiyin_copied_user_id })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: t.feiyin_test }));
    expect(await screen.findByText('连接成功（本机，4 毫秒，可用会话 3/4）')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: t.feiyin_voiceprint_reset }));
    expect(screen.getByText(t.feiyin_voiceprint_reset_title)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: t.feiyin_voiceprint_reset_confirm }));
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('asr_reset_voiceprint'));
    expect(await screen.findByText(t.feiyin_voiceprint_reset_ok)).toBeInTheDocument();
  });

  it('新版错误码均映射为独立友好文案', () => {
    expect(errorText(t, 'InvalidPairCode')).toBe(t.feiyin_err_invalid_pair_code);
    expect(errorText(t, 'InvalidUserId')).toBe(t.feiyin_err_invalid_user_id);
    expect(errorText(t, 'UserMismatch')).toBe(t.feiyin_err_user_mismatch);
    expect(errorText(t, 'MissingDeviceInfo')).toBe(t.feiyin_err_device_info);
    expect(errorText(t, 'DeviceMismatch')).toBe(t.feiyin_err_device_mismatch);
    expect(errorText(t, 'protocol_mismatch')).toBe(t.feiyin_err_protocol_mismatch);
  });
});
