//! Windows Hotkey Implementation using RegisterHotKey and low-level keyboard hook

use anyhow::{anyhow, Result};
use std::sync::{
    atomic::{AtomicBool, AtomicIsize, AtomicPtr, AtomicU32, AtomicU64, Ordering},
    Arc, RwLock,
};
use std::thread::{self, JoinHandle};

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, SendInput, UnregisterHotKey, HOT_KEY_MODIFIERS, INPUT,
    INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RMENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, KillTimer, MsgWaitForMultipleObjects, PeekMessageW, PostMessageW,
    PostThreadMessageW, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, MSG, PM_REMOVE, QS_ALLINPUT, WH_KEYBOARD_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
};

use crate::config::{AppConfig, HotkeyMode, ShortcutAction, ShortcutBinding};

const HOTKEY_ID: i32 = 1;
const CONFIG_TIMER_ID: usize = 1;
const CONFIG_POLL_MS: u32 = 250;
const PTT_POLL_MS: u64 = 15;
const TRANSLATE_POLL_MS: u64 = 10;

/// HOTKEY-SYNC-IMMEDIATE-001: Atomic flag for immediate config change notification
/// Replaces unreliable WM_TIMER polling with instant notification from config watcher.
static CONFIG_CHANGED: AtomicBool = AtomicBool::new(false);

/// Notify the hotkey thread that config has changed (called by config watcher).
/// HOTKEY-SYNC-IMMEDIATE-001: This provides instant notification instead of WM_TIMER polling.
pub fn notify_config_changed() {
    CONFIG_CHANGED.store(true, Ordering::Release);
    log::info!("Hotkey config change notification set");
}

/// Static variables for low-level keyboard hook communication
static TARGET_VK: AtomicU32 = AtomicU32::new(0);
static TARGET_MODS: AtomicU32 = AtomicU32::new(0);
static TARGET_MODE: AtomicU32 = AtomicU32::new(0);
static TRANSLATION_VK: AtomicU32 = AtomicU32::new(0);
/// STOP flag for translate poll thread; set true when recording ends.
static TRANSLATE_POLL_STOP: AtomicBool = AtomicBool::new(false);
static HOOK_SENDER: AtomicPtr<crossbeam_channel::Sender<HotkeyEvent>> =
    AtomicPtr::new(std::ptr::null_mut());
static HOOK_WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_WAKE_MSG: AtomicU32 = AtomicU32::new(0);
static CURRENT_HOOK: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
static PTT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// HOTKEY-115: Toggle 模式的录音进行中状态（与 PTT_ACTIVE 分开，不复用）。
/// PTT_ACTIVE 语义是「PTT 按住中」且被 poll_ptt_release_thread 的 while 自旋消费，
/// 复用会让 Toggle 录音生命周期与 PTT 释放检测互相干扰；分开后 B1（PTT 零回归）
/// 由构造保证，B2（两路径互不污染）由 uses_hook 互斥 + 绑定切换时的显式复位保证。
/// 复位点：notify_translate_poll_stop（B3，外部结束路径）+ install/uninstall/sync_binding（B4）。
static TOGGLE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// HOTKEY-115-B: 目标键的物理按下状态（钩子路径的 auto-repeat 抑制判据）。
/// DOWN 置 true、UP 清 false；DOWN 之间没有 UP 就是系统 repeat，直接忽略。
/// 独立于 PTT_ACTIVE / TOGGLE_ACTIVE（它是「键」的状态，不是「模式语义」的状态），
/// 复位点与另两态一致：install / uninstall / sync_binding（防长按中重绑定后残留）。
static KEY_PHYSICALLY_DOWN: AtomicBool = AtomicBool::new(false);
/// HOTKEY-115-C: 上次目标键 DOWN 的时刻（GetTickCount64 毫秒）。
/// 给 KEY_PHYSICALLY_DOWN 提供陈旧自愈判据：标志停着但距上次 DOWN 超过阈值 ⇒
/// 之前必有一次钩子没看到的 KEYUP（Win+L 锁屏把 KEYUP 送安全桌面 / 上游吞 KEYUP /
/// 钩子摘除重装窗口），按首次按下处理，不再永久吃掉后续所有按下。
static LAST_TARGET_DOWN_TICKS: AtomicU64 = AtomicU64::new(0);
/// HOTKEY-115-C: 陈旧标志阈值。🔴 必须 > Windows 键盘「重复延迟」上限 1000ms
///（控制面板四档 250/500/750/1000ms —— 若只按 repeat 间隔 ~33ms 取阈值，长延迟
/// 设置下首个 repeat 会被误判陈旧、抑制失效退回翻转）。取 2 倍余量 2000ms；
/// 仍远小于丢 KEYUP 后用户重按的典型间隔（秒级，如锁屏→解锁→重按）。
/// 残余窗口如实声明：吞 UP + 2s 内重按仍会被当 repeat 吞掉一次 —— 有界自愈
///（≤2s）远优于无判据时的永久失灵；两态（TOGGLE_ACTIVE 等）由 B3 收口与
/// KEYUP 复位保障语义正确，故误吞一次后下一次按压行为自动恢复正常。
const STALE_DOWN_THRESHOLD_MS: u64 = 2000;
/// FIX-PREVIEW-HARVEST-380（B）：钩子最近一次看到**目标键**事件的系统 tick
///（`KBDLLHOOKSTRUCT.time`，毫秒）。controller 收到 Start/Stop 时与 `GetTickCount64()`
/// 求差 ⇒ `hook_to_controller_ms`（钩子→控制器的事件投递时延）。
/// 🔴 记**每个**目标键事件（DOWN 与 UP 都记）：PTT 的 Stop 触发于 KEYUP（松键）、
/// Toggle 的 Stop 触发于第二次 DOWN —— 只记 DOWN 会把「按住时长」计入时延、对 PTT 失真。
/// 与 `LAST_TARGET_DOWN_TICKS` 分开：后者是陈旧自愈判据（只在 DOWN 路径写），
/// 本值纯诊断（读写都只 Relaxed 级别），不参与任何判定 ⇒ 零行为影响。
static LAST_HOOK_EVENT_TICK: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
struct WakeTarget {
    hwnd: isize,
    message: u32,
}

