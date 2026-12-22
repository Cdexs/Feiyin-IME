//! macOS status bar tray icon (NSStatusItem) implementation.
//!
//! Bypasses `tray-icon` crate which doesn't visibly create status items under our
//! self-managed NSApplication + CFRunLoop event host (verified in MACOS-P4-HOST-001).
//! This module directly uses `NSStatusBar` / `NSStatusItem` / `NSMenu`.
//!
//! Windows 对齐点：
//! - 菜单结构：设置 / 分隔线 / 退出（与 Windows 托盘 1:1）
//! - 文案走 `i18n::get(ui_language)`，不硬编码
//! - 左/右键点击弹菜单（macOS 惯例），菜单首项打开设置
//! - 图标复用主程序 `128x128.png` 以 `18×18pt` Retina 逻辑尺寸显示
//! - 退出复用 `platform::request_stop()` 链（MACOS-P4-EXIT-001）

use anyhow::{anyhow, Result};
use crossbeam_channel::Sender;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{declare_class, msg_send, msg_send_id, mutability, sel, ClassType, DeclaredClass};
use objc2_app_kit::{NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength};
use objc2_foundation::{MainThreadMarker, NSData, NSSize, NSString};
use std::ffi::c_void;
use std::io::Cursor;
use std::sync::OnceLock;

use crate::config::UiLanguage;
use crate::i18n;
use crate::ui::tray::TrayState;

/// Commands that can be sent from the tray menu / status item back to the controller.
#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    OpenSettings,
    Exit,
    // FLASH-P3-A：「启动 / 停止识别服务」单项随本机识别服务（asr_service）删除。
}

/// A pending tray state update requested from any thread, applied on the main
/// thread by `poll_pending_tray_states` (called from the 15ms CFRunLoop timer).
#[derive(Debug, Clone, Copy)]
struct TrayStateUpdate {
    state: TrayState,
    ui_language: UiLanguage,
}

static TRAY_STATE_CHANNEL: OnceLock<(
    Sender<TrayStateUpdate>,
    crossbeam_channel::Receiver<TrayStateUpdate>,
)> = OnceLock::new();

// 主线程 tray 单例。TRAY-FIX-001: 原 `TRAY_HANDLE` 裸指针存 `&tray`（main.rs 局部变量），
// build_tray 返回后 tray 被 move 进 Option，指针立即悬垂 → 15ms timer 每秒 66 次解引用
// 野指针，objc2 msg_send_check 断言失败即 SIGABRT（Gavin 端测崩溃）。
// 改为 thread_local 持有所有权（与 overlay.rs 的 `OVERLAY: RefCell<Option<_>>` 完全同构，
// 那套已验证可用）：天然保证「只有主线程能碰」，规避 `Retained<NSStatusItem>` 非 Send/Sync
// 的静态存储限制，且所有权随 thread_local 生命周期托管，不存在悬垂窗口。
thread_local! {
    static TRAY: std::cell::RefCell<Option<StatusBarTray>> = const { std::cell::RefCell::new(None) };
}

/// Handle to the macOS status bar item. Dropping it removes the icon.
pub struct StatusBarTray {
    status_item: Retained<NSStatusItem>,
    _bridge: Retained<TrayBridge>,
}

impl Drop for StatusBarTray {
    fn drop(&mut self) {
        unsafe {
            NSStatusBar::systemStatusBar().removeStatusItem(&self.status_item);
        }
    }
}

/// Build and show the status bar tray icon.
///
/// Must be called on the main thread (NSStatusBar requirement).
pub fn build_tray(
    ui_language: UiLanguage,
    command_tx: Sender<TrayCommand>,
) -> Result<StatusBarTray> {
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| anyhow!("build_tray must be called on the main thread"))?;

    let bridge = TrayBridge::new(command_tx, mtm);

    let status_item =
        unsafe { NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength) };

    // Tooltip + icon via NSStatusItem.button() (replaces deprecated direct setters).
    let tooltip = TrayState::Idle.tooltip(ui_language);
    let icon = tray_state_icon(TrayState::Idle, mtm);
    apply_status_item_button(&status_item, &icon, tooltip);

    // Menu: Settings / Separator / Exit. Once `menu` is set, left/right clicks open it natively.
    let menu = build_tray_menu(ui_language, &bridge, mtm);
    unsafe {
        status_item.setMenu(Some(&menu));
        status_item.setVisible(true);
    }

    // Initialize the state channel used by the main-thread poller.
    TRAY_STATE_CHANNEL.get_or_init(|| crossbeam_channel::unbounded());

    log::info!("macOS status bar tray created (NSStatusItem + menu)");

    Ok(StatusBarTray {
        status_item,
        _bridge: bridge,
    })
}

