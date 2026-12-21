import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';

const mockInvoke = vi.fn();
const mockListen = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: any[]) => mockInvoke(...args),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: any[]) => mockListen(...args),
}));

import WordbookPage from './Wordbook';

describe('WordbookPage（双向同步与只读系统词库）', () => {
  let syncCallback: ((event: { payload: any }) => void) | null = null;

  beforeEach(() => {
    mockInvoke.mockReset();
    mockListen.mockReset();
    syncCallback = null;
    mockListen.mockImplementation(async (_eventName: string, cb: any) => {
      syncCallback = cb;
      return () => {};
    });
  });

  it('在 flashasr 模式下显示同步栏、命中次数，系统词库为只读，支持手动触发同步', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_wordbook_entries') {
        return [
          { id: 1, word: 'Qwen3', source: 'system', hit_count: 5 },
          { id: 2, word: '飞音自定义词', source: 'user', hit_count: 2 },
        ];
      }
      if (cmd === 'sync_wordbook') {
        return { synced: true, feiyin_mode: true, user_id: 'Gavin01', error: null };
      }
      return null;
    });

    const config = {
      ui_language: 'Chinese',
      audio: { asr_model: 'feiyin_server' },
    };

    render(<WordbookPage config={config} updateConfig={vi.fn()} />);

    expect(await screen.findByText('Qwen3')).toBeInTheDocument();
    expect(screen.getByText('5次')).toBeInTheDocument();
    // 后端启动后在 get_wordbook_entries 触发过仅一次 invoke（保证不增加额外的挂载 invoke）
    expect(mockInvoke).toHaveBeenCalledTimes(1);

    // 系统词库标签页在 flashasr 模式下只读，不显示删除按钮
    expect(screen.getByText('系统词库由服务端统一下发，当前仅本地只读展示，暂不支持上传。')).toBeInTheDocument();
    expect(screen.queryByTitle('删除')).not.toBeInTheDocument();

    // 接收后端推送的同步状态事件
    syncCallback?.({ payload: { synced: true, feiyin_mode: true, user_id: 'Gavin01', error: null } });
    expect(await screen.findByText('已同步云端词库（Gavin01）')).toBeInTheDocument();

    // 切换到用户词库，删除按钮可用
    fireEvent.click(screen.getByRole('button', { name: '用户词库' }));
    expect(screen.getByText('飞音自定义词')).toBeInTheDocument();
    expect(screen.getByTitle('删除')).toBeInTheDocument();

    // 手动点击「立即同步」调用 sync_wordbook 并刷新词库
    fireEvent.click(screen.getByRole('button', { name: '立即同步' }));
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith('sync_wordbook'));
  });
});