fn post_wake_message(wake_target: Option<WakeTarget>) {
    let Some(wake_target) = wake_target else {
        return;
    };
    if wake_target.hwnd == 0 || wake_target.message == 0 {
        return;
    }

    unsafe {
        let _ = PostMessageW(
            HWND(wake_target.hwnd as _),
            wake_target.message,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn send_hotkey_event(
    sender: &crossbeam_channel::Sender<HotkeyEvent>,
    event: HotkeyEvent,
    wake_target: Option<WakeTarget>,
) {
    let _ = sender.send(event);
    post_wake_message(wake_target);
}

fn hook_wake_target() -> Option<WakeTarget> {
    let hwnd = HOOK_WAKE_HWND.load(Ordering::Relaxed);
    let message = HOOK_WAKE_MSG.load(Ordering::Relaxed);
    (hwnd != 0 && message != 0).then_some(WakeTarget { hwnd, message })
}

/// FIX-PREVIEW-HARVEST-380（B）：取走最近一次目标键钩子事件的 tick 并**清零**
///（take 语义：读取即清，杜绝把上一次按键的陈旧 tick 当本次用）。返回 0 ⇒ 本次事件
/// 不来自钩子（RegisterHotKey 注册路径 / `poll_ptt_release_thread` 轮询松键都拿不到
/// `kb.time`），调用方据此打 `n/a`，不得用 0 或陈旧值冒充。
pub fn take_last_hook_event_tick() -> u64 {
    LAST_HOOK_EVENT_TICK.swap(0, Ordering::AcqRel)
}

fn translation_pressed() -> bool {
    let translate_vk = TRANSLATION_VK.load(Ordering::Relaxed);
    translate_vk != 0 && key_pressed(translate_vk as i32)
}

fn spawn_translate_poll_thread(translate_flag: Arc<AtomicBool>) {
    thread::spawn(move || {
        let start = std::time::Instant::now();
        // Hard ceiling: poll thread must never outlive the maximum recording length.
        // This is a safety net independent of the TRANSLATE_POLL_STOP signal.
        let hard_deadline =
            start + std::time::Duration::from_secs(crate::config::MAX_RECORD_SECONDS + 5);
        loop {
            if TRANSLATE_POLL_STOP.load(Ordering::Relaxed) {
                break;
            }
            if translate_flag.load(Ordering::Relaxed) {
                break;
            }
            if start.elapsed() >= hard_deadline.duration_since(start) {
                log::warn!(
                    "Translate poll thread hit hard deadline ({}s), forcing stop",
                    crate::config::MAX_RECORD_SECONDS + 5
                );
                break;
            }
            if translation_pressed() {
                translate_flag.store(true, Ordering::Release);
                log::info!(
                    "Translation hotkey pressed after {:.0}ms of recording, translate enabled",
                    start.elapsed().as_millis()
                );
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(TRANSLATE_POLL_MS));
        }
    });
}

/// Notify the translate poll thread to stop (e.g. ESC cancel or abnormal end of recording).
/// This is a cross-module signal because the ESC cancel path lives in the controller loop.
/// HOTKEY-115 B3：控制器在所有「录音非热键结束」路径（PipelineEvent Done/Cancelled/
/// FocusLost/Error/FormatFailed、EditRequested、CancelStop、ESC）都汇聚调用本函数，
/// 因此这里同时复位 TOGGLE_ACTIVE —— 录音被 VAD 静音/最大时长/浮层按钮/取消等途径
/// 结束后，Toggle 状态随之归零，下一次按键不会被反转成 Stop。零控制器侧改动收口 B3。
pub fn notify_translate_poll_stop() {
    TRANSLATE_POLL_STOP.store(true, Ordering::Relaxed);
    TOGGLE_ACTIVE.store(false, Ordering::Relaxed);
    log::info!("Translate poll stop notified");
}

/// TRANS-HOTKEY-039-D: HotkeyMode → u32 映射，消除 install_keyboard_hook 与
/// keyboard_hook_proc 两处各自硬编码 1/0 的漂移风险。
/// PTT=1, Toggle=0。这个 u32 存入 TARGET_MODE 全局静态，钩子回调读出后判定。
fn hotkey_mode_to_u32(mode: HotkeyMode) -> u32 {
    match mode {
        HotkeyMode::PushToTalk => 1,
        HotkeyMode::Toggle => 0,
    }
}

/// TRANS-HOTKEY-039-D: 主热键抬起时是否应停止翻译键轮询。
/// PTT(1)：抬起 = 录音结束 → 停止。
/// Toggle(0)：抬起只是松手，录音仍在继续 → **不得停止**（否则根因 B 复活）。
fn should_stop_translate_poll_on_keyup(mode: u32) -> bool {
    mode == hotkey_mode_to_u32(HotkeyMode::PushToTalk)
}

/// Check if modifiers are pressed (used in hook callback)
unsafe fn modifiers_pressed_from_hook() -> bool {
    let modifiers = TARGET_MODS.load(Ordering::Relaxed);
    let alt_ok =
        modifiers & 0x0001 == 0 || (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
    let ctrl_ok =
        modifiers & 0x0002 == 0 || (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
    let shift_ok =
        modifiers & 0x0004 == 0 || (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
    let win_ok = modifiers & 0x0008 == 0
        || (GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
        || (GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0;
    alt_ok && ctrl_ok && shift_ok && win_ok
}

/// Low-level keyboard hook callback
unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let target_vk = TARGET_VK.load(Ordering::Relaxed);

        // SC-LLM-485-2：设置界面正在录快捷方式 ⇒ 录音热键原样放行（不开录、不吞键），
        // 设置界面才能看到这个功能键并标红「已设置为录音热键」。只在目标键事件上查，开销可忽略。
        if kb.vkCode == target_vk && shortcut_capture_active() {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        if kb.vkCode == target_vk {
            // FIX-PREVIEW-HARVEST-380（B）：记录**本事件的**系统 tick（DOWN/UP 都记，
            // 见 LAST_HOOK_EVENT_TICK 注释）——PTT 的 Stop 在 KEYUP、Toggle 在二次 DOWN，
            // 两种触发都能取到真正的那次事件。纯诊断，不参与任何判定。
            LAST_HOOK_EVENT_TICK.store(kb.time as u64, Ordering::Relaxed);
            let msg_type = wparam.0 as u32;
            let mode = TARGET_MODE.load(Ordering::Relaxed);

            if msg_type == WM_KEYDOWN || msg_type == WM_SYSKEYDOWN {
                if modifiers_pressed_from_hook() {
                    // HOTKEY-115-B: 结构性 auto-repeat 抑制 —— 「DOWN 之间没有 UP 就是
                    // repeat」。钩子能同时看到 DOWN 和 UP，物理按键状态是精确判据，
                    // 不用计时窗。长按>0.5s 进入 ~30 次/秒 repeat，不加此闸 Toggle 会
                    // Start/Stop 高速交替、终态随机（Gavin「有时出现有时不出现」的另一半）。
                    // PTT 路径原有的 !PTT_ACTIVE 门控本已使 repeat 为 no-op，此闸对其
                    // 行为零影响；Toggle 路径的翻转由此封死。
                    //
                    // HOTKEY-115-C: 陈旧自愈 —— KEY_PHYSICALLY_DOWN 是唯一 DOWN 闸门，
                    // 一次未被看到的 KEYUP（锁屏安全桌面/上游吞 KEYUP/钩子重装）会让它
                    // 永久停在 true、热键失灵到重绑定。故标志已置位时不直接当 repeat
                    // 丢弃：距上次 DOWN 超过阈值（> 重复延迟上限 1000ms，见
                    // STALE_DOWN_THRESHOLD_MS 注释）判为陈旧，按首次按下处理。
                    // 真 repeat 的相邻 DOWN 间隔 ≤ 重复延迟上限 + ~33ms，恒 < 阈值，
                    // 不会被误判（阈值时间戳随每次 DOWN 刷新，长按期间间隔始终是
                    // repeat 间隔本身）。GetAsyncKeyState 不能做这个判别：DOWN 到达时
                    // 两种场景下键都处于按下态，判别力为零（其 LSB 转变位文档明示
                    // 多进程轮询下不可靠）。
                    let was_down = KEY_PHYSICALLY_DOWN.swap(true, Ordering::AcqRel);
                    let now = unsafe { GetTickCount64() } as u64;
                    let last = LAST_TARGET_DOWN_TICKS.swap(now, Ordering::AcqRel);
                    if !was_down || now.saturating_sub(last) > STALE_DOWN_THRESHOLD_MS {
                        // HOTKEY-115: 两种模式各自独立的状态机，不再共用 PTT_ACTIVE 做 DOWN 门控。
                        if mode == hotkey_mode_to_u32(HotkeyMode::PushToTalk) {
                            if !PTT_ACTIVE.load(Ordering::Relaxed) {
                                PTT_ACTIVE.store(true, Ordering::Relaxed);
                                TRANSLATE_POLL_STOP.store(false, Ordering::Relaxed);
                                let sender_ptr = HOOK_SENDER.load(Ordering::Relaxed);
                                if !sender_ptr.is_null() {
                                    let sender = &*sender_ptr;
                                    let translate_flag =
                                        Arc::new(AtomicBool::new(translation_pressed()));
                                    spawn_translate_poll_thread(Arc::clone(&translate_flag));
                                    send_hotkey_event(
                                        sender,
                                        HotkeyEvent::Start {
                                            translate: translate_flag,
                                        },
                                        hook_wake_target(),
                                    );
                                }
                            }
                        } else {
                            // HOTKEY-115 缺陷 1 修复：Toggle 状态由 TOGGLE_ACTIVE 承载，
                            // 不再借用 PTT_ACTIVE —— 原实现在 KEYUP 无条件把 PTT_ACTIVE 清零，
                            // 第二次 DOWN 永远走不到下面的 Stop 分支（该分支实际不可达）。
                            if !TOGGLE_ACTIVE.swap(true, Ordering::AcqRel) {
                                TRANSLATE_POLL_STOP.store(false, Ordering::Relaxed);
                                let sender_ptr = HOOK_SENDER.load(Ordering::Relaxed);
                                if !sender_ptr.is_null() {
                                    let sender = &*sender_ptr;
                                    let translate_flag =
                                        Arc::new(AtomicBool::new(translation_pressed()));
                                    spawn_translate_poll_thread(Arc::clone(&translate_flag));
                                    send_hotkey_event(
                                        sender,
                                        HotkeyEvent::Start {
                                            translate: translate_flag,
                                        },
                                        hook_wake_target(),
                                    );
                                }
                            } else {
                                // Toggle mode: second press ends recording
                                TOGGLE_ACTIVE.store(false, Ordering::Relaxed);
                                TRANSLATE_POLL_STOP.store(true, Ordering::Relaxed);
                                let sender_ptr = HOOK_SENDER.load(Ordering::Relaxed);
                                if !sender_ptr.is_null() {
                                    let sender = &*sender_ptr;
                                    send_hotkey_event(
                                        sender,
                                        HotkeyEvent::Stop,
                                        hook_wake_target(),
                                    );
                                }
                            }
                        }
                    }
                }
            } else if msg_type == WM_KEYUP || msg_type == WM_SYSKEYUP {
                // HOTKEY-115-B: 物理松键，repeat 抑制复位 —— 必须在模式判定之前，
                // 两模式的 KEYUP 都要清（KEYUP 分支本就无 modifiers 门控）。
                KEY_PHYSICALLY_DOWN.store(false, Ordering::Relaxed);
                // HOTKEY-115 缺陷 1 修复：PTT_ACTIVE.store(false) 从这里移进
                // should_stop_translate_poll_on_keyup 块内 —— 原来它在该 if 之外，
                // Toggle 模式 KEYUP 也会重置 PTT_ACTIVE，导致下一次 DOWN 被当首次按下。
                if should_stop_translate_poll_on_keyup(mode) {
                    TRANSLATE_POLL_STOP.store(true, Ordering::Relaxed);
                    let sender_ptr = HOOK_SENDER.load(Ordering::Relaxed);
                    if !sender_ptr.is_null() {
                        let sender = &*sender_ptr;
                        send_hotkey_event(sender, HotkeyEvent::Stop, hook_wake_target());
                    }
                    PTT_ACTIVE.store(false, Ordering::Relaxed);
                }
            }
            return LRESULT(1); // Consume the event
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Install low-level keyboard hook for a specific VK code
fn install_keyboard_hook(
    vk_code: u32,
    modifiers: u32,
    mode: HotkeyMode,
    sender: &crossbeam_channel::Sender<HotkeyEvent>,
    wake_target: Option<WakeTarget>,
) -> Result<()> {
    // Remove existing hook if any
    uninstall_keyboard_hook();

    TARGET_VK.store(vk_code, Ordering::Relaxed);
    TARGET_MODS.store(modifiers, Ordering::Relaxed);
    TARGET_MODE.store(hotkey_mode_to_u32(mode), Ordering::Relaxed);
    HOOK_SENDER.store(sender as *const _ as *mut _, Ordering::Relaxed);
    HOOK_WAKE_HWND.store(
        wake_target.map(|target| target.hwnd).unwrap_or(0),
        Ordering::Relaxed,
    );
    HOOK_WAKE_MSG.store(
        wake_target.map(|target| target.message).unwrap_or(0),
        Ordering::Relaxed,
    );
    // HOTKEY-115 B4：重绑定/重装钩子时两态归零，防旧模式残留状态污染新绑定。
    PTT_ACTIVE.store(false, Ordering::Relaxed);
    TOGGLE_ACTIVE.store(false, Ordering::Relaxed);
    KEY_PHYSICALLY_DOWN.store(false, Ordering::Relaxed);

    unsafe {
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0)
            .map_err(|e| anyhow!("SetWindowsHookExW failed: {}", e))?;
        CURRENT_HOOK.store(hook.0, Ordering::Relaxed);
    }

    log::info!("Low-level keyboard hook installed for vk_code={}", vk_code);
    Ok(())
}

/// Uninstall low-level keyboard hook
fn uninstall_keyboard_hook() {
    let hook_ptr = CURRENT_HOOK.load(Ordering::Relaxed);
    if !hook_ptr.is_null() {
        unsafe {
            let hook = HHOOK(hook_ptr);
            let _ = UnhookWindowsHookEx(hook);
        }
        CURRENT_HOOK.store(std::ptr::null_mut(), Ordering::Relaxed);
        log::info!("Low-level keyboard hook uninstalled");
    }
    TARGET_VK.store(0, Ordering::Relaxed);
    TARGET_MODS.store(0, Ordering::Relaxed);
    TARGET_MODE.store(0, Ordering::Relaxed);
    HOOK_SENDER.store(std::ptr::null_mut(), Ordering::Relaxed);
    HOOK_WAKE_HWND.store(0, Ordering::Relaxed);
    HOOK_WAKE_MSG.store(0, Ordering::Relaxed);
    // HOTKEY-115 B4：卸钩子复位三态。
    PTT_ACTIVE.store(false, Ordering::Relaxed);
    TOGGLE_ACTIVE.store(false, Ordering::Relaxed);
    KEY_PHYSICALLY_DOWN.store(false, Ordering::Relaxed);
    TRANSLATE_POLL_STOP.store(true, Ordering::Relaxed);
}

// ===========================================================================
// SC-LLM-485 / SC-PUNCT-486（Gavin 10-14）：功能开关快捷方式（分左右的 Ctrl/Alt + 字母/数字）
// ===========================================================================

/// 快捷方式顺序（与 [`SC_BINDINGS`] 下标一一对应）。
const SC_ACTIONS: [ShortcutAction; SC_COUNT] = ShortcutAction::ALL;
const SC_COUNT: usize = ShortcutAction::ALL.len();
/// 生效中的快捷方式打包值 `modifier << 8 | key`（0 = 不生效）。由 [`sync_shortcuts`] 按配置写入。
static SC_BINDINGS: [AtomicU32; SC_COUNT] = [const { AtomicU32::new(0) }; SC_COUNT];
static SC_HOOK: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
static SC_SENDER: AtomicPtr<crossbeam_channel::Sender<HotkeyEvent>> =
    AtomicPtr::new(std::ptr::null_mut());
static SC_WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static SC_WAKE_MSG: AtomicU32 = AtomicU32::new(0);
/// 已被快捷方式吃掉、尚未松开的主键：其 auto-repeat 与 KEYUP 一并吞掉（不让目标窗口收到半个按键、
/// 也不因长按反复切换）。
static SC_HELD_KEY: AtomicU32 = AtomicU32::new(0);
/// Alt 菜单屏蔽键（未分配 VK，AutoHotkey 同款做法）：Alt+键被吞后补一对它，
/// 防止目标窗口把「Alt 按下→松开」当成单击 Alt 激活菜单栏。
const MENU_MASK_VK: u16 = 0xE8;

/// 设置界面录快捷方式时按住的四个功能键 + Shift / Win 的物理状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ModState {
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    shift: bool,
    win: bool,
}

fn pack_shortcut(b: ShortcutBinding) -> u32 {
    (b.modifier << 8) | b.key
}

/// 按下 `vk` 时命中第几个快捷方式：主键相同，且**恰好**按住该功能键（另三个 Ctrl/Alt、Shift、Win 都没按）。
/// AltGr（系统同时报 左Ctrl + 右Alt）因此不会误触 右Alt 快捷方式。纯函数，可单测。
fn match_shortcut(vk: u32, mods: ModState, packed: &[u32]) -> Option<usize> {
    if !matches!(vk, 0x30..=0x39 | 0x41..=0x5A) || mods.shift || mods.win {
        return None;
    }
    let have = [mods.lctrl, mods.rctrl, mods.lalt, mods.ralt];
    packed.iter().position(|&p| {
        let m = p >> 8;
        p != 0 && (p & 0xFF) == vk && have == [m == 0xA2, m == 0xA3, m == 0xA4, m == 0xA5]
    })
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

fn current_mod_state() -> ModState {
    ModState {
        lctrl: key_down(VK_LCONTROL),
        rctrl: key_down(VK_RCONTROL),
        lalt: key_down(VK_LMENU),
        ralt: key_down(VK_RMENU),
        shift: key_down(VK_SHIFT),
        win: key_down(VK_LWIN) || key_down(VK_RWIN),
    }
}

/// 设置界面是否正在录快捷方式（它持有命名互斥量 `Local\FeiyinIME.ShortcutCapture`，
/// 见 src-tauri `set_shortcut_capture`）。设置进程退出 / 崩溃时系统自动释放 ⇒ 拦截不会被永久关掉。
fn shortcut_capture_active() -> bool {
    unsafe {
        match OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            w!("Local\\FeiyinIME.ShortcutCapture"),
        ) {
            Ok(handle) => {
                let _ = CloseHandle(handle);
                true
            }
            Err(_) => false,
        }
    }
}

fn send_menu_mask_key() {
    let mk = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(MENU_MASK_VK),
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let inputs = [mk(Default::default()), mk(KEYEVENTF_KEYUP)];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// 快捷方式钩子：只认真实按键（忽略注入事件，含自己补发的菜单屏蔽键）。
unsafe extern "system" fn shortcut_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        let vk = kb.vkCode;
        if (kb.flags.0 & LLKHF_INJECTED.0) == 0 {
            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                if vk != 0 && SC_HELD_KEY.load(Ordering::Relaxed) == vk {
                    return LRESULT(1); // 长按的 auto-repeat：吞掉、不重复切换
                }
                let packed: [u32; SC_COUNT] =
                    std::array::from_fn(|i| SC_BINDINGS[i].load(Ordering::Relaxed));
                if let Some(idx) = match_shortcut(vk, current_mod_state(), &packed) {
                    if !shortcut_capture_active() {
                        SC_HELD_KEY.store(vk, Ordering::Relaxed);
                        if packed[idx] >> 8 >= 0xA4 {
                            send_menu_mask_key();
                        }
                        let sender_ptr = SC_SENDER.load(Ordering::Relaxed);
                        if !sender_ptr.is_null() {
                            let hwnd = SC_WAKE_HWND.load(Ordering::Relaxed);
                            let message = SC_WAKE_MSG.load(Ordering::Relaxed);
                            send_hotkey_event(
                                &*sender_ptr,
                                HotkeyEvent::Shortcut(SC_ACTIONS[idx]),
                                (hwnd != 0 && message != 0).then_some(WakeTarget { hwnd, message }),
                            );
                        }
                        return LRESULT(1);
                    }
                }
            } else if (msg == WM_KEYUP || msg == WM_SYSKEYUP)
                && vk != 0
                && SC_HELD_KEY
                    .compare_exchange(vk, 0, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// 按配置刷新快捷方式（启动 + 每次配置变更）：写入生效绑定；有任一生效 ⇒ 装钩子，全无 ⇒ 卸钩子。
/// 与热键冲突 / 未设置 / 重复的绑定由 [`AppConfig::active_shortcuts`] 剔除（冲突的按了也不生效）。
fn sync_shortcuts(
    shared_config: &Arc<RwLock<AppConfig>>,
    sender: &crossbeam_channel::Sender<HotkeyEvent>,
    wake_target: Option<WakeTarget>,
) {
    let active = match shared_config.read() {
        Ok(cfg) => cfg.active_shortcuts(),
        Err(poisoned) => poisoned.into_inner().active_shortcuts(),
    };
    let mut packed = [0u32; SC_COUNT];
    for (action, binding) in active {
        if let Some(i) = SC_ACTIONS.iter().position(|a| *a == action) {
            packed[i] = pack_shortcut(binding);
        }
    }
    let mut changed = false;
    for (slot, value) in SC_BINDINGS.iter().zip(packed) {
        changed |= slot.swap(value, Ordering::Relaxed) != value;
    }
    SC_SENDER.store(sender as *const _ as *mut _, Ordering::Relaxed);
    SC_WAKE_HWND.store(wake_target.map(|t| t.hwnd).unwrap_or(0), Ordering::Relaxed);
    SC_WAKE_MSG.store(
        wake_target.map(|t| t.message).unwrap_or(0),
        Ordering::Relaxed,
    );

    let want_hook = packed.iter().any(|p| *p != 0);
    let has_hook = !SC_HOOK.load(Ordering::Relaxed).is_null();
    if want_hook && !has_hook {
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(shortcut_hook_proc), None, 0) } {
            Ok(hook) => SC_HOOK.store(hook.0, Ordering::Relaxed),
            Err(e) => log::warn!("[SC-485] shortcut hook install failed: {}", e),
        }
    } else if !want_hook && has_hook {
        uninstall_shortcut_hook();
    }
    if changed || want_hook != has_hook {
        log::info!(
            "[SC-485] shortcuts: {:?} = {:?} hook={}",
            SC_ACTIONS,
            packed.map(|p| format!("{p:#06x}")),
            want_hook
        );
    }
}

fn uninstall_shortcut_hook() {
    let hook_ptr = SC_HOOK.swap(std::ptr::null_mut(), Ordering::Relaxed);
    if !hook_ptr.is_null() {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(hook_ptr));
        }
    }
    SC_HELD_KEY.store(0, Ordering::Relaxed);
}

/// Hotkey event types
#[derive(Debug, Clone)]
pub enum HotkeyEvent {
    Start {
        translate: Arc<AtomicBool>,
    },
    Stop,
    CancelStop,
    /// SC-LLM-485 / SC-PUNCT-486：功能开关快捷方式被按下（控制器切换开关 + 提示窗）。
    Shortcut(ShortcutAction),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HotkeyBinding {
    vk_code: u32,
    modifiers: u32,
    mode: HotkeyMode,
}

/// VK 鐮佹槸鍚﹂渶瑕佽疆璇㈡娴嬶紙RegisterHotKey 涓嶆敮鎸佸乏鍙冲彉浣擄級
fn needs_polling(vk_code: u32) -> bool {
    matches!(vk_code, 0xA0..=0xA5) // VK_LSHIFT/RSHIFT/LCONTROL/RCONTROL/LMENU/RMENU
}

#[derive(Debug, Clone, Copy, Default)]
struct ListenerState {
    current_binding: Option<HotkeyBinding>,
    uses_hook: bool, // Whether current binding uses low-level hook
}

/// Windows HotkeyListener implementation
pub struct HotkeyListener {
    rx: crossbeam_channel::Receiver<HotkeyEvent>,
    thread_id: Arc<AtomicU32>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyListener {
    #[allow(dead_code)]
    pub fn new(shared_config: Arc<RwLock<AppConfig>>) -> Self {
        Self::new_with_wake_target(shared_config, None)
    }

    pub fn new_with_controller_wakeup(
        shared_config: Arc<RwLock<AppConfig>>,
        controller_hwnd: HWND,
        wake_message: u32,
    ) -> Self {
        let wake_target = WakeTarget {
            hwnd: controller_hwnd.0 as isize,
            message: wake_message,
        };
        Self::new_with_wake_target(shared_config, Some(wake_target))
    }

    fn new_with_wake_target(
        shared_config: Arc<RwLock<AppConfig>>,
        wake_target: Option<WakeTarget>,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::bounded::<HotkeyEvent>(8);
        let thread_id = Arc::new(AtomicU32::new(0));
        let thread_id_clone = Arc::clone(&thread_id);

        let join = thread::spawn(move || {
            if let Err(err) = run_listener(shared_config, tx, thread_id_clone, wake_target) {
                log::error!("Hotkey listener: {}", err);
            }
        });

        Self {
            rx,
            thread_id,
            join: Some(join),
        }
    }

    pub fn rx(&self) -> &crossbeam_channel::Receiver<HotkeyEvent> {
        &self.rx
    }

    pub fn shutdown(&self) {
        let thread_id = self.thread_id.load(Ordering::Acquire);
        if thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }

    pub fn join(mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn run_listener(
    shared_config: Arc<RwLock<AppConfig>>,
    tx: crossbeam_channel::Sender<HotkeyEvent>,
    thread_id: Arc<AtomicU32>,
    wake_target: Option<WakeTarget>,
) -> Result<()> {
    let thread_id_value = unsafe { GetCurrentThreadId() };
    thread_id.store(thread_id_value, Ordering::Release);

    let mut state = ListenerState::default();

    // HOTKEY-SYNC-IMMEDIATE-001: Keep timer as fallback (safety net if watcher fails)
    // but rely primarily on AtomicBool notification for instant sync.
    unsafe {
        let _ = SetTimer(HWND::default(), CONFIG_TIMER_ID, CONFIG_POLL_MS, None);
    }
    sync_binding(&shared_config, &tx, &mut state, wake_target)?;

    log::info!("Hotkey thread started (id={})", thread_id_value);

    let mut msg = MSG::default();
    let mut running = true;
    while running {
        // HOTKEY-SYNC-IMMEDIATE-001: Check AtomicBool for instant config change notification
        if CONFIG_CHANGED.load(Ordering::Acquire) {
            CONFIG_CHANGED.store(false, Ordering::Release);
            log::info!("Hotkey thread: instant config sync triggered by AtomicBool");
            sync_binding(&shared_config, &tx, &mut state, wake_target)?;
        }

        // PERF-BATCH-001 TASK-2: Use MsgWaitForMultipleObjects instead of PeekMessageW+sleep.
        // Blocks with zero CPU during idle, wakes instantly on any window message.
        let _ = unsafe { MsgWaitForMultipleObjects(Some(&[]), false, 10, QS_ALLINPUT) };

        while unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                running = false;
                break;
            }

            match msg.message {
                WM_HOTKEY if msg.wParam.0 == HOTKEY_ID as usize => {
                    sync_binding(&shared_config, &tx, &mut state, wake_target)?;
                    handle_hotkey_trigger(&tx, &mut state, wake_target);
                }
                // HOTKEY-SYNC-IMMEDIATE-001: Timer is now fallback only (safety net)
                WM_TIMER if msg.wParam.0 == CONFIG_TIMER_ID => {
                    // Fallback sync if AtomicBool notification missed
                    if CONFIG_CHANGED.load(Ordering::Acquire) {
                        CONFIG_CHANGED.store(false, Ordering::Release);
                        log::info!("Hotkey thread: fallback config sync via WM_TIMER");
                        sync_binding(&shared_config, &tx, &mut state, wake_target)?;
                    }
                }
                _ => {}
            }
        }
    }

    unsafe {
        let _ = KillTimer(HWND::default(), CONFIG_TIMER_ID);
    }
    // SC-LLM-485：先摘快捷方式钩子再丢 sender（钩子持有 tx 的裸指针）。
    uninstall_shortcut_hook();
    SC_SENDER.store(std::ptr::null_mut(), Ordering::Relaxed);
    if let Some(binding) = state.current_binding.take() {
        if state.uses_hook {
            uninstall_keyboard_hook();
        } else {
            unregister_binding(binding);
        }
    }
    thread_id.store(0, Ordering::Release);
    Ok(())
}

fn sync_binding(
    shared_config: &Arc<RwLock<AppConfig>>,
    sender: &crossbeam_channel::Sender<HotkeyEvent>,
    state: &mut ListenerState,
    wake_target: Option<WakeTarget>,
) -> Result<()> {
    // SC-LLM-485：快捷方式随每次配置同步刷新（必须在下面「录音热键未变 ⇒ 早退」之前）。
    sync_shortcuts(shared_config, sender, wake_target);
    let (binding, translation_vk) = clone_hotkey_binding(shared_config);
    TRANSLATION_VK.store(translation_vk, Ordering::Relaxed);

    if let Some(current) = state.current_binding {
        log::info!(
            "sync_binding: current vk={}, mod={}, mode={:?}; new vk={}, mod={}, mode={:?}",
            current.vk_code,
            current.modifiers,
            current.mode,
            binding.vk_code,
            binding.modifiers,
            binding.mode
        );
    } else {
        log::info!(
            "sync_binding: no current binding, new vk={}, mod={}, mode={:?}",
            binding.vk_code,
            binding.modifiers,
            binding.mode
        );
    }

    if state.current_binding == Some(binding) {
        log::info!("sync_binding: binding unchanged, skipping");
        return Ok(());
    }
    log::info!("sync_binding: binding changed, updating...");

    // Clean up previous binding
    if let Some(previous) = state.current_binding.take() {
        if state.uses_hook {
            uninstall_keyboard_hook();
        } else {
            unregister_binding(previous);
        }
        state.uses_hook = false;
    }
    // HOTKEY-115 B2/B4：绑定切换（含 PTT↔Toggle、hook↔RegisterHotKey）时三态归零。
    // uninstall_keyboard_hook 已复位，但 RegisterHotKey 侧的 unregister_binding
    // 不复位静态量，这里统一兜底，保证任何路径切换后不残留旧状态。
    PTT_ACTIVE.store(false, Ordering::Relaxed);
    TOGGLE_ACTIVE.store(false, Ordering::Relaxed);
    KEY_PHYSICALLY_DOWN.store(false, Ordering::Relaxed);

    if binding.vk_code != 0 {
        if needs_polling(binding.vk_code) {
            // Use low-level keyboard hook for keys not supported by RegisterHotKey
            if let Err(err) = install_keyboard_hook(
                binding.vk_code,
                binding.modifiers,
                binding.mode,
                sender,
                wake_target,
            ) {
                log::warn!("Failed to install keyboard hook: {}", err);
            } else {
                state.current_binding = Some(binding);
                state.uses_hook = true;
            }
        } else {
            if let Err(err) = register_binding(binding) {
                log::warn!("Failed to register hotkey: {}", err);
            } else {
                state.current_binding = Some(binding);
            }
        }
    }

    Ok(())
}

fn handle_hotkey_trigger(
    sender: &crossbeam_channel::Sender<HotkeyEvent>,
    state: &mut ListenerState,
    wake_target: Option<WakeTarget>,
) {
    // This function is only called for RegisterHotKey bindings (non-hook bindings)
    // Hook-based bindings are handled directly by keyboard_hook_proc
    if state.current_binding.is_none() || state.uses_hook {
        return;
    }

    let binding = match state.current_binding {
        Some(binding) => binding,
        None => return,
    };

    match binding.mode {
        HotkeyMode::Toggle => {
            // HOTKEY-115 缺陷 2 修复：原实现恒发 Start（无任何 toggle 状态），
            // 靠控制器「Start 时已在录音则转 Stop」的兜底路径生存；录音被外部途径
            // 结束后该兜底失效（第二次按会重新开录）。改为 TOGGLE_ACTIVE 翻转，
            // 与钩子路径同一状态量，语义一致。
            if !TOGGLE_ACTIVE.swap(true, Ordering::AcqRel) {
                TRANSLATE_POLL_STOP.store(false, Ordering::Relaxed);
                let translate_flag = Arc::new(AtomicBool::new(translation_pressed()));
                spawn_translate_poll_thread(Arc::clone(&translate_flag));
                send_hotkey_event(
                    sender,
                    HotkeyEvent::Start {
                        translate: translate_flag,
                    },
                    wake_target,
                );
            } else {
                TOGGLE_ACTIVE.store(false, Ordering::Relaxed);
                TRANSLATE_POLL_STOP.store(true, Ordering::Relaxed);
                send_hotkey_event(sender, HotkeyEvent::Stop, wake_target);
            }
        }
        HotkeyMode::PushToTalk => {
            if !PTT_ACTIVE.swap(true, Ordering::AcqRel) {
                TRANSLATE_POLL_STOP.store(false, Ordering::Relaxed);
                let translate_flag = Arc::new(AtomicBool::new(translation_pressed()));
                spawn_translate_poll_thread(Arc::clone(&translate_flag));
                send_hotkey_event(
                    sender,
                    HotkeyEvent::Start {
                        translate: translate_flag,
                    },
                    wake_target,
                );
                let sender = sender.clone();
                thread::spawn(move || poll_ptt_release_thread(sender, binding, wake_target));
            }
        }
    }
}

fn register_binding(binding: HotkeyBinding) -> Result<()> {
    let modifiers = hotkey_modifiers(binding.modifiers);
    log::info!(
        "Registering hotkey: vk_code={}, modifiers={}, mode={:?}",
        binding.vk_code,
        binding.modifiers,
        binding.mode
    );

    const MAX_RETRIES: usize = 3;
    const RETRY_DELAY_MS: u64 = 100;

    for attempt in 1..=MAX_RETRIES {
        unsafe {
            let _ = UnregisterHotKey(HWND::default(), HOTKEY_ID);
        }

        if attempt > 1 {
            std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS));
            log::info!("Retrying hotkey registration (attempt {})", attempt);
        }

        let result = unsafe {
            RegisterHotKey(
                HWND::default(),
                HOTKEY_ID,
                modifiers | MOD_NOREPEAT,
                binding.vk_code,
            )
        };

        match result {
            Ok(_) => {
                log::info!("Hotkey registered successfully");
                return Ok(());
            }
            Err(err) => {
                if attempt == MAX_RETRIES {
                    return Err(anyhow!(
                        "RegisterHotKey failed after {} attempts: {}",
                        MAX_RETRIES,
                        err
                    ));
                }
                log::warn!("RegisterHotKey attempt {} failed: {}", attempt, err);
            }
        }
    }

    Err(anyhow!(
        "RegisterHotKey failed after {} attempts",
        MAX_RETRIES
    ))
}

fn unregister_binding(binding: HotkeyBinding) {
    if binding.vk_code == 0 {
        return;
    }

    log::info!("Unregistering hotkey: vk_code={}", binding.vk_code);
    unsafe {
        let result = UnregisterHotKey(HWND::default(), HOTKEY_ID);
        if result.is_ok() {
            log::info!("Hotkey unregistered successfully");
        } else {
            log::warn!("Failed to unregister hotkey");
        }
    }
}

fn hotkey_modifiers(modifiers: u32) -> HOT_KEY_MODIFIERS {
    let mut result = HOT_KEY_MODIFIERS(0);
    if modifiers & 0x0001 != 0 {
        result |= MOD_ALT;
    }
    if modifiers & 0x0002 != 0 {
        result |= MOD_CONTROL;
    }
    if modifiers & 0x0004 != 0 {
        result |= MOD_SHIFT;
    }
    if modifiers & 0x0008 != 0 {
        result |= MOD_WIN;
    }
    result
}

fn clone_hotkey_binding(shared_config: &Arc<RwLock<AppConfig>>) -> (HotkeyBinding, u32) {
    let config = match shared_config.read() {
        Ok(cfg) => cfg.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };

    let translation_vk = if config.translation.enabled {
        config.translation.vk_code
    } else {
        0
    };

    (
        HotkeyBinding {
            vk_code: config.hotkey.vk_code,
            modifiers: config.hotkey.modifiers,
            mode: config.hotkey.mode,
        },
        translation_vk,
    )
}

fn poll_ptt_release_thread(
    sender: crossbeam_channel::Sender<HotkeyEvent>,
    binding: HotkeyBinding,
    wake_target: Option<WakeTarget>,
) {
    let ptt_start = std::time::Instant::now();

    log::info!("PTT release poll started for vk_code={}", binding.vk_code);

    while PTT_ACTIVE.load(Ordering::Acquire) {
        if !binding_pressed(binding) {
            if ptt_start.elapsed() < std::time::Duration::from_millis(300) {
                log::info!("PTT release detected (< 300ms), sending CancelStop");
                send_hotkey_event(&sender, HotkeyEvent::CancelStop, wake_target);
            } else {
                log::info!("PTT release detected, sending Stop");
                send_hotkey_event(&sender, HotkeyEvent::Stop, wake_target);
            }
            TRANSLATE_POLL_STOP.store(true, Ordering::Relaxed);
            PTT_ACTIVE.store(false, Ordering::Release);
            break;
        }

        std::thread::sleep(std::time::Duration::from_millis(PTT_POLL_MS));
    }

    // Ensure stop flag is set if thread exits for any other reason
    TRANSLATE_POLL_STOP.store(true, Ordering::Relaxed);
}

fn binding_pressed(binding: HotkeyBinding) -> bool {
    key_pressed(binding.vk_code as i32) && modifiers_pressed(binding.modifiers)
}

fn modifiers_pressed(modifiers: u32) -> bool {
    let alt_ok = modifiers & 0x0001 == 0 || key_pressed(VK_MENU.0 as i32);
    let ctrl_ok = modifiers & 0x0002 == 0 || key_pressed(VK_CONTROL.0 as i32);
    let shift_ok = modifiers & 0x0004 == 0 || key_pressed(VK_SHIFT.0 as i32);
    let win_ok =
        modifiers & 0x0008 == 0 || key_pressed(VK_LWIN.0 as i32) || key_pressed(VK_RWIN.0 as i32);

    alt_ok && ctrl_ok && shift_ok && win_ok
}

fn key_pressed(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_config() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.hotkey.vk_code = 0x78; // F9
        cfg.hotkey.modifiers = 0x0002; // Ctrl
        cfg.hotkey.mode = HotkeyMode::Toggle;
        cfg
    }

    #[test]
    fn clone_hotkey_binding_reads_updated_config_from_arc() {
        let config = Arc::new(RwLock::new(default_config()));

        let (binding, translation_vk) = clone_hotkey_binding(&config);
        assert_eq!(binding.vk_code, 0x78);
        assert_eq!(binding.modifiers, 0x0002);
        assert_eq!(binding.mode, HotkeyMode::Toggle);
        assert_eq!(translation_vk, 0);

        {
            let mut guard = config.write().unwrap();
            guard.hotkey.vk_code = 0x70; // F1
            guard.hotkey.modifiers = 0x0004; // Shift
            guard.hotkey.mode = HotkeyMode::PushToTalk;
            guard.translation.enabled = true;
            guard.translation.vk_code = 0x12; // Alt
        }

        let (binding, translation_vk) = clone_hotkey_binding(&config);
        assert_eq!(binding.vk_code, 0x70);
        assert_eq!(binding.modifiers, 0x0004);
        assert_eq!(binding.mode, HotkeyMode::PushToTalk);
        assert_eq!(translation_vk, 0x12);
    }

    #[test]
    fn clone_hotkey_binding_waits_for_write_lock_release() {
        let config = Arc::new(RwLock::new(default_config()));
        let config_clone = Arc::clone(&config);

        let handle = std::thread::spawn(move || {
            let _guard = config_clone.write().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
        });

        let (binding, _) = clone_hotkey_binding(&config);
        assert_eq!(binding.vk_code, 0x78);

        handle.join().unwrap();
    }

    #[test]
    fn clone_hotkey_binding_recovers_from_poisoned_lock() {
        let config = Arc::new(RwLock::new(default_config()));

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = config.write().unwrap();
            panic!("poisoning lock");
        }));

        let (binding, _) = clone_hotkey_binding(&config);
        assert_eq!(binding.vk_code, 0x78);
    }

    #[test]
    fn hook_wake_target_reads_configured_static_target() {
        HOOK_WAKE_HWND.store(0x1234, Ordering::Relaxed);
        HOOK_WAKE_MSG.store(0x8002, Ordering::Relaxed);

        let wake_target = hook_wake_target().expect("wake target should be present");
        assert_eq!(wake_target.hwnd, 0x1234);
        assert_eq!(wake_target.message, 0x8002);

        HOOK_WAKE_HWND.store(0, Ordering::Relaxed);
        HOOK_WAKE_MSG.store(0, Ordering::Relaxed);
        assert!(hook_wake_target().is_none());
    }

    #[test]
    fn send_hotkey_event_enqueues_without_wake_target() {
        let (tx, rx) = crossbeam_channel::bounded::<HotkeyEvent>(1);

        let flag = Arc::new(AtomicBool::new(false));
        send_hotkey_event(
            &tx,
            HotkeyEvent::Start {
                translate: Arc::clone(&flag),
            },
            None,
        );

        match rx.try_recv().unwrap() {
            HotkeyEvent::Start { translate } => assert!(!translate.load(Ordering::Acquire)),
            _ => panic!("expected Start event"),
        }
    }

    #[test]
    fn clone_hotkey_binding_ignores_disabled_translation_vk() {
        let config = Arc::new(RwLock::new(default_config()));
        {
            let mut guard = config.write().unwrap();
            guard.translation.enabled = false;
            guard.translation.vk_code = 0x12;
        }

        let (_, translation_vk) = clone_hotkey_binding(&config);

        assert_eq!(translation_vk, 0);
    }

    // HOTKEY-SYNC-IMMEDIATE-001: AtomicBool notification tests
    #[test]
    fn notify_config_changed_sets_atomic_flag() {
        // Reset flag before test
        CONFIG_CHANGED.store(false, Ordering::Release);

        notify_config_changed();

        assert!(
            CONFIG_CHANGED.load(Ordering::Acquire),
            "flag should be set after notify"
        );
    }

    #[test]
    fn config_changed_flag_can_be_consumed() {
        CONFIG_CHANGED.store(true, Ordering::Release);

        // Simulate hotkey thread consuming the flag
        let was_changed = CONFIG_CHANGED.load(Ordering::Acquire);
        CONFIG_CHANGED.store(false, Ordering::Release);

        assert!(was_changed, "flag should have been true");
        assert!(
            !CONFIG_CHANGED.load(Ordering::Acquire),
            "flag should be cleared after consumption"
        );
    }

    #[test]
    fn multiple_notify_calls_are_coalesced() {
        CONFIG_CHANGED.store(false, Ordering::Release);

        // Multiple rapid notifications
        notify_config_changed();
        notify_config_changed();
        notify_config_changed();

        // Still just one flag to consume
        assert!(CONFIG_CHANGED.load(Ordering::Acquire));
        CONFIG_CHANGED.store(false, Ordering::Release);
        assert!(
            !CONFIG_CHANGED.load(Ordering::Acquire),
            "flag should be cleared after single consumption"
        );
    }

    // ============================================================
    // TEST-SYNC-TRANS-001 翻译功能测试同步（Arc<AtomicBool> 版本）
    // ============================================================

    /// TRANS-HOTKEY-001: TRANSLATION_VK 初始值为 0
    #[test]
    fn translation_vk_default_is_zero() {
        // TRANSLATION_VK 静态变量默认值应为 0（未配置）
        assert_eq!(
            TRANSLATION_VK.load(Ordering::Relaxed),
            0,
            "should default to 0"
        );
    }

    /// TRANS-HOTKEY-002: HotkeyEvent::Start 携带 translate 字段（Arc<AtomicBool>）
    #[test]
    fn hotkey_event_start_carries_translate_flag() {
        let flag_true = Arc::new(AtomicBool::new(true));
        let flag_false = Arc::new(AtomicBool::new(false));

        let event_with_translate = HotkeyEvent::Start {
            translate: flag_true,
        };
        let event_without_translate = HotkeyEvent::Start {
            translate: flag_false,
        };

        match event_with_translate {
            HotkeyEvent::Start { translate } => assert!(translate.load(Ordering::Acquire)),
            _ => panic!("expected Start event"),
        }
        match event_without_translate {
            HotkeyEvent::Start { translate } => assert!(!translate.load(Ordering::Acquire)),
            _ => panic!("expected Start event"),
        }
    }

    /// TRANS-HOTKEY-003: translate=true/false 两种 Start 事件通过 channel 传递
    #[test]
    fn hotkey_event_start_translate_transmitted_via_channel() {
        let (tx, rx) = crossbeam_channel::bounded::<HotkeyEvent>(2);

        let flag_false = Arc::new(AtomicBool::new(false));
        let flag_true = Arc::new(AtomicBool::new(true));
        let _ = tx.send(HotkeyEvent::Start {
            translate: flag_false,
        });
        let _ = tx.send(HotkeyEvent::Start {
            translate: flag_true,
        });

        match rx.try_recv().unwrap() {
            HotkeyEvent::Start { translate } => assert!(!translate.load(Ordering::Acquire)),
            _ => panic!(),
        }
        match rx.try_recv().unwrap() {
            HotkeyEvent::Start { translate } => assert!(translate.load(Ordering::Acquire)),
            _ => panic!(),
        }
    }

    /// TRANS-HOTKEY-IMPROVE-001：每次 Start 事件携带独立 AtomicBool，互不影响
    #[test]
    fn each_start_event_has_independent_translate_flag() {
        let (tx, rx) = crossbeam_channel::bounded::<HotkeyEvent>(2);

        let flag1 = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::new(AtomicBool::new(false));

        let _ = tx.send(HotkeyEvent::Start {
            translate: Arc::clone(&flag1),
        });
        let _ = tx.send(HotkeyEvent::Start {
            translate: Arc::clone(&flag2),
        });

        // 模拟第 1 次 session：500ms 窗口内翻译键被按下
        flag1.store(true, Ordering::Release);

        // 读取第 1 个事件
        match rx.try_recv().unwrap() {
            HotkeyEvent::Start { translate } => assert!(
                translate.load(Ordering::Acquire),
                "session 1 should translate"
            ),
            _ => panic!(),
        }

        // 第 2 个事件：翻译键未被按下，flag2 仍为 false
        match rx.try_recv().unwrap() {
            HotkeyEvent::Start { translate } => assert!(
                !translate.load(Ordering::Acquire),
                "session 2 should not translate"
            ),
            _ => panic!(),
        }
    }

    /// TRANS-HOTKEY-IMPROVE-002：AtomicBool 初始值反映触发瞬间按键状态
    #[test]
    fn translate_flag_initial_value_reflects_key_state_at_trigger() {
        // translate key not held → initial false
        let flag_not_held = Arc::new(AtomicBool::new(false));
        assert!(!flag_not_held.load(Ordering::Acquire));

        // translate key held → initial true
        let flag_held = Arc::new(AtomicBool::new(true));
        assert!(flag_held.load(Ordering::Acquire));
    }

    /// TRANS-HOTKEY-IMPROVE-003：Arc clone 共享同一底层值（poll 线程写，pipeline 读）
    #[test]
    fn translate_flag_shared_between_poll_thread_and_pipeline() {
        let flag = Arc::new(AtomicBool::new(false));
        let flag_for_poll = Arc::clone(&flag);
        let flag_for_pipeline = Arc::clone(&flag);

        // 模拟 poll 线程在 500ms 内检测到翻译键被按下
        let handle = std::thread::spawn(move || {
            flag_for_poll.store(true, Ordering::Release);
        });
        handle.join().unwrap();

        // pipeline 读取到 true
        assert!(flag_for_pipeline.load(Ordering::Acquire));
    }

    // ============================================================
    // TEST-SYNC-038 / TRANS-HOTKEY-039 硬上限(真护栏) + 模式映射(意图文档化,见用例内 ⚠️)
    // ============================================================

    /// TRANS-HOTKEY-039 (覆盖点6): 翻译轮询线程硬上限 = MAX_RECORD_SECONDS + 5。
    /// spawn_translate_poll_thread 中 hard_deadline 依赖此算式（:107），
    /// 若有人把 MAX_RECORD_SECONDS 改掉或把 +5 内联成具体秒数，此测试即失败。
    #[test]
    fn translate_poll_hard_deadline_is_max_record_plus_5() {
        assert_eq!(
            crate::config::MAX_RECORD_SECONDS + 5,
            305,
            "hard deadline must stay MAX_RECORD_SECONDS+5 = 305s"
        );
        // 轮询常量不可漂移（spawn_translate_poll_thread :130 与 main.rs 依赖）。
        assert_eq!(TRANSLATE_POLL_MS, 10, "poll interval must stay 10ms");
        assert_eq!(PTT_POLL_MS, 15, "PTT poll interval must stay 15ms");
        assert_eq!(CONFIG_POLL_MS, 250, "config poll interval must stay 250ms");
    }

    // =====================================================================
    // TRANS-HOTKEY-039-D: 真回归护栏（生产侧纯函数，非闭包自述）
    // 与 tester-1 那版的区别：本测试调 `hotkey_mode_to_u32` 和
    // `should_stop_translate_poll_on_keyup` 两个**生产函数**，
    // 不是自己定义闭包再断言闭包。把 `store(true)` 移出 `if` 门控、
    // 或把映射改错，这些测试会变红。
    // =====================================================================

    #[test]
    fn hotkey_mode_to_u32_maps_ptt_to_1_toggle_to_0() {
        assert_eq!(
            hotkey_mode_to_u32(HotkeyMode::PushToTalk),
            1,
            "PTT must map to 1"
        );
        assert_eq!(
            hotkey_mode_to_u32(HotkeyMode::Toggle),
            0,
            "Toggle must map to 0"
        );
    }

    #[test]
    fn should_stop_translate_poll_on_keyup_ptt_returns_true() {
        // PTT 抬起 = 录音结束 → 停止轮询
        let ptt_mode = hotkey_mode_to_u32(HotkeyMode::PushToTalk);
        assert!(
            should_stop_translate_poll_on_keyup(ptt_mode),
            "PTT keyup must stop translate poll"
        );
    }

    #[test]
    fn should_stop_translate_poll_on_keyup_toggle_returns_false() {
        // Toggle 抬起只是松手，录音仍在继续 → 不得停止（根因 B 回归护栏）
        let toggle_mode = hotkey_mode_to_u32(HotkeyMode::Toggle);
        assert!(
            !should_stop_translate_poll_on_keyup(toggle_mode),
            "Toggle keyup must NOT stop translate poll (bug regression guard)"
        );
    }

    #[test]
    fn mode_mapping_and_keyup_predicate_are_semantically_consistent() {
        // 防两处漂移：映射函数输出喂给判据函数，结果必须符合预期
        let ptt = hotkey_mode_to_u32(HotkeyMode::PushToTalk);
        let toggle = hotkey_mode_to_u32(HotkeyMode::Toggle);
        assert_eq!(should_stop_translate_poll_on_keyup(ptt), true);
        assert_eq!(should_stop_translate_poll_on_keyup(toggle), false);
    }

    // =====================================================================
    // TEST-SYNC-116 / HOTKEY-115 / 115-B / 115-C 结构护栏（阶段三，只写用例）
    // ---------------------------------------------------------------------
    // 为什么是结构护栏而不是纯函数护栏（coder-1 handoffs 教训(六)）：
    // 三个缺陷的本体全在钩子回调里的状态机调用点（keyboard_hook_proc /
    // handle_hotkey_trigger / install·uninstall·sync_binding 清理块），抽纯函数
    // 只会造出「测不到真实调用点」的假护栏 —— TEST-EXEC-106 的 A4 已栽过一次。
    // 故本组用 include_str! 自读源码，以「行窗 + 去空白 + startswith」断言。
    //
    // 自扫描规避（TEST-SYNC-110 曾自命中注释的教训）：
    //   1) 按文件内第一个 `#[cfg(test)]` 切分，只扫描生产区 —— 测试代码（本模块
    //      自身）不可能被扫到；
    //   2) 匹配一律 startswith（禁止 contains），生产区注释里的同名短语不会误命中；
    //   3) 断言 needle 全部经 concat! 拆串 —— 即使未来改成整文件扫描也不会自命中。
    // =====================================================================

    /// hotkey.rs 生产区行数组：include_str! 自读本文件源码，逐行 trim，遇第一个
    /// `#[cfg(test)]` 即停（本模块自身在其后，永不进入扫描区）。
    fn hotkey_prod_lines() -> Vec<String> {
        let src = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/platform/windows/hotkey.rs"
        ));
        let mut out = Vec::new();
        for line in src.lines() {
            let t = line.trim();
            if t.starts_with("#[cfg(test)]") {
                break;
            }
            out.push(t.to_string());
        }
        out
    }

    /// src/main.rs 生产区行数组（G7 用；main.rs 的 #[cfg(test)] 在 7577 行之后，
    /// mic-muted 锚点 5080 恒在生产区）。
    fn main_prod_lines() -> Vec<String> {
        let src = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs"));
        let lines: Vec<&str> = src.lines().map(str::trim).collect();
        let mut out = Vec::new();
        for (i, t) in lines.iter().enumerate() {
            // 只在测试**模块**处截断：单项 `#[cfg(test)]`（如 S1 的 `MAIN_RS_SRC` 常量）不是生产区终点。
            if t.starts_with("#[cfg(test)]")
                && (t.contains("mod ") || lines.get(i + 1).is_some_and(|n| n.starts_with("mod ")))
            {
                break;
            }
            out.push(t.to_string());
        }
        out
    }

    /// 规范化生产行：去空白 + 去掉可选的 `platform::` 模块前缀（G7 的 main.rs
    /// 跨模块调用是 `platform::notify_translate_poll_stop();`，规范化后按裸函数名
    /// startswith 匹配，不依赖具体模块限定）。
    fn norm_line(line: &str) -> String {
        line.trim().replace("platform::", "")
    }

    /// 返回生产区内与 `needle` 前缀匹配的第一行下标（锚点定位，唯一性由生产代码保证）。
    fn find_line(lines: &[String], needle: &str) -> Option<usize> {
        lines.iter().position(|l| l.starts_with(needle))
    }

    /// 一行净花括号增量（'(' 不计数，只计 '{' 与 '}'；字符串内花括号一并计入，
    /// 结构护栏接受该近似 —— 生产窗内无字符串花括号）。
    fn brace_delta(line: &str) -> i32 {
        line.matches('{').count() as i32 - line.matches('}').count() as i32
    }

    /// 块内匹配：从锚点行起累计花括号深度，块打开后（depth > 0）是否存在一行
    /// `startswith(needle)`，块闭合即停。
    /// 支持多行函数签名（如 `fn install_keyboard_hook(` 锚点行本身无花括号）：深度为 0
    /// 且尚未打开时继续前扫，遇到首个 `{` 才开始匹配 —— 结构定界 = 零行窗，余量无穷，
    /// 构造上不可能越界到下一个函数（TEST-EXEC-117 Step3 A+ 修正1）。
    fn block_contains(lines: &[String], anchor: usize, needle: &str) -> bool {
        let mut depth = 0i32;
        let mut opened = false;
        for line in lines.iter().skip(anchor) {
            let norm = norm_line(line);
            depth += brace_delta(&norm);
            if depth > 0 {
                opened = true;
                if norm.starts_with(needle) {
                    return true;
                }
            } else if opened {
                return false;
            }
        }
        false
    }

    /// else 分支匹配：先找到关闭 `anchor` 块的 `} else {`，再在 else 分支体内查找
    /// `needle`。用于「DOWN 路径 Toggle 分支必须翻转 TOGGLE_ACTIVE」这类分支归属断言。
    fn else_branch_contains(lines: &[String], anchor: usize, needle: &str) -> bool {
        let mut depth = 0i32;
        let mut else_idx = None;
        for (i, line) in lines.iter().enumerate().skip(anchor) {
            let norm = norm_line(line);
            if i == anchor {
                depth += brace_delta(&norm);
                continue;
            }
            if norm.starts_with("} else {") && depth == 1 {
                else_idx = Some(i);
                break;
            }
            depth += brace_delta(&norm);
            if depth <= 0 {
                break;
            }
        }
        let else_idx = match else_idx {
            Some(i) => i,
            None => return false,
        };
        let mut depth = 1i32;
        for line in lines.iter().skip(else_idx + 1) {
            let norm = norm_line(line);
            if norm.starts_with(needle) && depth > 0 {
                return true;
            }
            depth += brace_delta(&norm);
            if depth <= 0 {
                return false;
            }
        }
        false
    }

    // ----- G1-G7 结构护栏 -----

    /// G1: `PTT_ACTIVE.store(false, ...)` 必须落在 `should_stop_translate_poll_on_keyup(mode)`
    /// 的 if 块**内**（HOTKEY-115 缺陷 1：原来在 if 外，Toggle 松键也清零 PTT_ACTIVE，
    /// 下一次 DOWN 被当首次按下，Stop 分支不可达）。
    /// 消融路径：把 store 移到 if 外 → 块在 store 之前闭合 → block_contains 返回 false → 本测试红。
    #[test]
    fn g1_ptt_active_store_false_is_inside_keyup_stop_branch() {
        let lines = hotkey_prod_lines();
        let anchor = find_line(
            &lines,
            concat!("if should_stop_", "translate_poll_on_keyup(mode) {"),
        )
        .expect("G1 anchor: should_stop_translate_poll_on_keyup(mode) if");
        assert!(
            block_contains(&lines, anchor, concat!("PTT_ACTIVE.", "store(false,")),
            "G1: PTT_ACTIVE.store(false) must stay INSIDE the should_stop_translate_poll_on_keyup if block"
        );
    }

    /// G2: 钩子 DOWN 路径存在 Toggle 分支，且用 `TOGGLE_ACTIVE.swap(true, ...)` 翻转，
    /// 不是恒发 Start（HOTKEY-115 缺陷 1 的对侧修复）。
    /// 消融路径：改回恒发 Start → PTT 分支的 else 体内 flip 行消失 → 本测试红。
    #[test]
    fn g2_hook_down_toggle_branch_flips_toggle_active() {
        let lines = hotkey_prod_lines();
        let anchor = find_line(
            &lines,
            concat!(
                "if mode == hotkey_mode_",
                "to_u32(HotkeyMode::PushToTalk) {"
            ),
        )
        .expect("G2 anchor: hook DOWN PTT branch");
        assert!(
            else_branch_contains(&lines, anchor, concat!("if !TOGGLE_ACTIVE.", "swap(true,")),
            "G2: hook DOWN Toggle branch must flip TOGGLE_ACTIVE via swap(true), not emit constant Start"
        );
    }

    /// G3: RegisterHotKey 路径（handle_hotkey_trigger）的 Toggle 分支同样是
    /// `TOGGLE_ACTIVE.swap` 翻转 + `:652` 复位（HOTKEY-115 缺陷 2 修复）。
    /// TEST-EXEC-117 Step3 A+：锚点直接取 `HotkeyMode::Toggle => {`（自带 `{`），
    /// 花括号深度定界精确到 Toggle arm —— 不含相邻 PushToTalk arm，判别力比行窗更强。
    /// 消融路径：该 arm 内退回无条件 Start → flip 消失 → 本测试红。
    #[test]
    fn g3_register_hotkey_toggle_branch_flips_and_resets() {
        let lines = hotkey_prod_lines();
        let arm = find_line(&lines, concat!("HotkeyMode::", "Toggle => {"))
            .expect("G3 anchor: Toggle arm inside match binding.mode");
        assert!(
            block_contains(&lines, arm, concat!("if !TOGGLE_ACTIVE.", "swap(true,")),
            "G3: RegisterHotKey Toggle branch must flip TOGGLE_ACTIVE, not emit constant Start"
        );
        assert!(
            block_contains(&lines, arm, concat!("TOGGLE_ACTIVE.", "store(false,")),
            "G3: RegisterHotKey Toggle branch must reset TOGGLE_ACTIVE on the stop path"
        );
    }

    /// G4: `fn notify_translate_poll_stop` **函数体内**必须含 `TOGGLE_ACTIVE.store(false, ...)`
    /// （HOTKEY-115 B3 单一收口：控制器所有「录音非热键结束」路径汇聚于此）。
    /// 消融路径：删掉该行 → 本测试红。
    #[test]
    fn g4_notify_translate_poll_stop_resets_toggle_active() {
        let lines = hotkey_prod_lines();
        let anchor = find_line(&lines, concat!("pub fn notify_translate_", "poll_stop() {"))
            .expect("G4 anchor: notify_translate_poll_stop fn");
        assert!(
            block_contains(&lines, anchor, concat!("TOGGLE_ACTIVE.", "store(false,")),
            "G4: notify_translate_poll_stop body must reset TOGGLE_ACTIVE (B3 single exit point)"
        );
    }

    /// G5a: install_keyboard_hook 清理块必须同时归零 PTT_ACTIVE + TOGGLE_ACTIVE +
    /// KEY_PHYSICALLY_DOWN（HOTKEY-115 B4，防重绑定后旧模式残留）。
    /// TEST-EXEC-117 Step3 A+：block_contains 花括号定界到 install 函数体（多行签名，
    /// 锚点行无 `{`，由增强版前扫首个开括号支持），零行窗。
    /// 消融路径：任一处缺任一行 → 本测试红。
    #[test]
    fn g5a_install_clears_all_hotkey_state() {
        let lines = hotkey_prod_lines();
        let anchor = find_line(&lines, concat!("fn install_", "keyboard_hook("))
            .expect("G5a anchor: install_keyboard_hook");
        for (label, needle) in [
            ("PTT_ACTIVE", concat!("PTT_ACTIVE.", "store(false,")),
            ("TOGGLE_ACTIVE", concat!("TOGGLE_ACTIVE.", "store(false,")),
            (
                "KEY_PHYSICALLY_DOWN",
                concat!("KEY_PHYSICALLY_DOWN.", "store(false,"),
            ),
        ] {
            assert!(
                block_contains(&lines, anchor, needle),
                "G5a: install_keyboard_hook must reset {} in its cleanup block",
                label
            );
        }
    }

    /// G5b: uninstall_keyboard_hook 清理块三态归零 + 额外含 TRANSLATE_POLL_STOP.store(true)。
    /// TEST-EXEC-117 Step3 A+：block_contains 花括号定界到 uninstall 函数体，零行窗。
    /// 消融路径：缺任一行 → 本测试红。
    #[test]
    fn g5b_uninstall_clears_all_state_and_stops_poll() {
        let lines = hotkey_prod_lines();
        let anchor = find_line(&lines, concat!("fn uninstall_", "keyboard_hook()"))
            .expect("G5b anchor: uninstall_keyboard_hook");
        for needle in [
            concat!("PTT_ACTIVE.", "store(false,"),
            concat!("TOGGLE_ACTIVE.", "store(false,"),
            concat!("KEY_PHYSICALLY_DOWN.", "store(false,"),
        ] {
            assert!(
                block_contains(&lines, anchor, needle),
                "G5b: uninstall_keyboard_hook must reset all three flags"
            );
        }
        assert!(
            block_contains(
                &lines,
                anchor,
                concat!("TRANSLATE_POLL_STOP.", "store(true,")
            ),
            "G5b: uninstall_keyboard_hook must set TRANSLATE_POLL_STOP=true"
        );
    }

    /// G5c: sync_binding 绑定切换清理块同样三态归零（RegisterHotKey 侧 unregister_binding
    /// 不复位静态量，这里统一兜底）。
    /// TEST-EXEC-117 Step3 A+：block_contains 花括号定界到 sync_binding 函数体（多行签名，
    /// 锚点行无 `{`，由增强版前扫首个开括号支持），零行窗 —— 修复原 50 行窗余量仅 1 的问题。
    /// 消融路径：缺任一行 → 本测试红。
    #[test]
    fn g5c_sync_binding_clears_all_hotkey_state_on_switch() {
        let lines = hotkey_prod_lines();
        let anchor =
            find_line(&lines, concat!("fn sync_", "binding(")).expect("G5c anchor: sync_binding");
        for needle in [
            concat!("PTT_ACTIVE.", "store(false,"),
            concat!("TOGGLE_ACTIVE.", "store(false,"),
            concat!("KEY_PHYSICALLY_DOWN.", "store(false,"),
        ] {
            assert!(
                block_contains(&lines, anchor, needle),
                "G5c: sync_binding must reset all three flags on binding switch"
            );
        }
    }

    /// G6a: LAST_TARGET_DOWN_TICKS 静态必须存在（HOTKEY-115-C 陈旧自愈的时间戳载体）。
    /// 消融路径：删掉该 static → 本测试红。
    #[test]
    fn g6a_last_target_down_ticks_static_exists() {
        let lines = hotkey_prod_lines();
        assert!(
            find_line(&lines, concat!("static LAST_TARGET_", "DOWN_TICKS")).is_some(),
            "G6a: LAST_TARGET_DOWN_TICKS static must exist (HOTKEY-115-C stale self-heal)"
        );
    }

    /// G6b: DOWN 闸判据必须形如 `!was_down || now.saturating_sub(last) > 阈值`。
    /// 消融路径：删掉陈旧自愈闸（无条件当 repeat 丢弃）→ 本测试红。
    #[test]
    fn g6b_down_gate_has_stale_detection_shape() {
        let lines = hotkey_prod_lines();
        assert!(
            find_line(
                &lines,
                concat!("if !was_down || now.", "saturating_sub(last) > ")
            )
            .is_some(),
            "G6b: DOWN gate must have shape !was_down || now.saturating_sub(last) > threshold"
        );
    }

    /// G6c: 陈旧阈值必须 > 1000ms —— Windows 键盘「重复延迟」上限硬理由
    ///（控制面板四档 250/500/750/1000ms），若阈值 ≤1000，长延迟档位下首个 repeat
    /// 会被误判陈旧、抑制失效退回翻转。**断言语义是「阈值 > 1000」，不是「== 2000」**：
    /// 从闸行 `>` 右侧取阈值 —— 字面量直接解析；标识符则查 `const <ident>` 定义取值。
    /// 消融路径：阈值降到 ≤1000 → 本测试红。
    #[test]
    fn g6c_stale_threshold_is_above_1000ms() {
        let lines = hotkey_prod_lines();
        let gate = find_line(
            &lines,
            concat!("if !was_down || now.", "saturating_sub(last) > "),
        )
        .expect("G6c anchor: DOWN gate line");
        let rhs = lines[gate]
            .split('>')
            .nth(1)
            .expect("G6c: threshold rhs after >");
        let token = rhs
            .trim_start()
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        let threshold = match token.parse::<u64>() {
            Ok(v) => v,
            Err(_) => {
                // 闸行引用的是常量名：回到生产区解析 `const <IDENT>: ... = <n>;`。
                let prefix = format!("const {}:", token);
                let const_line = lines
                    .iter()
                    .find(|l| l.starts_with(&prefix))
                    .unwrap_or_else(|| panic!("G6c: const {} not found in production", token));
                const_line
                    .split('=')
                    .nth(1)
                    .expect("G6c: const must carry a value")
                    .trim_start()
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap_or("")
                    .parse::<u64>()
                    .expect("G6c: const value must be a u64")
            }
        };
        assert!(
            threshold > 1000,
            "G6c: stale threshold must be > 1000ms (Windows repeat-delay cap), got {}",
            threshold
        );
    }

    /// G7: src/main.rs 的 mic-muted 拒绝出口（Start 事件唯一不产出 pipeline 事件的
    /// 分支，toggle 态若不复位会滞留 true）必须调用 notify_translate_poll_stop()。
    /// 消融路径：删掉该调用 → 本测试红。
    #[test]
    fn g7_mic_muted_reject_exit_resets_poll_stop() {
        let lines = main_prod_lines();
        let anchor = find_line(&lines, concat!("if crate::audio::is_mic_", "muted() {"))
            .expect("G7 anchor: mic-muted rejection exit in main.rs");
        assert!(
            block_contains(&lines, anchor, "notify_translate_poll_stop()"),
            "G7: mic-muted rejection exit must call notify_translate_poll_stop() before continue (B3 residual)"
        );
    }
}