/// 将建好的 tray 交予主线程 thread_local 持有。所有权随 thread_local 托管，
/// 规避裸指针悬垂（TRAY-FIX-001）。必须主线程调用（build_tray 同为要求）。
pub fn set_tray(tray: StatusBarTray) {
    TRAY.with(|cell| {
        if cell.borrow().is_some() {
            log::warn!("macOS tray: set_tray called with an existing tray, replacing it");
        }
        *cell.borrow_mut() = Some(tray);
    });
}

/// 主线程退出前显式销毁 tray（run_controller_macos shutdown 段调用）。
/// thread_local 在进程退出时本会 drop，但显式调用保证退出链清晰、日志可辨
/// （与 overlay.rs `shutdown_overlay` 同构）。
pub fn shutdown_tray() {
    TRAY.with(|cell| {
        if cell.borrow_mut().take().is_some() {
            log::info!("macOS tray destroyed on shutdown");
        }
    });
}

/// Request a tray state update from any thread. Applied on the main thread by
/// `poll_pending_tray_states` (called from the 15ms CFRunLoop timer).
pub fn request_tray_state(state: TrayState, ui_language: UiLanguage) {
    if let Some((tx, _)) = TRAY_STATE_CHANNEL.get() {
        let _ = tx.send(TrayStateUpdate { state, ui_language });
        super::event_loop::wake_controller_loop();
    }
}

/// Drain pending tray state updates and apply them to the tray.
///
/// Must be called on the main thread. Called from the CFRunLoop timer callback.
pub fn poll_pending_tray_states() {
    let Some((_, rx)) = TRAY_STATE_CHANNEL.get() else {
        return;
    };
    TRAY.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(tray) = slot.as_mut() else {
            // Tray not registered yet; drain so we don't apply stale states later.
            while rx.try_recv().is_ok() {}
            return;
        };
        while let Ok(update) = rx.try_recv() {
            set_tray_state(tray, update.state, update.ui_language);
        }
    });
}

/// Update tooltip and icon for the given tray state.
pub fn set_tray_state(tray: &StatusBarTray, state: TrayState, ui_language: UiLanguage) {
    let mtm = match MainThreadMarker::new() {
        Some(m) => m,
        None => {
            log::warn!("set_tray_state must be called on the main thread");
            return;
        }
    };

    let icon = tray_state_icon(state, mtm);
    apply_status_item_button(&tray.status_item, &icon, state.tooltip(ui_language));
}

fn apply_status_item_button(
    status_item: &NSStatusItem,
    icon: &objc2_app_kit::NSImage,
    tooltip: &str,
) {
    let ns_tooltip = NSString::from_str(tooltip);
    unsafe {
        let button: Option<Retained<AnyObject>> = msg_send_id![status_item, button];
        if let Some(btn) = button {
            let _: () = msg_send![&*btn, setImage: Some(icon)];
            let _: () = msg_send![&*btn, setToolTip: Some(&*ns_tooltip)];
        } else {
            status_item.setImage(Some(icon));
            status_item.setToolTip(Some(&ns_tooltip));
        }
    }
}

fn build_tray_menu(
    ui_language: UiLanguage,
    bridge: &Retained<TrayBridge>,
    mtm: MainThreadMarker,
) -> Retained<NSMenu> {
    let strings = i18n::get(ui_language);
    let menu = NSMenu::new(mtm);
    // 菜单项可点与否由我们自己设（关掉 NSMenu 按 target/action 自动判定）。
    unsafe { menu.setAutoenablesItems(false) };

    let settings = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc::<NSMenuItem>(),
            &NSString::from_str(strings.tray_menu_settings),
            Some(sel!(openSettings:)),
            &NSString::from_str(""),
        )
    };
    unsafe {
        settings.setTarget(Some(&**bridge));
    }
    menu.addItem(&settings);

    let separator = NSMenuItem::separatorItem(mtm);
    menu.addItem(&separator);
    let exit = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc::<NSMenuItem>(),
            &NSString::from_str(strings.tray_menu_exit),
            Some(sel!(exit:)),
            &NSString::from_str(""),
        )
    };
    unsafe {
        exit.setTarget(Some(&**bridge));
    }
    menu.addItem(&exit);

    // TRAY-ICON-158: 品牌橙菜单图标（与 Windows 侧共用同一光栅
    // `crate::ui::menu_icons`，18pt 与 macOS 菜单小图标规格一致）。
    // 刻意不设 setTemplate(true)：保住品牌橙，与 Windows 侧观感一致。
    for (item, rgba) in [
        (&settings, crate::ui::menu_icons::settings_icon_rgba(18)),
        (&exit, crate::ui::menu_icons::exit_icon_rgba(18)),
    ] {
        if let Some(img) = nsimage_from_rgba(18, 18, &rgba, MENU_ICON_SIZE_PT) {
            unsafe { item.setImage(Some(&img)) };
        }
    }

    menu
}

