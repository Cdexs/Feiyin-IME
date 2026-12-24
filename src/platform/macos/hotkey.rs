//! macOS hotkey implementation based on CGEventTap + CFRunLoop.
//!
//! 阶段 2A 对齐：
//! - 录音主热键（PushToTalk / Toggle 独立状态机，防 auto-repeat 翻转）
//! - 按住翻译键识别翻译（支持先按翻译键再按录音键，及录音期间随时按下翻译键轮询）
//! - 录音期间按 Esc 立即取消录音
//! - 功能开关全局快捷方式（支持 右Ctrl+1/2/3 默认配置及左/右 Ctrl/Option/Command + 字母/数字）
//! - 设置界面录制快捷方式期间跨进程放行门控（flock `.shortcut-capture.lock`）

use anyhow::{anyhow, Result};
use core_foundation::base::TCFType;
use core_foundation::runloop::{
    kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopRef,
};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CallbackResult, EventField, KeyCode,
};
use crossbeam_channel::Receiver;
use std::cell::RefCell;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, AtomicPtr, Ordering},
    Arc, Mutex, RwLock,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{
    AppConfig, HotkeyConfig, HotkeyMode, ShortcutAction, ShortcutBinding, TranslationConfig,
    VK_LCONTROL, VK_LMENU, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RWIN,
};

const CONFIG_POLL_INTERVAL_SECS: f64 = 0.25;
const SHORT_PRESS_THRESHOLD: Duration = Duration::from_millis(300);
const TRANSLATE_POLL_MS: u64 = 10;

// Apple HID / IOLLEvent device-dependent modifier bits in CGEventFlags.bits()
const DEV_LCTL: u64 = 0x0000_0001;
const DEV_LSHIFT: u64 = 0x0000_0002;
const DEV_RSHIFT: u64 = 0x0000_0004;
const DEV_LCMD: u64 = 0x0000_0008;
const DEV_RCMD: u64 = 0x0000_0010;
const DEV_LALT: u64 = 0x0000_0020;
const DEV_RALT: u64 = 0x0000_0040;
const DEV_RCTL: u64 = 0x0000_2000;

// 只订阅真实键盘事件。TapDisabledByTimeout / TapDisabledByUserInput 是
// core-graphics 明确标注的 "out of band" 事件（event.rs:226-229），系统无论
// mask 是否包含都会投递给回调，且其判别值 0xFFFFFFFE / 0xFFFFFFFF 远超 u64 位宽，
// 一旦进入 CGEventMaskBit!(1 << etype) 会导致 debug 下 panic、release 下掩码错位。
// 回调侧的重新启用逻辑见 TapContext::handle_event，不受本改动影响。
// 依据：MACOS-P4-PROBE-001 实机取证（2026-08-04）
const KEYBOARD_EVENTS: [CGEventType; 3] = [
    CGEventType::KeyDown,
    CGEventType::KeyUp,
    CGEventType::FlagsChanged,
];

static CONFIG_CHANGED: AtomicBool = AtomicBool::new(false);
static TRANSLATE_POLL_STOP: AtomicBool = AtomicBool::new(false);
static TOGGLE_ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORDING_ACTIVE: AtomicBool = AtomicBool::new(false);
static TRANSLATION_KEY_DOWN: AtomicBool = AtomicBool::new(false);
static HOTKEY_RUN_LOOP: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static CURRENT_TRANSLATE_FLAG: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

#[derive(Debug, Clone)]
pub enum HotkeyEvent {
    Start { translate: Arc<AtomicBool> },
    Stop,
    CancelStop,
    Shortcut(ShortcutAction),
}

/// 通知 macOS 热键监听线程立即重载配置。
pub fn notify_config_changed() {
    CONFIG_CHANGED.store(true, Ordering::Release);
    let rl = HOTKEY_RUN_LOOP.load(Ordering::Acquire);
    if !rl.is_null() {
        unsafe {
            core_foundation_sys::runloop::CFRunLoopWakeUp(
                rl as core_foundation_sys::runloop::CFRunLoopRef,
            );
        }
    }
}

/// 控制器同步录音活跃状态（供录音期间 Esc 取消判定，非录音时 Esc 原样放行）。
pub fn set_recording_active(active: bool) {
    RECORDING_ACTIVE.store(active, Ordering::Release);
}