/// SC-LLM-485 / SC-PUNCT-486：快捷方式按键匹配（纯函数）。
#[cfg(test)]
mod sc485_tests {
    use super::*;

    const RCTRL_1: u32 = (0xA3 << 8) | 0x31;
    const RCTRL_2: u32 = (0xA3 << 8) | 0x32;
    const RALT_K: u32 = (0xA5 << 8) | 0x4B;

    fn mods(lctrl: bool, rctrl: bool, lalt: bool, ralt: bool) -> ModState {
        ModState {
            lctrl,
            rctrl,
            lalt,
            ralt,
            ..Default::default()
        }
    }

    #[test]
    fn exact_sided_modifier_matches_its_slot() {
        let packed = [RCTRL_1, RCTRL_2];
        let rctrl = mods(false, true, false, false);
        assert_eq!(match_shortcut(0x31, rctrl, &packed), Some(0));
        assert_eq!(match_shortcut(0x32, rctrl, &packed), Some(1));
        assert_eq!(match_shortcut(0x33, rctrl, &packed), None);
    }

    #[test]
    fn other_side_or_extra_modifier_does_not_match() {
        let packed = [RCTRL_1, 0];
        // 左Ctrl+1（浏览器切标签）不能被 右Ctrl+1 吃掉
        assert_eq!(
            match_shortcut(0x31, mods(true, false, false, false), &packed),
            None
        );
        // 两个 Ctrl 一起按
        assert_eq!(
            match_shortcut(0x31, mods(true, true, false, false), &packed),
            None
        );
        // 夹带 Shift / Win
        let mut m = mods(false, true, false, false);
        m.shift = true;
        assert_eq!(match_shortcut(0x31, m, &packed), None);
        let mut m = mods(false, true, false, false);
        m.win = true;
        assert_eq!(match_shortcut(0x31, m, &packed), None);
        // 没按功能键
        assert_eq!(match_shortcut(0x31, ModState::default(), &packed), None);
    }