// ============================================================================
// Icon generation (mini main-app microphone icon at 18x18pt Retina size)
// ============================================================================

/// Embedded main app icon (orange rounded square + metallic microphone, 128x128 PNG).
/// Rendered at 18x18pt logical size in the macOS menu bar so the tray matches
/// the main window, About page, and Windows tray icon style.
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../src-tauri/icons/128x128.png");
const TRAY_ICON_SIZE_PT: f64 = 18.0;
const MENU_ICON_SIZE_PT: f64 = 18.0;
const BADGE_SSAA: u32 = 4;

fn tray_badge_color(state: TrayState) -> Option<[u8; 3]> {
    match state {
        TrayState::Idle => None,
        TrayState::Recording => Some([0xFF, 0x3B, 0x30]),
        TrayState::Processing => Some([0xFF, 0xB8, 0x00]),
        TrayState::Error => Some([0xD9, 0x26, 0x26]),
    }
}

fn tray_state_icon(state: TrayState, _mtm: MainThreadMarker) -> Retained<objc2_app_kit::NSImage> {
    if state == TrayState::Idle {
        if let Some(img) = nsimage_from_png(TRAY_ICON_PNG, TRAY_ICON_SIZE_PT) {
            return img;
        }
    } else if let Some((width, height, rgba)) = make_tray_icon_rgba(state) {
        if let Some(img) = nsimage_from_rgba(width, height, &rgba, TRAY_ICON_SIZE_PT) {
            return img;
        }
    }
    fallback_image()
}

fn make_tray_icon_rgba(state: TrayState) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(TRAY_ICON_PNG).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    let mut px = img.into_raw();
    if let Some(color) = tray_badge_color(state) {
        overlay_status_badge(&mut px, width, height, color);
    }
    Some((width, height, px))
}