/// 停止翻译键轮询并复位 Toggle 状态（异常结束 / Esc / 静音拦截 / 取消录音时由控制器调用）。
pub fn notify_translate_poll_stop() {
    TRANSLATE_POLL_STOP.store(true, Ordering::Release);
    TOGGLE_ACTIVE.store(false, Ordering::Release);
    if let Ok(mut g) = CURRENT_TRANSLATE_FLAG.lock() {
        *g = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HotkeyBinding {
    vk_code: u32,
    mac_keycode: u16,
    modifiers: u32,
    mode: HotkeyMode,
    primary_modifier_flag: Option<CGEventFlags>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TranslationBinding {
    enabled: bool,
    vk_code: u32,
    mac_keycode: Option<u16>,
    primary_modifier_flag: Option<CGEventFlags>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResolvedShortcut {
    action: ShortcutAction,
    modifier_vk: u32,
    mac_keycode: u16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ModState {
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    lcmd: bool,
    rcmd: bool,
    lshift: bool,
    rshift: bool,
}

impl ModState {
    fn shift(self) -> bool {
        self.lshift || self.rshift
    }
}

struct TapContext {
    sender: crossbeam_channel::Sender<HotkeyEvent>,
    binding: Option<HotkeyBinding>,
    translation: TranslationBinding,
    shortcuts: Vec<ResolvedShortcut>,
    mod_state: ModState,
    primary_pressed: bool,
    press_started_at: Option<Instant>,
    sc_held_keycode: Option<u16>,
    esc_drop_keyup: bool,
    needs_reenable: bool,
}

impl TapContext {
    fn new(sender: crossbeam_channel::Sender<HotkeyEvent>) -> Self {
        Self {
            sender,
            binding: None,
            translation: TranslationBinding {
                enabled: false,
                vk_code: 0,
                mac_keycode: None,
                primary_modifier_flag: None,
            },
            shortcuts: Vec::new(),
            mod_state: ModState::default(),
            primary_pressed: false,
            press_started_at: None,
            sc_held_keycode: None,
            esc_drop_keyup: false,
            needs_reenable: false,
        }
    }

    fn sync_config(&mut self, shared_config: &Arc<RwLock<AppConfig>>) {
        let cfg = match shared_config.read() {
            Ok(c) => c.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };

        let new_binding = resolve_binding(&cfg.hotkey);
        if self.binding != new_binding {
            if new_binding.is_none() && cfg.hotkey.vk_code != 0 {
                log::warn!(
                    "macOS hotkey listener: unsupported vk_code={} display_name={}",
                    cfg.hotkey.vk_code,
                    cfg.hotkey.display_name
                );
            } else if let Some(binding) = new_binding {
                log::info!(
                    "macOS hotkey binding updated: vk={} -> keycode={} modifiers={} mode={:?}",
                    binding.vk_code,
                    binding.mac_keycode,
                    binding.modifiers,
                    binding.mode
                );
            }
            self.binding = new_binding;
            self.primary_pressed = false;
            self.press_started_at = None;
            TOGGLE_ACTIVE.store(false, Ordering::Release);
        }

        let new_translation = resolve_translation(&cfg.translation);
        if self.translation != new_translation {
            self.translation = new_translation;
            TRANSLATION_KEY_DOWN.store(false, Ordering::Release);
            log::info!(
                "macOS translation hotkey updated: enabled={} vk={}",
                new_translation.enabled,
                new_translation.vk_code
            );
        }

        let new_shortcuts = resolve_shortcuts(&cfg.active_shortcuts());
        if self.shortcuts != new_shortcuts {
            self.shortcuts = new_shortcuts;
            self.sc_held_keycode = None;
            log::info!(
                "[SC-485] macOS shortcuts updated: count={}",
                self.shortcuts.len()
            );
        }
    }

    fn refresh_translation_state(&self, event_type: CGEventType, event_keycode: u16) {
        if !self.translation.enabled || self.translation.vk_code == 0 {
            TRANSLATION_KEY_DOWN.store(false, Ordering::Release);
            return;
        }
        let down = if is_sided_modifier_vk(self.translation.vk_code) {
            mod_state_matches_vk(self.mod_state, self.translation.vk_code)
        } else if Some(event_keycode) == self.translation.mac_keycode {
            match event_type {
                CGEventType::KeyDown => true,
                CGEventType::KeyUp => false,
                _ => TRANSLATION_KEY_DOWN.load(Ordering::Acquire),
            }
        } else {
            TRANSLATION_KEY_DOWN.load(Ordering::Acquire)
        };
        TRANSLATION_KEY_DOWN.store(down, Ordering::Release);
        if down && !TRANSLATE_POLL_STOP.load(Ordering::Acquire) {
            if let Ok(guard) = CURRENT_TRANSLATE_FLAG.lock() {
                if let Some(flag) = guard.as_ref() {
                    flag.store(true, Ordering::Release);
                }
            }
        }
    }

    fn handle_event(&mut self, event_type: CGEventType, event: &CGEvent) -> CallbackResult {
        match event_type {
            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
                self.needs_reenable = true;
                return CallbackResult::Keep;
            }
            CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged => {}
            _ => return CallbackResult::Keep,
        }

        let event_keycode =
            event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
        let flags = event.get_flags();
        let is_repeat = matches!(event_type, CGEventType::KeyDown)
            && event.get_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT) != 0;

        self.mod_state = update_mod_state(self.mod_state, event_type, event_keycode, flags);
        self.refresh_translation_state(event_type, event_keycode);

        // 录音进行中按 Esc 强制取消录音（非录音状态一律放行给焦点应用）
        let binding_is_esc = self
            .binding
            .map(|b| b.mac_keycode == KeyCode::ESCAPE)
            .unwrap_or(false);
        if !binding_is_esc && event_keycode == KeyCode::ESCAPE {
            if matches!(event_type, CGEventType::KeyDown)
                && !is_repeat
                && RECORDING_ACTIVE.load(Ordering::Acquire)
            {
                self.esc_drop_keyup = true;
                RECORDING_ACTIVE.store(false, Ordering::Release);
                notify_translate_poll_stop();
                let _ = self.sender.send(HotkeyEvent::CancelStop);
                return CallbackResult::Drop;
            }
            if matches!(event_type, CGEventType::KeyUp) && self.esc_drop_keyup {
                self.esc_drop_keyup = false;
                return CallbackResult::Drop;
            }
        }

        // 1. 检查主录音热键
        if let Some(binding) = self.binding {
            if event_keycode == binding.mac_keycode {
                let primary_now_pressed = if is_sided_modifier_vk(binding.vk_code) {
                    mod_state_matches_vk(self.mod_state, binding.vk_code)
                } else {
                    primary_key_pressed(event_type, flags, binding.primary_modifier_flag)
                };

                // 设置界面正在录快捷方式 ⇒ 录音热键原样放行，让界面收到该键并标红冲突
                if primary_now_pressed && !self.primary_pressed && shortcut_capture_active() {
                    return CallbackResult::Keep;
                }

                let trans_mod_flag = if self.translation.enabled {
                    self.translation.primary_modifier_flag
                } else {
                    None
                };
                let modifiers_ok = modifiers_match(
                    flags,
                    binding.modifiers,
                    binding.primary_modifier_flag,
                    trans_mod_flag,
                );

                match binding.mode {
                    HotkeyMode::Toggle => {
                        if primary_now_pressed && !self.primary_pressed && modifiers_ok && !is_repeat
                        {
                            self.primary_pressed = true;
                            if !TOGGLE_ACTIVE.swap(true, Ordering::AcqRel) {
                                TRANSLATE_POLL_STOP.store(false, Ordering::Release);
                                let translate_flag = Arc::new(AtomicBool::new(
                                    self.translation.enabled
                                        && TRANSLATION_KEY_DOWN.load(Ordering::Acquire),
                                ));
                                set_current_translate_flag(&translate_flag);
                                if self.translation.enabled && self.translation.mac_keycode.is_some()
                                {
                                    spawn_translate_poll_thread(Arc::clone(&translate_flag));
                                }
                                let _ = self.sender.send(HotkeyEvent::Start {
                                    translate: translate_flag,
                                });
                            } else {
                                notify_translate_poll_stop();
                                let _ = self.sender.send(HotkeyEvent::Stop);
                            }
                            return CallbackResult::Drop;
                        }

                        if !primary_now_pressed && self.primary_pressed {
                            self.primary_pressed = false;
                            return CallbackResult::Drop;
                        }
                    }
                    HotkeyMode::PushToTalk => {
                        if primary_now_pressed && !self.primary_pressed && modifiers_ok && !is_repeat
                        {
                            self.primary_pressed = true;
                            self.press_started_at = Some(Instant::now());
                            TRANSLATE_POLL_STOP.store(false, Ordering::Release);
                            let translate_flag = Arc::new(AtomicBool::new(
                                self.translation.enabled
                                    && TRANSLATION_KEY_DOWN.load(Ordering::Acquire),
                            ));
                            set_current_translate_flag(&translate_flag);
                            if self.translation.enabled && self.translation.mac_keycode.is_some() {
                                spawn_translate_poll_thread(Arc::clone(&translate_flag));
                            }
                            let _ = self.sender.send(HotkeyEvent::Start {
                                translate: translate_flag,
                            });
                            return CallbackResult::Drop;
                        }

                        if !primary_now_pressed && self.primary_pressed {
                            let held_for = self
                                .press_started_at
                                .map(|started| started.elapsed())
                                .unwrap_or_default();
                            self.primary_pressed = false;
                            self.press_started_at = None;
                            notify_translate_poll_stop();

                            let ev = if held_for < SHORT_PRESS_THRESHOLD {
                                HotkeyEvent::CancelStop
                            } else {
                                HotkeyEvent::Stop
                            };
                            let _ = self.sender.send(ev);
                            return CallbackResult::Drop;
                        }
                    }
                }

                if self.primary_pressed || primary_now_pressed {
                    return CallbackResult::Drop;
                }
            }
        }

        // 2. 检查功能开关快捷方式（左/右 Ctrl、Option、Command + 字母/数字）
        match event_type {
            CGEventType::KeyDown => {
                if is_repeat && self.sc_held_keycode == Some(event_keycode) {
                    return CallbackResult::Drop;
                }
                if !is_repeat {
                    self.sc_held_keycode = None;
                }
                if let Some(action) = match_shortcut(event_keycode, self.mod_state, &self.shortcuts)
                {
                    if !shortcut_capture_active() {
                        self.sc_held_keycode = Some(event_keycode);
                        let _ = self.sender.send(HotkeyEvent::Shortcut(action));
                        return CallbackResult::Drop;
                    }
                }
            }
            CGEventType::KeyUp => {
                if self.sc_held_keycode == Some(event_keycode) {
                    self.sc_held_keycode = None;
                    return CallbackResult::Drop;
                }
            }
            _ => {}
        }

        CallbackResult::Keep
    }
}

fn set_current_translate_flag(flag: &Arc<AtomicBool>) {
    if let Ok(mut guard) = CURRENT_TRANSLATE_FLAG.lock() {
        *guard = Some(Arc::clone(flag));
    }
}

fn spawn_translate_poll_thread(translate_flag: Arc<AtomicBool>) {
    thread::spawn(move || {
        let start = Instant::now();
        let max_duration = Duration::from_secs(crate::config::MAX_RECORD_SECONDS + 5);
        loop {
            if TRANSLATE_POLL_STOP.load(Ordering::Acquire) {
                break;
            }
            if translate_flag.load(Ordering::Acquire) {
                break;
            }
            if start.elapsed() >= max_duration {
                log::warn!(
                    "macOS translate poll thread hit hard deadline ({}s), stopping",
                    crate::config::MAX_RECORD_SECONDS + 5
                );
                break;
            }
            if TRANSLATION_KEY_DOWN.load(Ordering::Acquire) {
                translate_flag.store(true, Ordering::Release);
                log::info!(
                    "macOS translation hotkey pressed after {:.0}ms, translate enabled",
                    start.elapsed().as_millis()
                );
                break;
            }
            thread::sleep(Duration::from_millis(TRANSLATE_POLL_MS));
        }
    });
}

pub struct HotkeyListener {
    rx: Receiver<HotkeyEvent>,
    stop_signal: Arc<AtomicBool>,
    run_loop: Arc<AtomicPtr<c_void>>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyListener {
    pub fn new(shared_config: Arc<RwLock<AppConfig>>) -> Self {
        let (tx, rx) = crossbeam_channel::bounded::<HotkeyEvent>(16);
        let stop_signal = Arc::new(AtomicBool::new(false));
        let run_loop = Arc::new(AtomicPtr::new(ptr::null_mut()));

        let stop_signal_clone = Arc::clone(&stop_signal);
        let run_loop_clone = Arc::clone(&run_loop);

        let join = thread::spawn(move || {
            if let Err(err) = run_listener(shared_config, tx, stop_signal_clone, run_loop_clone) {
                log::error!("macOS hotkey listener: {}", err);
            }
        });

        Self {
            rx,
            stop_signal,
            run_loop,
            join: Some(join),
        }
    }

    pub fn rx(&self) -> &Receiver<HotkeyEvent> {
        &self.rx
    }

    pub fn shutdown(&self) {
        self.stop_signal.store(true, Ordering::Release);
        notify_translate_poll_stop();

        let run_loop = self.run_loop.load(Ordering::Acquire);
        if !run_loop.is_null() {
            unsafe { CFRunLoop::wrap_under_get_rule(run_loop as CFRunLoopRef) }.stop();
        }
    }

    pub fn join(mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn run_listener(
    shared_config: Arc<RwLock<AppConfig>>,
    tx: crossbeam_channel::Sender<HotkeyEvent>,
    stop_signal: Arc<AtomicBool>,
    run_loop_ptr: Arc<AtomicPtr<c_void>>,
) -> Result<()> {
    super::accessibility::ensure_accessibility_at_startup()?;

    let context = Rc::new(RefCell::new(TapContext::new(tx)));
    context.borrow_mut().sync_config(&shared_config);

    let callback_context = Rc::clone(&context);
    let tap = unsafe {
        CGEventTap::new_unchecked(
            CGEventTapLocation::Session,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            KEYBOARD_EVENTS.to_vec(),
            move |_proxy, event_type, event| {
                callback_context.borrow_mut().handle_event(event_type, event)
            },
        )
    }
    .map_err(|_| {
        anyhow!("CGEventTapCreate returned NULL; accessibility permission or tap location may be invalid")
    })?;

    let source = tap
        .mach_port()
        .create_runloop_source(0)
        .map_err(|_| anyhow!("CFMachPort create_runloop_source failed"))?;

    let run_loop = CFRunLoop::get_current();
    let rl_raw = run_loop.as_concrete_TypeRef() as *mut c_void;
    run_loop_ptr.store(rl_raw, Ordering::Release);
    HOTKEY_RUN_LOOP.store(rl_raw, Ordering::Release);
    run_loop.add_source(&source, unsafe { kCFRunLoopCommonModes });
    tap.enable();

    log::info!("macOS hotkey listener started with CGEventTap(Session)");

    while !stop_signal.load(Ordering::Acquire) {
        let _ = CONFIG_CHANGED.swap(false, Ordering::AcqRel);
        context.borrow_mut().sync_config(&shared_config);

        let needs_reenable = { context.borrow().needs_reenable };
        if needs_reenable {
            context.borrow_mut().needs_reenable = false;
            tap.enable();
            log::warn!(
                "macOS hotkey listener re-enabled event tap after timeout/user-input disable"
            );
        }

        let _ = CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            Duration::from_secs_f64(CONFIG_POLL_INTERVAL_SECS),
            false,
        );
    }

    HOTKEY_RUN_LOOP.store(ptr::null_mut(), Ordering::Release);
    run_loop_ptr.store(ptr::null_mut(), Ordering::Release);
    Ok(())
}

/// 跨进程检测设置界面是否正在录制快捷方式/热键（flock `.shortcut-capture.lock`）。
fn shortcut_capture_lock_path() -> PathBuf {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        if let Some(dir) = dirs::config_dir().or_else(dirs::data_dir) {
            return dir.join("feiyin-ime").join(".shortcut-capture.lock");
        }
    }
    std::env::temp_dir().join("feiyin-ime-shortcut-capture.lock")
}

fn is_capture_lock_held(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).open(path) else {
        return false;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        // 没人持锁：drop file 自动解锁并返回 false
        return false;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(err) if err == libc::EWOULDBLOCK || err == libc::EAGAIN => true,
        _ => false,
    }
}

fn shortcut_capture_active() -> bool {
    is_capture_lock_held(&shortcut_capture_lock_path())
}

fn resolve_binding(config: &HotkeyConfig) -> Option<HotkeyBinding> {
    if config.vk_code == 0 {
        return None;
    }

    let mac_keycode = vk_to_mac_keycode(config.vk_code)?;
    Some(HotkeyBinding {
        vk_code: config.vk_code,
        mac_keycode,
        modifiers: config.modifiers,
        mode: config.mode,
        primary_modifier_flag: vk_to_primary_modifier_flag(config.vk_code),
    })
}

fn resolve_translation(config: &TranslationConfig) -> TranslationBinding {
    TranslationBinding {
        enabled: config.enabled,
        vk_code: config.vk_code,
        mac_keycode: if config.vk_code != 0 {
            vk_to_mac_keycode(config.vk_code)
        } else {
            None
        },
        primary_modifier_flag: vk_to_primary_modifier_flag(config.vk_code),
    }
}

fn resolve_shortcuts(active: &[(ShortcutAction, ShortcutBinding)]) -> Vec<ResolvedShortcut> {
    active
        .iter()
        .filter_map(|(action, b)| {
            vk_to_mac_keycode(b.key).map(|mac_keycode| ResolvedShortcut {
                action: *action,
                modifier_vk: b.modifier,
                mac_keycode,
            })
        })
        .collect()
}

fn is_sided_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        VK_LCONTROL | VK_RCONTROL | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN | 0xA0 | 0xA1
    )
}

fn mod_state_matches_vk(m: ModState, vk: u32) -> bool {
    match vk {
        0xA0 => m.lshift,
        0xA1 => m.rshift,
        VK_LCONTROL => m.lctrl,
        VK_RCONTROL => m.rctrl,
        VK_LMENU => m.lalt,
        VK_RMENU => m.ralt,
        VK_LWIN => m.lcmd,
        VK_RWIN => m.rcmd,
        _ => false,
    }
}

/// 精准更新左/右修饰键状态：
/// 1) 全局标志为 0 时直接清零左右两键（绝不卡死）；
/// 2) 当 `flags.bits()` 包含 macOS HID 设备左右位时直接按硬件位读取；
/// 3) 否则在 `FlagsChanged` 到达对应硬件 `keycode` 时做一次状态翻转（兼容无设备位的合成事件）。
fn update_mod_state(
    prev: ModState,
    event_type: CGEventType,
    keycode: u16,
    flags: CGEventFlags,
) -> ModState {
    let raw = flags.bits();
    let is_flags_changed = matches!(event_type, CGEventType::FlagsChanged);

    let (lctrl, rctrl) = if !flags.contains(CGEventFlags::CGEventFlagControl) {
        (false, false)
    } else if (raw & (DEV_LCTL | DEV_RCTL)) != 0 {
        ((raw & DEV_LCTL) != 0, (raw & DEV_RCTL) != 0)
    } else if is_flags_changed && keycode == KeyCode::CONTROL {
        (!prev.lctrl, prev.rctrl)
    } else if is_flags_changed && keycode == KeyCode::RIGHT_CONTROL {
        (prev.lctrl, !prev.rctrl)
    } else {
        (prev.lctrl, prev.rctrl)
    };

    let (lalt, ralt) = if !flags.contains(CGEventFlags::CGEventFlagAlternate) {
        (false, false)
    } else if (raw & (DEV_LALT | DEV_RALT)) != 0 {
        ((raw & DEV_LALT) != 0, (raw & DEV_RALT) != 0)
    } else if is_flags_changed && keycode == KeyCode::OPTION {
        (!prev.lalt, prev.ralt)
    } else if is_flags_changed && keycode == KeyCode::RIGHT_OPTION {
        (prev.lalt, !prev.ralt)
    } else {
        (prev.lalt, prev.ralt)
    };

    let (lcmd, rcmd) = if !flags.contains(CGEventFlags::CGEventFlagCommand) {
        (false, false)
    } else if (raw & (DEV_LCMD | DEV_RCMD)) != 0 {
        ((raw & DEV_LCMD) != 0, (raw & DEV_RCMD) != 0)
    } else if is_flags_changed && keycode == KeyCode::COMMAND {
        (!prev.lcmd, prev.rcmd)
    } else if is_flags_changed && keycode == KeyCode::RIGHT_COMMAND {
        (prev.lcmd, !prev.rcmd)
    } else {
        (prev.lcmd, prev.rcmd)
    };

    let (lshift, rshift) = if !flags.contains(CGEventFlags::CGEventFlagShift) {
        (false, false)
    } else if (raw & (DEV_LSHIFT | DEV_RSHIFT)) != 0 {
        ((raw & DEV_LSHIFT) != 0, (raw & DEV_RSHIFT) != 0)
    } else if is_flags_changed && keycode == KeyCode::SHIFT {
        (!prev.lshift, prev.rshift)
    } else if is_flags_changed && keycode == KeyCode::RIGHT_SHIFT {
        (prev.lshift, !prev.rshift)
    } else {
        (prev.lshift, prev.rshift)
    };

    ModState {
        lctrl,
        rctrl,
        lalt,
        ralt,
        lcmd,
        rcmd,
        lshift,
        rshift,
    }
}

/// 精确匹配**恰好**一个分左右修饰键（左/右 Ctrl、Option、Command）+ 主键，且未按 Shift 或其他修饰键。
fn match_shortcut(
    mac_keycode: u16,
    mods: ModState,
    shortcuts: &[ResolvedShortcut],
) -> Option<ShortcutAction> {
    if mods.shift() {
        return None;
    }
    let have = [
        mods.lctrl,
        mods.rctrl,
        mods.lalt,
        mods.ralt,
        mods.lcmd,
        mods.rcmd,
    ];
    shortcuts.iter().find_map(|s| {
        if s.mac_keycode == mac_keycode
            && have
                == [
                    s.modifier_vk == VK_LCONTROL,
                    s.modifier_vk == VK_RCONTROL,
                    s.modifier_vk == VK_LMENU,
                    s.modifier_vk == VK_RMENU,
                    s.modifier_vk == VK_LWIN,
                    s.modifier_vk == VK_RWIN,
                ]
        {
            Some(s.action)
        } else {
            None
        }
    })
}

fn modifiers_match(
    flags: CGEventFlags,
    modifiers: u32,
    primary_modifier_flag: Option<CGEventFlags>,
    translation_modifier_flag: Option<CGEventFlags>,
) -> bool {
    let mut required = CGEventFlags::empty();
    if modifiers & 0x0001 != 0 {
        required |= CGEventFlags::CGEventFlagAlternate;
    }
    if modifiers & 0x0002 != 0 {
        required |= CGEventFlags::CGEventFlagControl;
    }
    if modifiers & 0x0004 != 0 {
        required |= CGEventFlags::CGEventFlagShift;
    }
    if modifiers & 0x0008 != 0 {
        required |= CGEventFlags::CGEventFlagCommand;
    }

    let modifier_mask = CGEventFlags::CGEventFlagAlternate
        | CGEventFlags::CGEventFlagControl
        | CGEventFlags::CGEventFlagShift
        | CGEventFlags::CGEventFlagCommand;

    let mut actual = flags & modifier_mask;
    if let Some(primary_flag) = primary_modifier_flag {
        actual.remove(primary_flag);
        required.remove(primary_flag);
    }

    if !actual.contains(required) {
        return false;
    }

    let mut extra = actual;
    extra.remove(required);
    if let Some(trans_flag) = translation_modifier_flag {
        extra.remove(trans_flag);
    }

    extra.is_empty()
}

fn primary_key_pressed(
    event_type: CGEventType,
    flags: CGEventFlags,
    primary_modifier_flag: Option<CGEventFlags>,
) -> bool {
    match event_type {
        CGEventType::KeyDown => true,
        CGEventType::KeyUp => false,
        CGEventType::FlagsChanged => primary_modifier_flag
            .map(|flag| flags.contains(flag))
            .unwrap_or(false),
        _ => false,
    }
}

fn vk_to_primary_modifier_flag(vk_code: u32) -> Option<CGEventFlags> {
    match vk_code {
        0xA0 | 0xA1 => Some(CGEventFlags::CGEventFlagShift),
        VK_LCONTROL | VK_RCONTROL => Some(CGEventFlags::CGEventFlagControl),
        VK_LMENU | VK_RMENU => Some(CGEventFlags::CGEventFlagAlternate),
        VK_LWIN | VK_RWIN => Some(CGEventFlags::CGEventFlagCommand),
        _ => None,
    }
}

fn vk_to_mac_keycode(vk_code: u32) -> Option<u16> {
    Some(match vk_code {
        0x08 => KeyCode::DELETE,
        0x09 => KeyCode::TAB,
        0x0D => KeyCode::RETURN,
        0x1B => KeyCode::ESCAPE,
        0x20 => KeyCode::SPACE,
        0x23 => KeyCode::END,
        0x24 => KeyCode::HOME,
        0x21 => KeyCode::PAGE_UP,
        0x22 => KeyCode::PAGE_DOWN,
        0x25 => KeyCode::LEFT_ARROW,
        0x26 => KeyCode::UP_ARROW,
        0x27 => KeyCode::RIGHT_ARROW,
        0x28 => KeyCode::DOWN_ARROW,
        0x2E => KeyCode::FORWARD_DELETE,
        0x30 => KeyCode::ANSI_0,
        0x31 => KeyCode::ANSI_1,
        0x32 => KeyCode::ANSI_2,
        0x33 => KeyCode::ANSI_3,
        0x34 => KeyCode::ANSI_4,
        0x35 => KeyCode::ANSI_5,
        0x36 => KeyCode::ANSI_6,
        0x37 => KeyCode::ANSI_7,
        0x38 => KeyCode::ANSI_8,
        0x39 => KeyCode::ANSI_9,
        0x41 => KeyCode::ANSI_A,
        0x42 => KeyCode::ANSI_B,
        0x43 => KeyCode::ANSI_C,
        0x44 => KeyCode::ANSI_D,
        0x45 => KeyCode::ANSI_E,
        0x46 => KeyCode::ANSI_F,
        0x47 => KeyCode::ANSI_G,
        0x48 => KeyCode::ANSI_H,
        0x49 => KeyCode::ANSI_I,
        0x4A => KeyCode::ANSI_J,
        0x4B => KeyCode::ANSI_K,
        0x4C => KeyCode::ANSI_L,
        0x4D => KeyCode::ANSI_M,
        0x4E => KeyCode::ANSI_N,
        0x4F => KeyCode::ANSI_O,
        0x50 => KeyCode::ANSI_P,
        0x51 => KeyCode::ANSI_Q,
        0x52 => KeyCode::ANSI_R,
        0x53 => KeyCode::ANSI_S,
        0x54 => KeyCode::ANSI_T,
        0x55 => KeyCode::ANSI_U,
        0x56 => KeyCode::ANSI_V,
        0x57 => KeyCode::ANSI_W,
        0x58 => KeyCode::ANSI_X,
        0x59 => KeyCode::ANSI_Y,
        0x5A => KeyCode::ANSI_Z,
        0x70 => KeyCode::F1,
        0x71 => KeyCode::F2,
        0x72 => KeyCode::F3,
        0x73 => KeyCode::F4,
        0x74 => KeyCode::F5,
        0x75 => KeyCode::F6,
        0x76 => KeyCode::F7,
        0x77 => KeyCode::F8,
        0x78 => KeyCode::F9,
        0x79 => KeyCode::F10,
        0x7A => KeyCode::F11,
        0x7B => KeyCode::F12,
        0xA0 => KeyCode::SHIFT,
        0xA1 => KeyCode::RIGHT_SHIFT,
        VK_LCONTROL => KeyCode::CONTROL,
        VK_RCONTROL => KeyCode::RIGHT_CONTROL,
        VK_LMENU => KeyCode::OPTION,
        VK_RMENU => KeyCode::RIGHT_OPTION,
        VK_LWIN => KeyCode::COMMAND,
        VK_RWIN => KeyCode::RIGHT_COMMAND,
        0xC0 => KeyCode::ANSI_GRAVE,
        _ => return None,
    })
}

#[cfg(test)]
mod keyboard_events_tests {
    use super::*;

    /// MACOS-P4-PROBE-001 直接护栏：KEYBOARD_EVENTS 必须不包含任何
    /// core-graphics 标明的 "out of band" 事件（TapDisabledByTimeout / TapDisabledByUserInput）。
    /// 这两个事件的判别值 0xFFFFFFFE / 0xFFFFFFFF 远超 u64 位宽，一旦进入
    /// CGEventMaskBit!(1 << etype) 会导致 debug 下 panic、release 下掩码错位。
    #[test]
    fn keyboard_events_excludes_out_of_band_types() {
        for e in KEYBOARD_EVENTS {
            let v = e as u64;
            assert!(
                v < 64,
                "CGEventType {:?} = {} 超出 CGEventMaskBit 的 1<<n 安全范围 (n < 64)",
                e,
                v
            );
        }
    }

    /// 额外护栏：显式断言黑名单事件不在数组中（比 `< 64` 更有语义）。
    #[test]
    fn keyboard_events_never_includes_tap_disabled_variants() {
        for e in KEYBOARD_EVENTS {
            assert!(
                !matches!(
                    e,
                    CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
                ),
                "KEYBOARD_EVENTS 包含带外事件 {:?}，会触发 MACOS-P4-PROBE-001 的 panic",
                e
            );
        }
    }

    #[test]
    fn shortcut_matching_supports_right_ctrl_and_sided_command() {
        let shortcuts = vec![
            ResolvedShortcut {
                action: ShortcutAction::LlmToggle,
                modifier_vk: VK_RCONTROL,
                mac_keycode: KeyCode::ANSI_1,
            },
            ResolvedShortcut {
                action: ShortcutAction::StripTrailingToggle,
                modifier_vk: VK_LWIN,
                mac_keycode: KeyCode::ANSI_2,
            },
            ResolvedShortcut {
                action: ShortcutAction::ChineseScriptToggle,
                modifier_vk: VK_RWIN,
                mac_keycode: KeyCode::ANSI_3,
            },
            ResolvedShortcut {
                action: ShortcutAction::EnhancedDisfluencyToggle,
                modifier_vk: VK_RCONTROL,
                mac_keycode: KeyCode::ANSI_4,
            },
        ];

        let rctrl = ModState {
            rctrl: true,
            ..Default::default()
        };
        assert_eq!(
            match_shortcut(KeyCode::ANSI_1, rctrl, &shortcuts),
            Some(ShortcutAction::LlmToggle)
        );
        assert_eq!(
            match_shortcut(KeyCode::ANSI_4, rctrl, &shortcuts),
            Some(ShortcutAction::EnhancedDisfluencyToggle)
        );
        // 左 Ctrl+1 / 左 Ctrl+4 不能误触发 右 Ctrl+1 / 右 Ctrl+4
        let lctrl = ModState {
            lctrl: true,
            ..Default::default()
        };
        assert_eq!(match_shortcut(KeyCode::ANSI_1, lctrl, &shortcuts), None);
        assert_eq!(match_shortcut(KeyCode::ANSI_4, lctrl, &shortcuts), None);

        // 左 Command+2 / 右 Command+3 精确分左右
        let lcmd = ModState {
            lcmd: true,
            ..Default::default()
        };
        let rcmd = ModState {
            rcmd: true,
            ..Default::default()
        };
        assert_eq!(
            match_shortcut(KeyCode::ANSI_2, lcmd, &shortcuts),
            Some(ShortcutAction::StripTrailingToggle)
        );
        assert_eq!(match_shortcut(KeyCode::ANSI_2, rcmd, &shortcuts), None);
        assert_eq!(
            match_shortcut(KeyCode::ANSI_3, rcmd, &shortcuts),
            Some(ShortcutAction::ChineseScriptToggle)
        );
        assert_eq!(match_shortcut(KeyCode::ANSI_3, lcmd, &shortcuts), None);

        // 夹带 Shift 时不匹配
        let lcmd_shift = ModState {
            lcmd: true,
            lshift: true,
            ..Default::default()
        };
        assert_eq!(match_shortcut(KeyCode::ANSI_2, lcmd_shift, &shortcuts), None);
    }

    #[test]
    fn update_mod_state_tracks_device_bits_and_clears_on_release() {
        let cmd_left_flags =
            CGEventFlags::CGEventFlagCommand | CGEventFlags::from_bits_truncate(DEV_LCMD);
        let s1 = update_mod_state(
            ModState::default(),
            CGEventType::FlagsChanged,
            KeyCode::COMMAND,
            cmd_left_flags,
        );
        assert!(s1.lcmd && !s1.rcmd);

        let cmd_both_flags = CGEventFlags::CGEventFlagCommand
            | CGEventFlags::from_bits_truncate(DEV_LCMD | DEV_RCMD);
        let s2 = update_mod_state(
            s1,
            CGEventType::FlagsChanged,
            KeyCode::RIGHT_COMMAND,
            cmd_both_flags,
        );
        assert!(s2.lcmd && s2.rcmd);

        let released = update_mod_state(
            s2,
            CGEventType::FlagsChanged,
            KeyCode::COMMAND,
            CGEventFlags::empty(),
        );
        assert!(!released.lcmd && !released.rcmd);
    }

    #[test]
    fn modifiers_match_allows_held_translation_modifier() {
        // 录音热键 = 右Option (mods=0)，用户先按住左Ctrl 翻译键再按 右Option
        let flags = CGEventFlags::CGEventFlagAlternate | CGEventFlags::CGEventFlagControl;
        assert!(modifiers_match(
            flags,
            0,
            Some(CGEventFlags::CGEventFlagAlternate),
            Some(CGEventFlags::CGEventFlagControl),
        ));
        // 无关修饰键 Command 仍应拒绝
        let bad_flags = flags | CGEventFlags::CGEventFlagCommand;
        assert!(!modifiers_match(
            bad_flags,
            0,
            Some(CGEventFlags::CGEventFlagAlternate),
            Some(CGEventFlags::CGEventFlagControl),
        ));
    }

    #[test]
    fn flock_capture_detection_works_cross_fd() {
        let path = std::env::temp_dir().join(format!(
            "feiyin-capture-test-{}.lock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        assert!(!is_capture_lock_held(&path));

        let holder = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let rc = unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0);
        assert!(is_capture_lock_held(&path));

        drop(holder);
        assert!(!is_capture_lock_held(&path));
        let _ = std::fs::remove_file(&path);
    }
}