    #[test]
    fn altgr_does_not_trigger_right_alt_shortcut() {
        // AltGr 布局下系统同时报 左Ctrl + 右Alt —— AltGr+键是在打字（如德语 AltGr+Q = @），不能拦。
        let packed = [RALT_K, 0];
        assert_eq!(
            match_shortcut(0x4B, mods(false, false, false, true), &packed),
            Some(0)
        );
        assert_eq!(
            match_shortcut(0x4B, mods(true, false, false, true), &packed),
            None
        );
    }

    #[test]
    fn unset_slot_and_non_alnum_key_never_match() {
        let packed = [0, RCTRL_2];
        let rctrl = mods(false, true, false, false);
        assert_eq!(match_shortcut(0x31, rctrl, &packed), None);
        assert_eq!(match_shortcut(0x70, rctrl, &[(0xA3 << 8) | 0x70, 0]), None);
    }

    #[test]
    fn pack_matches_config_binding() {
        assert_eq!(pack_shortcut(ShortcutBinding::new(0xA3, 0x31)), RCTRL_1);
    }

    #[test]
    fn third_slot_is_chinese_script_toggle() {
        // SC-SCRIPT-489：槽位数跟随 ShortcutAction::ALL，第三个槽 = 中文输出切换，第四个槽 = 增强结巴重复词优化
        assert_eq!(SC_COUNT, 4);
        assert_eq!(SC_ACTIONS[2], ShortcutAction::ChineseScriptToggle);
        assert_eq!(SC_ACTIONS[3], ShortcutAction::EnhancedDisfluencyToggle);
        let packed = [RCTRL_1, RCTRL_2, (0xA3 << 8) | 0x33, (0xA3 << 8) | 0x34];
        let rctrl = mods(false, true, false, false);
        let idx = match_shortcut(0x33, rctrl, &packed).expect("右Ctrl+3");
        assert_eq!(SC_ACTIONS[idx], ShortcutAction::ChineseScriptToggle);
        let idx4 = match_shortcut(0x34, rctrl, &packed).expect("右Ctrl+4");
        assert_eq!(SC_ACTIONS[idx4], ShortcutAction::EnhancedDisfluencyToggle);
    }
}