fn overlay_status_badge(px: &mut [u8], width: u32, height: u32, rgb: [u8; 3]) {
    let s = width.min(height) as f32;
    let cx = s * 0.79;
    let cy = s * 0.79;
    let r_outer = s * 0.19;
    let r_inner = s * 0.13;
    let r_outer_sq = r_outer * r_outer;
    let r_inner_sq = r_inner * r_inner;
    let cull_sq = (r_outer + 2.0) * (r_outer + 2.0);
    let sub = BADGE_SSAA as f32;
    let total = (BADGE_SSAA * BADGE_SSAA) as f32;

    for y in 0..height {
        let dy_c = y as f32 + 0.5 - cy;
        for x in 0..width {
            let dx_c = x as f32 + 0.5 - cx;
            if dx_c * dx_c + dy_c * dy_c > cull_sq {
                continue;
            }
            let mut outer_hits = 0u32;
            let mut inner_hits = 0u32;
            for sy in 0..BADGE_SSAA {
                let fy = y as f32 + (sy as f32 + 0.5) / sub;
                let dy = fy - cy;
                for sx in 0..BADGE_SSAA {
                    let fx = x as f32 + (sx as f32 + 0.5) / sub;
                    let dx = fx - cx;
                    let d2 = dx * dx + dy * dy;
                    if d2 <= r_outer_sq {
                        outer_hits += 1;
                    }
                    if d2 <= r_inner_sq {
                        inner_hits += 1;
                    }
                }
            }
            if outer_hits == 0 {
                continue;
            }

            let oa = outer_hits as f32 / total;
            let ia = inner_hits as f32 / total;
            let i = ((y * width + x) * 4) as usize;
            let ba = px[i + 3] as f32 / 255.0;
            let (mut r, mut g, mut b) = (px[i] as f32, px[i + 1] as f32, px[i + 2] as f32);

            // Composite white ring over existing icon pixel (premultiplied math).
            r = 255.0 * oa + r * ba * (1.0 - oa);
            g = 255.0 * oa + g * ba * (1.0 - oa);
            b = 255.0 * oa + b * ba * (1.0 - oa);
            let mut a = oa + ba * (1.0 - oa);

            // Composite colored status dot over white ring.
            if ia > 0.0 {
                r = rgb[0] as f32 * ia + r * (1.0 - ia);
                g = rgb[1] as f32 * ia + g * (1.0 - ia);
                b = rgb[2] as f32 * ia + b * (1.0 - ia);
                a = ia + a * (1.0 - ia);
            }

            if a > 0.0 {
                px[i] = (r / a + 0.5).clamp(0.0, 255.0) as u8;
                px[i + 1] = (g / a + 0.5).clamp(0.0, 255.0) as u8;
                px[i + 2] = (b / a + 0.5).clamp(0.0, 255.0) as u8;
                px[i + 3] = (a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn nsimage_from_png(
    png_bytes: &[u8],
    logical_size_pt: f64,
) -> Option<Retained<objc2_app_kit::NSImage>> {
    unsafe {
        let data =
            NSData::dataWithBytes_length(png_bytes.as_ptr() as *mut c_void, png_bytes.len() as _);
        let img = objc2_app_kit::NSImage::initWithData(objc2_app_kit::NSImage::alloc(), &data)?;
        let _: () = msg_send![&*img, setSize: NSSize::new(logical_size_pt, logical_size_pt)];
        Some(img)
    }
}

fn nsimage_from_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    logical_size_pt: f64,
) -> Option<Retained<objc2_app_kit::NSImage>> {
    // Encode RGBA as PNG in memory, then load via NSImage::initWithData.
    // This avoids needing NSBitmapImageRep / NSImageRep features.
    let mut png_buf = Vec::new();
    {
        let mut cursor = Cursor::new(&mut png_buf);
        if image::write_buffer_with_format(
            &mut cursor,
            rgba,
            width,
            height,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .is_err()
        {
            return None;
        }
    }

    nsimage_from_png(&png_buf, logical_size_pt)
}

fn fallback_image() -> Retained<objc2_app_kit::NSImage> {
    nsimage_from_png(TRAY_ICON_PNG, TRAY_ICON_SIZE_PT).expect("fallback tray NSImage must load")
}

// ============================================================================
// Objective-C bridge object that forwards menu actions to Rust channel
// ============================================================================

struct TrayBridgeIvars {
    tx: Sender<TrayCommand>,
}

declare_class!(
    struct TrayBridge;

    // SAFETY:
    // - Superclass NSObject has no subclassing requirements.
    // - Interior mutability is a safe default; `Sender` is `Send + Sync`.
    // - `TrayBridge` does not implement `Drop`.
    unsafe impl ClassType for TrayBridge {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "FeiyinTrayBridge";
    }

    impl DeclaredClass for TrayBridge {
        type Ivars = TrayBridgeIvars;
    }

    unsafe impl TrayBridge {
        #[method(openSettings:)]
        fn open_settings(&self, _sender: *mut objc2::runtime::AnyObject) {
            self.ivars().tx.send(TrayCommand::OpenSettings).ok();
        }

        #[method(exit:)]
        fn exit(&self, _sender: *mut objc2::runtime::AnyObject) {
            self.ivars().tx.send(TrayCommand::Exit).ok();
        }
    }
);

impl TrayBridge {
    fn new(tx: Sender<TrayCommand>, _mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc().set_ivars(TrayBridgeIvars { tx });
        unsafe { msg_send_id![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_at(px: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    }

    #[test]
    fn tray_idle_icon_reuses_app_icon_with_transparent_corners() {
        let (w, h, px) = make_tray_icon_rgba(TrayState::Idle).expect("idle icon decodes");
        assert_eq!((w, h), (128, 128));
        assert_eq!(pixel_at(&px, w, 0, 0)[3], 0);
        assert_eq!(pixel_at(&px, w, w - 1, 0)[3], 0);
        assert_eq!(pixel_at(&px, w, 0, h - 1)[3], 0);
        assert_eq!(pixel_at(&px, w, w - 1, h - 1)[3], 0);
        // Center holds the opaque metallic microphone.
        assert_eq!(pixel_at(&px, w, w / 2, h / 2)[3], 255);
    }

    #[test]
    fn tray_active_states_add_corner_badge_without_covering_center() {
        let (w, h, idle) = make_tray_icon_rgba(TrayState::Idle).expect("idle icon");
        let center = (w / 2, h / 2);
        let badge_center = ((w as f32 * 0.79) as u32, (h as f32 * 0.79) as u32);
        for (state, expected_rgb) in [
            (TrayState::Recording, [0xFF, 0x3B, 0x30]),
            (TrayState::Processing, [0xFF, 0xB8, 0x00]),
            (TrayState::Error, [0xD9, 0x26, 0x26]),
        ] {
            let (sw, sh, px) = make_tray_icon_rgba(state).expect("state icon");
            assert_eq!((sw, sh), (w, h));
            assert_eq!(
                pixel_at(&px, w, center.0, center.1),
                pixel_at(&idle, w, center.0, center.1),
                "center microphone pixel must remain intact for {state:?}"
            );
            let dot = pixel_at(&px, w, badge_center.0, badge_center.1);
            assert_eq!(dot[3], 255);
            assert_eq!(&dot[..3], &expected_rgb);
        }
    }
}
