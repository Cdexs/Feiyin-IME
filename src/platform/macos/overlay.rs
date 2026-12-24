//! macOS recording overlay window.
//!
//! 1:1 复刻 Windows 录音浮层（src/main.rs）：
//! - `Recording`: 240×36 无边框浮层，圆角 10px，三态音频指示灯 + 32 柱对称波形 + 停止按钮
//! - `StreamingIdle`: 聆听占位态，240×36，指示灯 + 居中白色“请说话...” + 停止按钮
//! - `RecordingWithText`: 实时上屏态，动态宽度（[240, 屏宽 50%]，60fps 平滑插值与水平重居中）、
//!   右对齐水平滚动、白字 + `#8E8E8E` 末尾未定字双遍裁剪绘制、点击文本区进入编辑态
//! - `Editing`: 嵌入式单行 `NSTextField`（铅笔图标 + 左分隔线 + 输入框 + 橙色 `⏎` 提交按钮，
//!   `OverlayPanel` 动态放行 `canBecomeKeyWindow`；Enter 提交、Esc 取消、`RestoreAndHide` 回收）
//! - `Processing`: `#181A1A` 背景 + 30-slice 银色 shimmer 光带 + 居中橙色文案
//! - `Info` / `Error`: 按文案实测动态宽度（[240, 屏宽 50%]），蓝点白字（Info）/ 红点橙字（Error）
//! - `Preview` (`FocusLost`): `544×140`（按屏宽限幅），多行自动换行正文、垂直滚动条 + 滚轮滑动、
//!   复制 / 关闭按钮

use core_graphics::context::CGContext;
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use core_graphics::sys::CGContext as CGContextSys;
use crossbeam_channel::Sender;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{declare_class, msg_send, msg_send_id, mutability, sel, ClassType, DeclaredClass};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBorderlessWindowMask,
    NSColor, NSEvent, NSGraphicsContext, NSNonactivatingPanelMask, NSPanel, NSScreen,
    NSStatusWindowLevel, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSRect, NSSize, NSString};
use std::cell::{Cell, RefCell};
use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::config::UiLanguage;
use crate::i18n;
use crate::ui::overlay::AudioLevelBuf;

// =============================================================================
// 1:1 Windows 视觉规格
// =============================================================================

/// #FF6B00 — brand orange
const BRAND_ORANGE: (f64, f64, f64) = (1.0, 0.4196, 0.0);
/// #FF0000 — device error / stream failed
const RED_STREAM_FAILED: (f64, f64, f64) = (1.0, 0.0, 0.0);
/// #808080 — device OK but silent
const GRAY_SILENT: (f64, f64, f64) = (0.50196, 0.50196, 0.50196);
/// #0D0F11 — dark background
const BG_DARK: (f64, f64, f64) = (0.05098, 0.05882, 0.06667);
/// #070606 — darkened border
const BORDER_GRAY: (f64, f64, f64) = (0.02745, 0.02353, 0.02353);
/// #FFFFFF — primary text
const TEXT_WHITE: (f64, f64, f64) = (1.0, 1.0, 1.0);
/// #8E8E8E — streaming tentative tail text
const TEXT_TENTATIVE: (f64, f64, f64) = (0.55686, 0.55686, 0.55686);

const CORNER_RADIUS: f64 = 10.0;

// --- 字体字号 ---
const FONT_SIZE_SM: f64 = 13.0;
const FONT_SIZE_TEXT: f64 = 15.0;

// --- 音频指示灯 ---
const CIRC_SIZE: f64 = 18.0;
const CIRC_LEFT: f64 = 6.0;

// --- 波形参数 ---
const BAR_COUNT: usize = 32;
const BAR_WIDTH: f64 = 3.0;
const BAR_GAP: f64 = 2.0;
const BAR_MAX_H: f64 = 48.0;
const BAR_STATIC_H: f64 = 12.0;
const BAR_MIN_H: f64 = 8.0;
const BAR_GAIN: f64 = 2.5;
const DECAY_RATE: f32 = 0.02;

// --- 分隔条 ---
const SEP_HEIGHT: f64 = 20.0;
const SEP_WIDTH: f64 = 2.0;

// --- 停止 / 提交按钮 ---
const STOP_BTN_SIZE: f64 = 16.0;
const STOP_BTN_INNER: f64 = 8.0;

// --- Processing 态 ---
const PROC_BG_DARK: (f64, f64, f64) = (0.09412, 0.09412, 0.10196);
const PROC_SILVER: (f64, f64, f64) = (0.84706, 0.84706, 0.84706);
const PROC_CORNER_RADIUS: f64 = 16.0;
const PROC_GLOW_HALF: f64 = 45.0;
const PROC_SLICES: i32 = 30;

// --- Info / Error 态 ---
/// #1A1D21 — Info / Error / Preview 背景
const ERR_BG_DARK: (f64, f64, f64) = (0.10196, 0.11373, 0.12941);
/// #CC3300 — Error 红色圆点
const ERR_RED: (f64, f64, f64) = (0.8, 0.2, 0.0);
/// #3399FF — Info 蓝色圆点（对齐 Windows COLORREF 0xFF9933）
const INFO_BLUE: (f64, f64, f64) = (0.2, 0.6, 1.0);
const ERR_CIRCLE_D: f64 = 8.0;
const STATUS_TEXT_LEFT: f64 = 28.0;
const STATUS_TEXT_RIGHT: f64 = 14.0;
const STATUS_TEXT_SLACK: f64 = 8.0;

// --- 流式文本与编辑态边距（对齐 Windows STREAMING_TEXT_*） ---
const STREAMING_TEXT_LEFT_MARGIN: f64 = 42.0;
const STREAMING_TEXT_RIGHT_MARGIN: f64 = 49.0;
const STREAMING_OVERLAY_MAX_SCREEN_RATIO: f64 = 0.50;
const EDIT_EXTRA_PADDING: f64 = 24.0;
const EDIT_FIELD_LEFT_INSET: f64 = 36.0;
const EDIT_FIELD_RIGHT_INSET: f64 = 34.0;

// --- Preview 态（对齐 Windows UI-FOCUSLOST-WINDOW-430） ---
const PREVIEW_OVERLAY_W: f64 = 320.0;
const PREVIEW_OVERLAY_H: f64 = 140.0;
const PREVIEW_WIDTH_SCALE: f64 = 1.7;
const SMALL_OVERLAY_W: f64 = 240.0;
const SMALL_OVERLAY_H: f64 = 36.0;
const BTN_BORDER: (f64, f64, f64) = (0.43922, 0.43922, 0.43922);
const PREVIEW_BODY_TEXT: (f64, f64, f64) = (0.94902, 0.94902, 0.94902);
const PREVIEW_TITLE_BAR_H: f64 = 28.0;
const PREVIEW_BOTTOM_BAR_H: f64 = 32.0;
const PREVIEW_SCROLLBAR_W: f64 = 6.0;
const PREVIEW_BTN_W: f64 = 45.0;
const PREVIEW_BTN_H: f64 = 18.0;
const PREVIEW_BTN_GAP: f64 = 10.0;

/// 波形条“有效柱宽+间隔”步长
const BAR_STEP: f64 = BAR_WIDTH + BAR_GAP;

// =============================================================================
// 公共事件与共享状态
// =============================================================================

/// macOS 浮层发往控制器的交互事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacOverlayUiEvent {
    CancelRequested,
    PreviewCopied,
    EditRequested,
    SubmitRequested {
        text: String,
        target_window: usize,
    },
}

/// OverlayView 的 ivars：仅在主线程访问（`MainThreadOnly`）。
struct OverlayIvars {
    levels: AudioLevelBuf,
    stats: Arc<OverlayStats>,
    mode: Arc<Mutex<OverlayMode>>,
    preview_scroll: Arc<Mutex<f64>>,
    edit_field: RefCell<Option<Retained<AnyObject>>>,
    editing_target_window: Cell<usize>,
}

/// OverlayPanel 的 ivars：控制是否允许成为 KeyWindow（仅 Editing 态放行）。
struct PanelIvars {
    allow_key: Arc<AtomicBool>,
}

static PENDING_LEVELS: Mutex<
    Option<(
        AudioLevelBuf,
        Arc<OverlayStats>,
        Arc<Mutex<OverlayMode>>,
        Arc<Mutex<f64>>,
    )>,
> = Mutex::new(None);
static PENDING_PANEL_ALLOW_KEY: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// 浮层跨线程请求（任意线程写入，主线程 15ms timer 消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayRequest {
    Show,
    ShowStreamingIdle,
    ShowStreamingText {
        text: String,
        tentative_tail: usize,
    },
    EnterEditing {
        text: String,
        target_window: usize,
    },
    Hide,
    RestoreAndHide,
    ShowProcessing(String),
    ShowError {
        message: String,
        auto_close_ms: u64,
    },
    ShowInfo {
        message: String,
        auto_close_ms: u64,
    },
    ShowPreview(String),
}

static PENDING_REQUEST: Mutex<Option<OverlayRequest>> = Mutex::new(None);
static OVERLAY_LEVELS: Mutex<Option<AudioLevelBuf>> = Mutex::new(None);

struct OverlaySignals {
    stop_recording: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

static OVERLAY_SIGNALS: Mutex<Option<OverlaySignals>> = Mutex::new(None);
static OVERLAY_UI_LANGUAGE: Mutex<Option<UiLanguage>> = Mutex::new(None);
static OVERLAY_EVENT_TX: Mutex<Option<Sender<MacOverlayUiEvent>>> = Mutex::new(None);
static OVERLAY_EDITING_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 浮层内部显示态（锁内只做快照，锁外绘制）。
#[derive(Debug, Clone, PartialEq)]
enum OverlayMode {
    Recording,
    StreamingIdle,
    RecordingWithText {
        text: String,
        tentative_tail: usize,
    },
    Editing {
        text: String,
        target_window: usize,
    },
    Processing(String),
    Error(String),
    Info(String),
    Preview(String),
}

impl OverlayMode {
    fn is_editing(&self) -> bool {
        matches!(self, Self::Editing { .. })
    }

    fn needs_60fps_tick(&self) -> bool {
        matches!(
            self,
            Self::Recording
                | Self::StreamingIdle
                | Self::RecordingWithText { .. }
                | Self::Processing(_)
        )
    }
}

thread_local! {
    static OVERLAY: RefCell<Option<RecordingOverlay>> = const { RefCell::new(None) };
}

/// 在主线程启动时存入共享 audio_buf + 停止/取消信号 + UI 语言。
pub fn init_overlay_levels(
    buf: AudioLevelBuf,
    stop_recording: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    ui_language: UiLanguage,
) {
    *OVERLAY_LEVELS.lock().unwrap() = Some(buf);
    *OVERLAY_SIGNALS.lock().unwrap() = Some(OverlaySignals {
        stop_recording,
        cancel,
    });
    *OVERLAY_UI_LANGUAGE.lock().unwrap() = Some(ui_language);
}

/// 注册 macOS 浮层交互事件通道。
pub fn init_overlay_events(tx: Sender<MacOverlayUiEvent>) {
    *OVERLAY_EVENT_TX.lock().unwrap() = Some(tx);
}

/// 返回当前浮层是否正处于 `Editing` 态（供提交流程等焦点回收完成）。
pub fn is_overlay_editing_active() -> bool {
    OVERLAY_EDITING_ACTIVE.load(Ordering::Acquire)
}

fn emit_ui_event(event: MacOverlayUiEvent) {
    if let Ok(g) = OVERLAY_EVENT_TX.lock() {
        if let Some(ref tx) = *g {
            let _ = tx.send(event);
        }
    }
}

fn trigger_cancel_signals() {
    let (stop, cancel) = {
        let g = OVERLAY_SIGNALS.lock().ok();
        let sig = g.as_ref().and_then(|g| g.as_ref());
        (
            sig.map(|s| Arc::clone(&s.stop_recording)),
            sig.map(|s| Arc::clone(&s.cancel)),
        )
    };
    if let (Some(stop), Some(cancel)) = (stop, cancel) {
        cancel.store(true, Ordering::Release);
        stop.store(true, Ordering::Release);
    }
}

static HIDE_DONE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 当前已完成隐藏（含被编辑态压制跳过）的序号；供 worker 在注入前确认浮层已关闭。
pub fn overlay_hide_seq() -> u64 {
    HIDE_DONE_SEQ.load(Ordering::Acquire)
}

/// 编辑态压制 `HideProcessing` 时立即推进完成序号，避免注入线程白等超时。
pub fn ack_overlay_hide_suppressed() {
    HIDE_DONE_SEQ.fetch_add(1, Ordering::Release);
}

/// 任意线程可调：请求浮层显示/隐藏。主线程立刻唤醒并应用（15ms timer 兜底）。
pub fn request_overlay(req: OverlayRequest) {
    *PENDING_REQUEST.lock().unwrap() = Some(req);
    super::event_loop::wake_controller_loop();
}

/// 主线程消费待处理请求（由 event_loop 的 15ms CFRunLoopTimer 调用）。
pub fn poll_pending_overlay() {
    let req = { PENDING_REQUEST.try_lock().ok().and_then(|mut g| g.take()) };
    let Some(req) = req else { return };
    OVERLAY.with(|cell| {
        let mut slot = cell.borrow_mut();
        match req {
            OverlayRequest::Hide => {
                if slot.as_ref().is_some_and(|o| o.is_editing()) {
                    log::debug!("overlay: Hide suppressed while in Editing mode");
                    HIDE_DONE_SEQ.fetch_add(1, Ordering::Release);
                    return;
                }
                if slot.take().is_some() {
                    log::info!("overlay hidden (destroyed)");
                }
                HIDE_DONE_SEQ.fetch_add(1, Ordering::Release);
            }
            OverlayRequest::RestoreAndHide => {
                if let Some(overlay) = slot.as_mut() {
                    overlay.end_editing();
                }
                if slot.take().is_some() {
                    log::info!("overlay restored & hidden");
                }
                HIDE_DONE_SEQ.fetch_add(1, Ordering::Release);
            }
            OverlayRequest::ShowStreamingText { .. }
                if slot.as_ref().is_some_and(|o| o.is_editing()) =>
            {
                log::debug!("overlay: ShowStreamingText suppressed while in Editing mode");
            }
            other => {
                if slot.is_none() {
                    let levels = OVERLAY_LEVELS
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(Arc::clone));
                    let Some(levels) = levels else {
                        log::warn!(
                            "overlay Show: levels not initialized (init_overlay_levels 未调用?)"
                        );
                        return;
                    };
                    match RecordingOverlay::new(levels) {
                        Ok(overlay) => {
                            *slot = Some(overlay);
                            log::info!("overlay shown (RecordingOverlay::new)");
                        }
                        Err(e) => {
                            log::error!("overlay Show: RecordingOverlay::new failed: {}", e);
                            return;
                        }
                    }
                }
                let overlay = slot.as_mut().expect("overlay just created");
                match other {
                    OverlayRequest::Show => {
                        overlay.end_editing();
                        overlay.cancel_auto_close();
                        overlay.set_mode(OverlayMode::Recording);
                    }
                    OverlayRequest::ShowStreamingIdle => {
                        overlay.end_editing();
                        overlay.cancel_auto_close();
                        overlay.set_mode(OverlayMode::StreamingIdle);
                    }
                    OverlayRequest::ShowStreamingText {
                        text,
                        tentative_tail,
                    } => {
                        overlay.end_editing();
                        overlay.cancel_auto_close();
                        overlay.set_mode(OverlayMode::RecordingWithText {
                            text,
                            tentative_tail,
                        });
                    }
                    OverlayRequest::EnterEditing {
                        text,
                        target_window,
                    } => {
                        overlay.cancel_auto_close();
                        overlay.set_mode(OverlayMode::Editing {
                            text: text.clone(),
                            target_window,
                        });
                        overlay.begin_editing(&text, target_window);
                    }
                    OverlayRequest::ShowProcessing(message) => {
                        overlay.end_editing();
                        overlay.cancel_auto_close();
                        overlay.set_mode(OverlayMode::Processing(message));
                    }
                    OverlayRequest::ShowError {
                        message,
                        auto_close_ms,
                    } => {
                        overlay.end_editing();
                        overlay.set_mode(OverlayMode::Error(message));
                        overlay.schedule_auto_close(auto_close_ms);
                    }
                    OverlayRequest::ShowInfo {
                        message,
                        auto_close_ms,
                    } => {
                        overlay.end_editing();
                        overlay.set_mode(OverlayMode::Info(message));
                        overlay.schedule_auto_close(auto_close_ms);
                    }
                    OverlayRequest::ShowPreview(text) => {
                        overlay.end_editing();
                        overlay.cancel_auto_close();
                        overlay.set_mode(OverlayMode::Preview(text));
                        overlay.show();
                    }
                    OverlayRequest::Hide | OverlayRequest::RestoreAndHide => {
                        unreachable!("handled above")
                    }
                }
            }
        }
    });
}

/// 主线程退出前显式销毁浮层。
pub fn shutdown_overlay() {
    OVERLAY.with(|cell| {
        if let Some(overlay) = cell.borrow_mut().as_mut() {
            overlay.end_editing();
        }
        if cell.borrow_mut().take().is_some() {
            log::info!("overlay destroyed on shutdown");
        }
    });
}

// =============================================================================
// 纯布局与数值计算（供绘制与单元测试共用）
// =============================================================================

#[inline]
fn cg_rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(&CGPoint::new(x, y), &CGSize::new(w, h))
}

#[inline]
fn ns_rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(
        objc2_foundation::CGPoint::new(x, y),
        objc2_foundation::CGSize::new(w, h),
    )
}

fn overlay_max_width(screen_w: f64) -> f64 {
    (screen_w * STREAMING_OVERLAY_MAX_SCREEN_RATIO)
        .round()
        .max(SMALL_OVERLAY_W)
}

fn streaming_overlay_width(text_w: f64, max_w: f64, extra: f64) -> f64 {
    let desired = STREAMING_TEXT_LEFT_MARGIN + text_w + STREAMING_TEXT_RIGHT_MARGIN + extra;
    desired.clamp(SMALL_OVERLAY_W, max_w.max(SMALL_OVERLAY_W))
}

fn status_overlay_width(text_w: f64, max_w: f64) -> f64 {
    let desired = STATUS_TEXT_LEFT + text_w + STATUS_TEXT_RIGHT + STATUS_TEXT_SLACK;
    desired.clamp(SMALL_OVERLAY_W, max_w.max(SMALL_OVERLAY_W))
}

fn streaming_scroll_offset(text_w: f64, visible_w: f64) -> f64 {
    (text_w - visible_w).max(0.0)
}

/// 对齐 Windows `interpolate_step` / `advance_width`（25% 步长，最小 1px 步进，<=1px 吸附）。
fn advance_width_f64(current: f64, target: f64) -> f64 {
    let diff = target - current;
    if diff.abs() <= 1.0 {
        return target;
    }
    let step_mag = (diff.abs() * 0.25).round().max(1.0);
    let next = if diff > 0.0 {
        current + step_mag
    } else {
        current - step_mag
    };
    if (target - next).abs() <= 1.0 {
        target
    } else {
        next
    }
}

fn preview_overlay_size(screen_w: f64, screen_h: f64) -> (f64, f64) {
    let max_w = overlay_max_width(screen_w).max(PREVIEW_OVERLAY_W);
    let target_w = (PREVIEW_OVERLAY_W * PREVIEW_WIDTH_SCALE).round();
    let w = target_w.clamp(PREVIEW_OVERLAY_W, max_w);
    let h = PREVIEW_OVERLAY_H
        .min((screen_h * 0.6).round())
        .max(120.0);
    (w, h)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PreviewBodyLayout {
    body_left: f64,
    body_top: f64,
    body_right: f64,
    body_bottom: f64,
    scrollbar_x: f64,
    scrollbar_w: f64,
}

fn preview_body_layout(w: f64, h: f64) -> PreviewBodyLayout {
    let right_inset = 14.0 + PREVIEW_SCROLLBAR_W + 4.0;
    PreviewBodyLayout {
        body_left: 14.0,
        body_top: PREVIEW_TITLE_BAR_H + 8.0,
        body_right: (w - right_inset).max(20.0),
        body_bottom: (h - PREVIEW_BOTTOM_BAR_H).max(PREVIEW_TITLE_BAR_H + 10.0),
        scrollbar_x: (w - 14.0 - PREVIEW_SCROLLBAR_W).max(0.0),
        scrollbar_w: PREVIEW_SCROLLBAR_W,
    }
}

fn preview_max_scroll(content_h: f64, body_h: f64) -> f64 {
    (content_h - body_h).max(0.0)
}

fn preview_clamp_scroll(scroll: f64, max_scroll: f64) -> f64 {
    scroll.clamp(0.0, max_scroll.max(0.0))
}

fn text_hit_rect_for_bounds(bounds: CGRect) -> CGRect {
    let left = bounds.origin.x + STREAMING_TEXT_LEFT_MARGIN;
    let right = (bounds.origin.x + bounds.size.width - STREAMING_TEXT_RIGHT_MARGIN).max(left);
    let top = bounds.origin.y + 4.0;
    let bottom = (bounds.origin.y + bounds.size.height - 4.0).max(top);
    cg_rect(left, top, right - left, bottom - top)
}

// =============================================================================
// 绘制原语（core-graphics，坐标为左上原点）
// =============================================================================

fn to_cg_rect(r: NSRect) -> CGRect {
    cg_rect(r.origin.x, r.origin.y, r.size.width, r.size.height)
}

fn add_rounded_rect_path(ctx: &CGContext, rect: CGRect, radius: f64) {
    let r = radius
        .min(rect.size.width / 2.0)
        .min(rect.size.height / 2.0);
    let (x, y) = (rect.origin.x, rect.origin.y);
    let (w, h) = (rect.size.width, rect.size.height);
    ctx.move_to_point(x + r, y);
    ctx.add_line_to_point(x + w - r, y);
    ctx.add_quad_curve_to_point(x + w, y, x + w, y + r);
    ctx.add_line_to_point(x + w, y + h - r);
    ctx.add_quad_curve_to_point(x + w, y + h, x + w - r, y + h);
    ctx.add_line_to_point(x + r, y + h);
    ctx.add_quad_curve_to_point(x, y + h, x, y + h - r);
    ctx.add_line_to_point(x, y + r);
    ctx.add_quad_curve_to_point(x, y, x + r, y);
    ctx.close_path();
}

fn fill_rounded_rect(ctx: &CGContext, rect: CGRect, radius: f64, color: (f64, f64, f64)) {
    ctx.set_rgb_fill_color(color.0, color.1, color.2, 1.0);
    add_rounded_rect_path(ctx, rect, radius);
    ctx.fill_path();
}

fn stroke_rounded_rect(ctx: &CGContext, rect: CGRect, radius: f64, color: (f64, f64, f64)) {
    ctx.set_rgb_stroke_color(color.0, color.1, color.2, 1.0);
    ctx.set_line_width(1.0);
    add_rounded_rect_path(ctx, rect, radius);
    ctx.stroke_path();
}

fn fill_rect(ctx: &CGContext, rect: CGRect, color: (f64, f64, f64)) {
    ctx.set_rgb_fill_color(color.0, color.1, color.2, 1.0);
    ctx.fill_rect(rect);
}

fn stroke_rect(ctx: &CGContext, rect: CGRect, color: (f64, f64, f64)) {
    ctx.set_rgb_stroke_color(color.0, color.1, color.2, 1.0);
    ctx.set_line_width(1.0);
    ctx.stroke_rect(rect);
}

fn fill_circle(ctx: &CGContext, center: CGPoint, radius: f64, color: (f64, f64, f64)) {
    ctx.set_rgb_fill_color(color.0, color.1, color.2, 1.0);
    let rect = cg_rect(
        center.x - radius,
        center.y - radius,
        radius * 2.0,
        radius * 2.0,
    );
    ctx.fill_ellipse_in_rect(rect);
}

// =============================================================================
// 性能统计
// =============================================================================

#[derive(Debug)]
pub struct OverlayStats {
    frame_count: AtomicU64,
    tick_count: AtomicU64,
    draw_total_ns: AtomicU64,
    draw_max_ns: AtomicU64,
    interval_sum_ns: AtomicU64,
    interval_max_ns: AtomicU64,
    last_tick_ns: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct StatsSnapshot {
    pub frames: u64,
    pub ticks: u64,
    pub avg_interval_ms: f64,
    pub max_interval_ms: f64,
    pub avg_draw_ms: f64,
    pub max_draw_ms: f64,
}

impl OverlayStats {
    fn new() -> Self {
        Self {
            frame_count: AtomicU64::new(0),
            tick_count: AtomicU64::new(0),
            draw_total_ns: AtomicU64::new(0),
            draw_max_ns: AtomicU64::new(0),
            interval_sum_ns: AtomicU64::new(0),
            interval_max_ns: AtomicU64::new(0),
            last_tick_ns: AtomicU64::new(0),
        }
    }

    fn record_tick(&self) {
        let now = monotonic_ns();
        let prev = self.last_tick_ns.swap(now, Ordering::Relaxed);
        if prev != 0 {
            let dt = now.saturating_sub(prev);
            self.interval_sum_ns.fetch_add(dt, Ordering::Relaxed);
            self.interval_max_ns.fetch_max(dt, Ordering::Relaxed);
        }
        self.tick_count.fetch_add(1, Ordering::Relaxed);
    }

    fn record_draw(&self, elapsed_ns: u64) {
        self.draw_total_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.draw_max_ns.fetch_max(elapsed_ns, Ordering::Relaxed);
        self.frame_count.fetch_add(1, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn snapshot(&self) -> StatsSnapshot {
        let frames = self.frame_count.load(Ordering::Relaxed);
        let ticks = self.tick_count.load(Ordering::Relaxed);
        StatsSnapshot {
            frames,
            ticks,
            avg_interval_ms: {
                let sum = self.interval_sum_ns.load(Ordering::Relaxed);
                let n = ticks.saturating_sub(1);
                if n == 0 {
                    0.0
                } else {
                    sum as f64 / n as f64 / 1e6
                }
            },
            max_interval_ms: self.interval_max_ns.load(Ordering::Relaxed) as f64 / 1e6,
            avg_draw_ms: {
                let sum = self.draw_total_ns.load(Ordering::Relaxed);
                if frames == 0 {
                    0.0
                } else {
                    sum as f64 / frames as f64 / 1e6
                }
            },
            max_draw_ms: self.draw_max_ns.load(Ordering::Relaxed) as f64 / 1e6,
        }
    }
}

fn monotonic_ns() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u64
}

// =============================================================================
// RecordingOverlay + OverlayPanel（NSPanel 子类化）
// =============================================================================

#[derive(Debug, Clone, Copy)]
struct WidthAnimState {
    current_w: f64,
    current_h: f64,
    target_w: f64,
    target_h: f64,
}

impl WidthAnimState {
    fn new(w: f64, h: f64) -> Self {
        Self {
            current_w: w,
            current_h: h,
            target_w: w,
            target_h: h,
        }
    }
}

declare_class!(
    struct OverlayPanel;

    unsafe impl ClassType for OverlayPanel {
        type Super = NSPanel;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "FeiyinOverlayPanel";
    }

    impl DeclaredClass for OverlayPanel {
        type Ivars = PanelIvars;
    }

    unsafe impl OverlayPanel {
        #[method_id(initWithContentRect:styleMask:backing:defer:)]
        fn init_with_content_rect(
            this: Allocated<Self>,
            content_rect: NSRect,
            style_mask: NSWindowStyleMask,
            backing: NSBackingStoreType,
            defer: bool,
        ) -> Retained<Self> {
            let allow_key = PENDING_PANEL_ALLOW_KEY
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
            let this = this.set_ivars(PanelIvars { allow_key });
            unsafe {
                msg_send_id![
                    super(this),
                    initWithContentRect: content_rect,
                    styleMask: style_mask,
                    backing: backing,
                    defer: defer
                ]
            }
        }

        #[method(canBecomeKeyWindow)]
        fn can_become_key_window(&self) -> bool {
            self.ivars().allow_key.load(Ordering::Acquire)
        }

        #[method(canBecomeMainWindow)]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

pub struct RecordingOverlay {
    panel: Retained<OverlayPanel>,
    view: Retained<OverlayView>,
    timer: core_foundation_sys::runloop::CFRunLoopTimerRef,
    #[allow(dead_code)]
    timer_ctx: Box<TimerCtx>,
    stats: Arc<OverlayStats>,
    mode: Arc<Mutex<OverlayMode>>,
    preview_scroll: Arc<Mutex<f64>>,
    width_anim: Arc<Mutex<WidthAnimState>>,
    allow_key: Arc<AtomicBool>,
    auto_close_timer: core_foundation_sys::runloop::CFRunLoopTimerRef,
}

struct TimerCtx {
    panel: *mut OverlayPanel,
    view: *mut OverlayView,
    stats: Arc<OverlayStats>,
    mode: Arc<Mutex<OverlayMode>>,
    width_anim: Arc<Mutex<WidthAnimState>>,
}

extern "C" fn overlay_timer_callback(
    _timer: core_foundation_sys::runloop::CFRunLoopTimerRef,
    info: *mut c_void,
) {
    if info.is_null() {
        return;
    }
    let ctx = unsafe { &*(info as *const TimerCtx) };
    ctx.stats.record_tick();
    if ctx.view.is_null() || ctx.panel.is_null() {
        return;
    }
    let panel = unsafe { &*ctx.panel };
    let view = unsafe { &*ctx.view };
    if !panel.isVisible() {
        return;
    }

    let step_to: Option<(f64, f64)> = ctx.width_anim.try_lock().ok().and_then(|mut anim| {
        if (anim.current_w - anim.target_w).abs() > 0.5
            || (anim.current_h - anim.target_h).abs() > 0.5
        {
            let next_w = advance_width_f64(anim.current_w, anim.target_w);
            let next_h = anim.target_h;
            anim.current_w = next_w;
            anim.current_h = next_h;
            Some((next_w, next_h))
        } else {
            None
        }
    });

    let mut needs_redraw = ctx
        .mode
        .try_lock()
        .ok()
        .is_some_and(|m| m.needs_60fps_tick());

    if let Some((w, h)) = step_to {
        if let Some(mtm) = MainThreadMarker::new() {
            resize_panel_to(panel, mtm, w, h, false);
        }
        needs_redraw = true;
    }

    if needs_redraw {
        unsafe {
            view.setNeedsDisplay(true);
        }
    }
}

fn macos_overlay_frame(visible_frame: NSRect, w: f64, h: f64) -> NSRect {
    let x = visible_frame.origin.x + ((visible_frame.size.width - w) / 2.0).max(0.0);
    let bottom_offset = 64.0_f64.min((visible_frame.size.height - h).max(0.0));
    let y = visible_frame.origin.y + bottom_offset;
    ns_rect(x, y, w, h)
}

fn screen_visible_size(mtm: MainThreadMarker) -> (f64, f64) {
    let Some(screen) = NSScreen::mainScreen(mtm) else {
        return (1440.0, 900.0);
    };
    let vf: NSRect = unsafe { msg_send![&*screen, visibleFrame] };
    (vf.size.width.max(320.0), vf.size.height.max(240.0))
}

fn resize_panel_to(panel: &OverlayPanel, mtm: MainThreadMarker, w: f64, h: f64, display: bool) {
    let current = to_cg_rect(panel.frame());
    if (current.size.width - w).abs() < 0.25 && (current.size.height - h).abs() < 0.25 {
        return;
    }
    let Some(screen) = NSScreen::mainScreen(mtm) else {
        return;
    };
    let vf: NSRect = unsafe { msg_send![&*screen, visibleFrame] };
    let frame = macos_overlay_frame(vf, w, h);
    panel.setFrame_display(frame, display);
}

impl RecordingOverlay {
    pub fn new(levels: AudioLevelBuf) -> anyhow::Result<Self> {
        let _mtm = MainThreadMarker::new().ok_or_else(|| {
            anyhow::anyhow!("RecordingOverlay must be created on the main thread")
        })?;

        let app = NSApplication::sharedApplication(_mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        unsafe {
            app.finishLaunching();
        }

        let screen = NSScreen::mainScreen(_mtm)
            .ok_or_else(|| anyhow::anyhow!("NSScreen::mainScreen returned None"))?;
        let vf: NSRect = unsafe { msg_send![&*screen, visibleFrame] };
        let frame = macos_overlay_frame(vf, SMALL_OVERLAY_W, SMALL_OVERLAY_H);

        let style =
            NSWindowStyleMask::from_bits(NSBorderlessWindowMask.0 | NSNonactivatingPanelMask.0)
                .unwrap_or_else(|| {
                    NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel
                });

        let allow_key = Arc::new(AtomicBool::new(false));
        *PENDING_PANEL_ALLOW_KEY.lock().unwrap() = Some(Arc::clone(&allow_key));
        let panel: Retained<OverlayPanel> = unsafe {
            msg_send_id![
                _mtm.alloc::<OverlayPanel>(),
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::NSBackingStoreBuffered,
                defer: false
            ]
        };

        unsafe {
            panel.setLevel(NSStatusWindowLevel);
            panel.setOpaque(false);
            panel.setBackgroundColor(Some(&NSColor::clearColor()));
            panel.setHasShadow(false);
            let behavior = NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary;
            panel.setCollectionBehavior(behavior);
            panel.setIgnoresMouseEvents(false);
        }

        let stats = Arc::new(OverlayStats::new());
        let mode = Arc::new(Mutex::new(OverlayMode::Recording));
        let preview_scroll = Arc::new(Mutex::new(0.0));
        *PENDING_LEVELS.lock().unwrap() = Some((
            Arc::clone(&levels),
            Arc::clone(&stats),
            Arc::clone(&mode),
            Arc::clone(&preview_scroll),
        ));
        let view = OverlayView::new(_mtm, frame);
        panel.setContentView(Some(view.as_super()));

        let width_anim = Arc::new(Mutex::new(WidthAnimState::new(
            SMALL_OVERLAY_W,
            SMALL_OVERLAY_H,
        )));

        let panel_ptr = &*panel as *const OverlayPanel as *mut OverlayPanel;
        let view_ptr = &*view as *const OverlayView as *mut OverlayView;
        let timer_ctx = Box::new(TimerCtx {
            panel: panel_ptr,
            view: view_ptr,
            stats: Arc::clone(&stats),
            mode: Arc::clone(&mode),
            width_anim: Arc::clone(&width_anim),
        });

        let timer = unsafe { create_overlay_timer(&timer_ctx) };

        let overlay = Self {
            panel,
            view,
            timer,
            timer_ctx,
            stats,
            mode,
            preview_scroll,
            width_anim,
            allow_key,
            auto_close_timer: ptr::null_mut(),
        };

        overlay.show();
        Ok(overlay)
    }

    pub fn show(&self) {
        unsafe {
            let _: () = msg_send![&self.panel, orderFrontRegardless];
        }
    }

    pub fn is_editing(&self) -> bool {
        self.mode.try_lock().ok().is_some_and(|m| m.is_editing())
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    fn set_mode(&self, mode: OverlayMode) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let (screen_w, screen_h) = screen_visible_size(mtm);
        let max_w = overlay_max_width(screen_w);

        let (target_w, target_h, interpolate_width) = match &mode {
            OverlayMode::Recording | OverlayMode::StreamingIdle | OverlayMode::Processing(_) => {
                (SMALL_OVERLAY_W, SMALL_OVERLAY_H, false)
            }
            OverlayMode::RecordingWithText { text, .. } => {
                if text.is_empty() {
                    (SMALL_OVERLAY_W, SMALL_OVERLAY_H, false)
                } else {
                    let tw = measure_text_width(text, FONT_SIZE_TEXT);
                    (streaming_overlay_width(tw, max_w, 0.0), SMALL_OVERLAY_H, true)
                }
            }
            OverlayMode::Editing { text, .. } => {
                let tw = measure_text_width(text, FONT_SIZE_TEXT);
                (
                    streaming_overlay_width(tw, max_w, EDIT_EXTRA_PADDING),
                    SMALL_OVERLAY_H,
                    false,
                )
            }
            OverlayMode::Error(msg) | OverlayMode::Info(msg) => {
                let tw = measure_text_width(msg, FONT_SIZE_TEXT);
                (status_overlay_width(tw, max_w), SMALL_OVERLAY_H, false)
            }
            OverlayMode::Preview(_) => {
                *self.preview_scroll.lock().unwrap() = 0.0;
                let (pw, ph) = preview_overlay_size(screen_w, screen_h);
                (pw, ph, false)
            }
        };

        *self.mode.lock().unwrap() = mode;

        {
            let mut anim = self.width_anim.lock().unwrap();
            anim.target_w = target_w;
            anim.target_h = target_h;
            if !interpolate_width || (anim.current_h - target_h).abs() > 0.5 {
                anim.current_w = target_w;
                anim.current_h = target_h;
                resize_panel_to(&self.panel, mtm, target_w, target_h, true);
            }
        }

        unsafe {
            self.view.setNeedsDisplay(true);
        }
    }

    fn begin_editing(&self, initial_text: &str, target_window: usize) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        self.allow_key.store(true, Ordering::Release);
        OVERLAY_EDITING_ACTIVE.store(true, Ordering::Release);
        let bounds = to_cg_rect(self.view.bounds());
        let w = bounds.size.width;
        let h = bounds.size.height;
        self.view.setup_edit_field(
            &self.panel,
            mtm,
            initial_text,
            target_window,
            w,
            h,
        );
    }

    fn end_editing(&self) {
        self.allow_key.store(false, Ordering::Release);
        OVERLAY_EDITING_ACTIVE.store(false, Ordering::Release);
        self.view.teardown_edit_field(&self.panel);
    }

    pub fn schedule_auto_close(&mut self, auto_close_ms: u64) {
        self.cancel_auto_close();
        let timer = unsafe { create_auto_close_timer(auto_close_ms) };
        if !timer.is_null() {
            self.auto_close_timer = timer;
        }
    }

    pub fn cancel_auto_close(&mut self) {
        if !self.auto_close_timer.is_null() {
            unsafe {
                core_foundation_sys::runloop::CFRunLoopTimerInvalidate(self.auto_close_timer);
                core_foundation_sys::base::CFRelease(self.auto_close_timer as *const c_void);
            }
            self.auto_close_timer = ptr::null_mut();
        }
    }

    pub fn destroy(&mut self) {
        self.end_editing();
        self.cancel_auto_close();
        if !self.timer.is_null() {
            unsafe {
                core_foundation_sys::runloop::CFRunLoopTimerInvalidate(self.timer);
                core_foundation_sys::base::CFRelease(self.timer as *const c_void);
            }
            self.timer = ptr::null_mut();
        }
        self.panel.orderOut(None);
        self.panel.close();
    }
}

impl Drop for RecordingOverlay {
    fn drop(&mut self) {
        self.destroy();
    }
}

unsafe fn create_overlay_timer(ctx: &TimerCtx) -> core_foundation_sys::runloop::CFRunLoopTimerRef {
    use core_foundation_sys::base::kCFAllocatorDefault;
    use core_foundation_sys::runloop::{
        kCFRunLoopDefaultMode, CFRunLoopAddTimer, CFRunLoopGetCurrent, CFRunLoopTimerContext,
        CFRunLoopTimerCreate,
    };

    let mut timer_ctx = CFRunLoopTimerContext {
        version: 0,
        info: ctx as *const TimerCtx as *mut c_void,
        retain: None,
        release: None,
        copyDescription: None,
    };
    let timer = CFRunLoopTimerCreate(
        kCFAllocatorDefault,
        0.0,
        16.0 / 1000.0,
        0,
        0,
        overlay_timer_callback,
        &mut timer_ctx,
    );
    if timer.is_null() {
        return timer;
    }
    let run_loop = CFRunLoopGetCurrent();
    if !run_loop.is_null() {
        CFRunLoopAddTimer(run_loop, timer, kCFRunLoopDefaultMode);
    }
    timer
}

extern "C" fn auto_close_callback(
    _timer: core_foundation_sys::runloop::CFRunLoopTimerRef,
    _info: *mut c_void,
) {
    OVERLAY.with(|cell| {
        let mut slot = cell.borrow_mut();
        let should_hide = slot.as_ref().is_some_and(|o| {
            o.mode
                .try_lock()
                .ok()
                .is_some_and(|m| matches!(*m, OverlayMode::Error(_) | OverlayMode::Info(_)))
        });
        if should_hide && slot.take().is_some() {
            log::info!("overlay auto-closed (error/info timer)");
        }
    });
}

unsafe fn create_auto_close_timer(
    auto_close_ms: u64,
) -> core_foundation_sys::runloop::CFRunLoopTimerRef {
    use core_foundation_sys::base::kCFAllocatorDefault;
    use core_foundation_sys::date::CFAbsoluteTimeGetCurrent;
    use core_foundation_sys::runloop::{
        kCFRunLoopDefaultMode, CFRunLoopAddTimer, CFRunLoopGetCurrent, CFRunLoopTimerContext,
        CFRunLoopTimerCreate,
    };

    let mut timer_ctx = CFRunLoopTimerContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copyDescription: None,
    };
    let fire_date = CFAbsoluteTimeGetCurrent() + auto_close_ms as f64 / 1000.0;
    let timer = CFRunLoopTimerCreate(
        kCFAllocatorDefault,
        fire_date,
        0.0,
        0,
        0,
        auto_close_callback,
        &mut timer_ctx,
    );
    if timer.is_null() {
        return timer;
    }
    let run_loop = CFRunLoopGetCurrent();
    if !run_loop.is_null() {
        CFRunLoopAddTimer(run_loop, timer, kCFRunLoopDefaultMode);
    }
    timer
}

// =============================================================================
// OverlayView：绘制视图（declare_class! 子类化 NSView）
// =============================================================================

declare_class!(
    struct OverlayView;

    unsafe impl ClassType for OverlayView {
        type Super = NSView;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "FeiyinOverlayView";
    }

    impl DeclaredClass for OverlayView {
        type Ivars = OverlayIvars;
    }

    unsafe impl OverlayView {
        #[method_id(initWithFrame:)]
        fn init_with_frame(this: Allocated<Self>, frame: NSRect) -> Retained<Self> {
            let ivars = PENDING_LEVELS
                .lock()
                .unwrap()
                .take()
                .map(|(levels, stats, mode, preview_scroll)| OverlayIvars {
                    levels,
                    stats,
                    mode,
                    preview_scroll,
                    edit_field: RefCell::new(None),
                    editing_target_window: Cell::new(0),
                })
                .unwrap_or_else(|| OverlayIvars {
                    levels: Arc::new(Mutex::new(std::collections::VecDeque::new())),
                    stats: Arc::new(OverlayStats::new()),
                    mode: Arc::new(Mutex::new(OverlayMode::Recording)),
                    preview_scroll: Arc::new(Mutex::new(0.0)),
                    edit_field: RefCell::new(None),
                    editing_target_window: Cell::new(0),
                });
            let this = this.set_ivars(ivars);
            unsafe { msg_send_id![super(this), initWithFrame: frame] }
        }

        #[method(isFlipped)]
        fn is_flipped(&self) -> bool {
            true
        }

        #[method(drawRect:)]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            self.render_overlay();
        }

        #[method(mouseDown:)]
        fn mouse_down(&self, event: &NSEvent) {
            let mode = self
                .ivars()
                .mode
                .try_lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or(OverlayMode::Recording);
            match mode {
                OverlayMode::Recording | OverlayMode::StreamingIdle => {
                    self.handle_recording_click(event);
                }
                OverlayMode::RecordingWithText { ref text, .. } => {
                    if self.hit_test_stop_button(event) {
                        self.handle_cancel_recording();
                    } else if !text.is_empty() && self.hit_test_text_area(event) {
                        log::info!("overlay: streaming text clicked, entering edit mode");
                        emit_ui_event(MacOverlayUiEvent::EditRequested);
                    }
                }
                OverlayMode::Editing { .. } => {
                    if self.hit_test_stop_button(event) {
                        self.submit_current_edit();
                    }
                }
                OverlayMode::Preview(text) => {
                    self.handle_preview_click(event, &text);
                }
                OverlayMode::Processing(_) | OverlayMode::Error(_) | OverlayMode::Info(_) => {}
            }
        }

        #[method(scrollWheel:)]
        fn scroll_wheel(&self, event: &NSEvent) {
            let mode = self
                .ivars()
                .mode
                .try_lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or(OverlayMode::Recording);
            let OverlayMode::Preview(text) = mode else {
                return;
            };
            let bounds = to_cg_rect(self.bounds());
            let lay = preview_body_layout(bounds.size.width, bounds.size.height);
            let body_w = (lay.body_right - lay.body_left).max(1.0);
            let body_h = (lay.body_bottom - lay.body_top).max(1.0);
            let content_h = measure_wrapped_text_height(&text, FONT_SIZE_TEXT, body_w);
            let max_scroll = preview_max_scroll(content_h, body_h);
            let (dy, precise): (f64, bool) = unsafe {
                (
                    msg_send![event, scrollingDeltaY],
                    msg_send![event, hasPreciseScrollingDeltas],
                )
            };
            let delta_px = if precise { dy } else { dy * 12.0 };
            if let Ok(mut s) = self.ivars().preview_scroll.lock() {
                *s = preview_clamp_scroll(*s - delta_px, max_scroll);
            }
            unsafe {
                self.setNeedsDisplay(true);
            }
        }

        #[method(acceptsFirstMouse:)]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[method(onEditSubmit:)]
        fn on_edit_submit(&self, _sender: *mut AnyObject) {
            self.submit_current_edit();
        }

        #[method(cancelOperation:)]
        fn cancel_operation(&self, _sender: *mut AnyObject) {
            log::info!("overlay: Esc pressed in editing mode, cancelling");
            trigger_cancel_signals();
            emit_ui_event(MacOverlayUiEvent::CancelRequested);
        }
    }
);

impl OverlayView {
    fn new(_mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        unsafe { msg_send_id![_mtm.alloc::<Self>(), initWithFrame: frame] }
    }

    fn setup_edit_field(
        &self,
        panel: &OverlayPanel,
        mtm: MainThreadMarker,
        initial_text: &str,
        target_window: usize,
        w: f64,
        h: f64,
    ) {
        self.ivars().editing_target_window.set(target_window);
        let field_rect = ns_rect(
            EDIT_FIELD_LEFT_INSET,
            6.0,
            (w - EDIT_FIELD_LEFT_INSET - EDIT_FIELD_RIGHT_INSET).max(40.0),
            (h - 12.0).max(18.0),
        );

        let existing = self.ivars().edit_field.borrow().clone();
        let field = if let Some(existing) = existing {
            unsafe {
                let _: () = msg_send![&*existing, setFrame: field_rect];
            }
            existing
        } else {
            let Some(tf_cls) = AnyClass::get("NSTextField") else {
                log::warn!("overlay edit: NSTextField class not found");
                return;
            };
            unsafe {
                let ns_val = NSString::from_str(initial_text);
                let field: Retained<AnyObject> =
                    msg_send_id![tf_cls, textFieldWithString: &*ns_val];
                let _: () = msg_send![&*field, setFrame: field_rect];
                let _: () = msg_send![&*field, setEditable: true];
                let _: () = msg_send![&*field, setSelectable: true];
                let _: () = msg_send![&*field, setBordered: false];
                let _: () = msg_send![&*field, setBezeled: false];
                let _: () = msg_send![&*field, setDrawsBackground: false];
                let _: () = msg_send![&*field, setFocusRingType: 1_usize];
                let white = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 1.0);
                let _: () = msg_send![&*field, setTextColor: &*white];
                if let Some(font_cls) = AnyClass::get("NSFont") {
                    let font: Retained<AnyObject> =
                        msg_send_id![font_cls, systemFontOfSize: FONT_SIZE_TEXT];
                    let _: () = msg_send![&*field, setFont: &*font];
                }
                let cell: Option<Retained<AnyObject>> = msg_send_id![&*field, cell];
                if let Some(cell) = cell {
                    let _: () = msg_send![&*cell, setUsesSingleLineMode: true];
                    let _: () = msg_send![&*cell, setScrollable: true];
                    let _: () = msg_send![&*cell, setWraps: false];
                    let _: () = msg_send![&*cell, setLineBreakMode: 2_usize];
                }
                let target_obj: &AnyObject = self.as_ref();
                let _: () = msg_send![&*field, setTarget: Some(target_obj)];
                let _: () = msg_send![&*field, setAction: sel!(onEditSubmit:)];
                let _: () = msg_send![self, addSubview: &*field];
                *self.ivars().edit_field.borrow_mut() = Some(field.clone());
                field
            }
        };

        let app = NSApplication::sharedApplication(mtm);
        unsafe {
            let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: false];
            let _: () = msg_send![&app, activateIgnoringOtherApps: true];
        }
        panel.makeKeyAndOrderFront(None);
        unsafe {
            let _: bool = msg_send![panel, makeFirstResponder: Some(&*field)];
        }
    }

    fn teardown_edit_field(&self, panel: &OverlayPanel) {
        let field = self.ivars().edit_field.borrow_mut().take();
        self.ivars().editing_target_window.set(0);
        if let Some(field) = field {
            unsafe {
                let _: bool = msg_send![panel, makeFirstResponder: None::<&AnyObject>];
                let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: true];
                let _: () = msg_send![&*field, removeFromSuperview];
            }
        }
    }

    fn read_edit_text(&self) -> Option<(String, usize)> {
        let field = self.ivars().edit_field.borrow().clone()?;
        let target_window = self.ivars().editing_target_window.get();
        let ns_str: Retained<NSString> = unsafe { msg_send_id![&*field, stringValue] };
        let text = ns_string_to_rust(&ns_str);
        Some((text, target_window))
    }

    fn submit_current_edit(&self) {
        let Some((text, target_window)) = self.read_edit_text() else {
            return;
        };
        log::info!(
            "overlay: edit submitted ({} chars, target_window={})",
            text.chars().count(),
            target_window
        );
        emit_ui_event(MacOverlayUiEvent::SubmitRequested {
            text,
            target_window,
        });
    }

    fn hit_test_stop_button(&self, event: &NSEvent) -> bool {
        let Some((x, y)) = self.local_point(event) else {
            return false;
        };
        let b = to_cg_rect(self.bounds());
        let bl = b.origin.x + b.size.width - 25.0;
        let bt = b.origin.y + (b.size.height - STOP_BTN_SIZE) / 2.0;
        x >= bl && x <= bl + STOP_BTN_SIZE && y >= bt && y <= bt + STOP_BTN_SIZE
    }

    fn hit_test_text_area(&self, event: &NSEvent) -> bool {
        let Some((x, y)) = self.local_point(event) else {
            return false;
        };
        let hit_rect = text_hit_rect_for_bounds(to_cg_rect(self.bounds()));
        rect_contains(hit_rect, CGPoint::new(x, y))
    }

    fn handle_cancel_recording(&self) {
        trigger_cancel_signals();
        emit_ui_event(MacOverlayUiEvent::CancelRequested);
        log::info!("overlay: stop button clicked, cancel requested");
    }

    fn handle_recording_click(&self, event: &NSEvent) {
        if self.hit_test_stop_button(event) {
            self.handle_cancel_recording();
        }
    }

    fn handle_preview_click(&self, event: &NSEvent, text: &str) {
        let Some((x, y)) = self.local_point(event) else {
            return;
        };
        let local = CGPoint::new(x, y);
        let geo = preview_geometry(to_cg_rect(self.bounds()));
        if rect_contains(geo.copy, local) {
            log::info!("overlay preview: copy button clicked");
            if let Err(e) = super::copy_text_to_clipboard(text) {
                log::error!("overlay preview: copy_text_to_clipboard failed: {}", e);
            }
            emit_ui_event(MacOverlayUiEvent::PreviewCopied);
            request_overlay(OverlayRequest::Hide);
        } else if rect_contains(geo.close, local) || rect_contains(geo.title_close, local) {
            log::info!("overlay preview: close button clicked");
            emit_ui_event(MacOverlayUiEvent::CancelRequested);
            request_overlay(OverlayRequest::Hide);
        }
    }

    fn local_point(&self, event: &NSEvent) -> Option<(f64, f64)> {
        let loc = unsafe { event.locationInWindow() };
        let p = self.convertPoint_fromView(loc, None);
        Some((p.x, p.y))
    }

    fn render_overlay(&self) {
        let Some(ctx) = current_cg_context() else {
            return;
        };
        let mode = self
            .ivars()
            .mode
            .try_lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or(OverlayMode::Recording);
        let scroll = self
            .ivars()
            .preview_scroll
            .try_lock()
            .ok()
            .map(|s| *s)
            .unwrap_or(0.0);
        let rect = to_cg_rect(self.bounds());
        let start = monotonic_ns();
        match mode {
            OverlayMode::Recording => {
                let levels = Arc::clone(&self.ivars().levels);
                draw_overlay(&ctx, rect, &levels);
            }
            OverlayMode::StreamingIdle => {
                let levels = Arc::clone(&self.ivars().levels);
                draw_streaming_idle_overlay(&ctx, rect, &levels);
            }
            OverlayMode::RecordingWithText {
                ref text,
                tentative_tail,
            } => {
                let levels = Arc::clone(&self.ivars().levels);
                if text.is_empty() {
                    draw_streaming_idle_overlay(&ctx, rect, &levels);
                } else {
                    draw_streaming_text_overlay(&ctx, rect, &levels, text, tentative_tail);
                }
            }
            OverlayMode::Editing { .. } => {
                draw_editing_overlay(&ctx, rect);
            }
            OverlayMode::Processing(message) => {
                draw_processing_overlay(&ctx, rect, &message);
            }
            OverlayMode::Error(message) => {
                draw_error_overlay(&ctx, rect, &message);
            }
            OverlayMode::Info(message) => {
                draw_info_overlay(&ctx, rect, &message);
            }
            OverlayMode::Preview(text) => {
                draw_preview_overlay(&ctx, rect, &text, scroll);
            }
        }
        self.ivars().stats.record_draw(monotonic_ns() - start);
    }
}

#[allow(deprecated)]
fn current_cg_context() -> Option<CGContext> {
    unsafe {
        let ns_ctx = NSGraphicsContext::currentContext()?;
        let port = ns_ctx.graphicsPort();
        Some(CGContext::from_existing_context_ptr(
            port.as_ptr() as *mut CGContextSys
        ))
    }
}

// =============================================================================
// 共享绘制组件
// =============================================================================

fn draw_mic_indicator_and_left_sep(ctx: &CGContext, rect: CGRect, levels: &AudioLevelBuf) {
    let h = rect.size.height;
    let circ_l = rect.origin.x + CIRC_LEFT;
    let circ_t = rect.origin.y + (h - CIRC_SIZE) / 2.0;
    let (buf_empty, has_audio) = {
        if let Ok(q) = levels.lock() {
            let empty = q.is_empty();
            let audio = !empty && q.iter().any(|v| v.current > 0.01);
            (empty, audio)
        } else {
            (true, false)
        }
    };
    let circ_color = if buf_empty {
        RED_STREAM_FAILED
    } else if has_audio {
        BRAND_ORANGE
    } else {
        GRAY_SILENT
    };
    fill_circle(
        ctx,
        CGPoint::new(circ_l + CIRC_SIZE / 2.0, circ_t + CIRC_SIZE / 2.0),
        CIRC_SIZE / 2.0,
        circ_color,
    );

    let sep_l_x = rect.origin.x + 30.0;
    let cy = rect.origin.y + h / 2.0;
    let sep_half = SEP_HEIGHT / 2.0;
    fill_rect(
        ctx,
        cg_rect(sep_l_x - SEP_WIDTH / 2.0, cy - sep_half, SEP_WIDTH, SEP_HEIGHT),
        BORDER_GRAY,
    );
}

fn draw_right_separator_and_stop_button(ctx: &CGContext, rect: CGRect) {
    let w = rect.size.width;
    let h = rect.size.height;
    let cy = rect.origin.y + h / 2.0;
    let sep_half = SEP_HEIGHT / 2.0;
    let sep_r_x = rect.origin.x + w - 36.0;
    fill_rect(
        ctx,
        cg_rect(sep_r_x - SEP_WIDTH / 2.0, cy - sep_half, SEP_WIDTH, SEP_HEIGHT),
        BORDER_GRAY,
    );

    let bl = rect.origin.x + w - 25.0;
    let bt = rect.origin.y + (h - STOP_BTN_SIZE) / 2.0;
    let outer = cg_rect(bl, bt, STOP_BTN_SIZE, STOP_BTN_SIZE);
    stroke_rect(ctx, outer, BRAND_ORANGE);
    let inner = cg_rect(
        bl + (STOP_BTN_SIZE - STOP_BTN_INNER) / 2.0,
        bt + (STOP_BTN_SIZE - STOP_BTN_INNER) / 2.0,
        STOP_BTN_INNER,
        STOP_BTN_INNER,
    );
    fill_rect(ctx, inner, BRAND_ORANGE);
}

fn current_ui_language() -> UiLanguage {
    OVERLAY_UI_LANGUAGE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().copied())
        .unwrap_or(UiLanguage::Chinese)
}

// =============================================================================
// 各状态绘制
// =============================================================================

fn draw_overlay(ctx: &CGContext, rect: CGRect, levels: &AudioLevelBuf) {
    let w = rect.size.width;
    let h = rect.size.height;
    let cy = rect.origin.y + h / 2.0;
    ctx.set_should_antialias(true);

    fill_rounded_rect(ctx, rect, CORNER_RADIUS, BG_DARK);
    stroke_rounded_rect(ctx, rect, CORNER_RADIUS, BORDER_GRAY);
    draw_mic_indicator_and_left_sep(ctx, rect, levels);

    let sep_l_x = rect.origin.x + 30.0;
    let sep_r_x = rect.origin.x + w - 36.0;
    let ww = sep_r_x - sep_l_x - 24.0;
    let total_bar_width = BAR_COUNT as f64 * BAR_WIDTH + (BAR_COUNT - 1) as f64 * BAR_GAP;
    let wl = sep_l_x + 12.0 + (ww - total_bar_width) / 2.0;

    let half = BAR_COUNT / 2;
    let snapshot: Vec<f32> = if let Ok(mut q) = levels.lock() {
        for lvl in q.iter_mut() {
            lvl.update(lvl.current, DECAY_RATE);
        }
        let len = q.len();
        (0..half)
            .map(|i| {
                let idx = len.saturating_sub(1 + i);
                if idx < len {
                    q[idx].display_value()
                } else {
                    0.0
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    for side in 0..2 {
        for i in 0..half {
            let v = snapshot.get(i).copied().unwrap_or(0.0);
            let weight: f64 = 0.4
                + 0.6
                    * (std::f64::consts::FRAC_PI_2 * i as f64 / (half as f64 - 1.0).max(1.0))
                        .cos()
                        .powi(2);
            let v_gain = (v as f64 * BAR_GAIN * weight).min(1.0);
            let bh = if v_gain > 0.01 {
                BAR_MIN_H + v_gain * (BAR_MAX_H - BAR_MIN_H)
            } else {
                BAR_STATIC_H
            };
            let x = if side == 0 {
                wl + (half as f64 - 1.0 - i as f64) * BAR_STEP
            } else {
                wl + (half as f64 + i as f64) * BAR_STEP
            };
            let bar = cg_rect(x, cy - bh / 2.0, BAR_WIDTH, bh);
            fill_rect(ctx, bar, BRAND_ORANGE);
        }
    }

    draw_right_separator_and_stop_button(ctx, rect);
}

fn draw_streaming_idle_overlay(ctx: &CGContext, rect: CGRect, levels: &AudioLevelBuf) {
    let w = rect.size.width;
    let h = rect.size.height;
    ctx.set_should_antialias(true);

    fill_rounded_rect(ctx, rect, CORNER_RADIUS, BG_DARK);
    stroke_rounded_rect(ctx, rect, CORNER_RADIUS, BORDER_GRAY);
    draw_mic_indicator_and_left_sep(ctx, rect, levels);

    let hint = i18n::get(current_ui_language()).overlay_listening_hint;
    let text_rect = cg_rect(
        rect.origin.x + STREAMING_TEXT_LEFT_MARGIN,
        rect.origin.y + 4.0,
        (w - STREAMING_TEXT_LEFT_MARGIN - STREAMING_TEXT_RIGHT_MARGIN).max(1.0),
        (h - 8.0).max(1.0),
    );
    with_cocoa_clip(text_rect, || {
        draw_text_styled(text_rect, hint, TEXT_WHITE, true, FONT_SIZE_TEXT, false);
    });

    draw_right_separator_and_stop_button(ctx, rect);
}

fn draw_streaming_text_overlay(
    ctx: &CGContext,
    rect: CGRect,
    levels: &AudioLevelBuf,
    text: &str,
    tentative_tail: usize,
) {
    let w = rect.size.width;
    let h = rect.size.height;
    ctx.set_should_antialias(true);

    fill_rounded_rect(ctx, rect, CORNER_RADIUS, BG_DARK);
    stroke_rounded_rect(ctx, rect, CORNER_RADIUS, BORDER_GRAY);
    draw_mic_indicator_and_left_sep(ctx, rect, levels);

    let text_left = rect.origin.x + STREAMING_TEXT_LEFT_MARGIN;
    let text_right = (rect.origin.x + w - STREAMING_TEXT_RIGHT_MARGIN).max(text_left + 1.0);
    let text_top = rect.origin.y + 4.0;
    let text_h = (h - 8.0).max(1.0);
    let visible_w = (text_right - text_left).max(1.0);

    let text_w = measure_text_width(text, FONT_SIZE_TEXT);
    let scroll_x = streaming_scroll_offset(text_w, visible_w);
    let draw_w = text_w.max(visible_w) + 8.0;
    let draw_rect = cg_rect(text_left - scroll_x, text_top, draw_w, text_h);

    let total_chars = text.chars().count();
    let split_x = if tentative_tail > 0 {
        let stable_chars = total_chars.saturating_sub(tentative_tail);
        if stable_chars < total_chars {
            let prefix: String = text.chars().take(stable_chars).collect();
            let prefix_w = measure_text_width(&prefix, FONT_SIZE_TEXT);
            Some((text_left - scroll_x + prefix_w).clamp(text_left, text_right))
        } else {
            None
        }
    } else {
        None
    };

    match split_x {
        Some(sx) => {
            if sx > text_left {
                let clip_l = cg_rect(text_left, text_top, sx - text_left, text_h);
                with_cocoa_clip(clip_l, || {
                    draw_text_styled(draw_rect, text, TEXT_WHITE, false, FONT_SIZE_TEXT, false);
                });
            }
            if text_right > sx {
                let clip_r = cg_rect(sx, text_top, text_right - sx, text_h);
                with_cocoa_clip(clip_r, || {
                    draw_text_styled(
                        draw_rect,
                        text,
                        TEXT_TENTATIVE,
                        false,
                        FONT_SIZE_TEXT,
                        false,
                    );
                });
            }
        }
        None => {
            let clip = cg_rect(text_left, text_top, visible_w, text_h);
            with_cocoa_clip(clip, || {
                draw_text_styled(draw_rect, text, TEXT_WHITE, false, FONT_SIZE_TEXT, false);
            });
        }
    }

    draw_right_separator_and_stop_button(ctx, rect);
}

fn draw_edit_icon(ctx: &CGContext, x: f64, y: f64) {
    static EDIT_ICON_RGBA: OnceLock<Vec<u8>> = OnceLock::new();
    let px = EDIT_ICON_RGBA.get_or_init(|| crate::ui::menu_icons::edit_icon_rgba(18));
    for row in 0..18usize {
        for col in 0..18usize {
            let idx = (row * 18 + col) * 4;
            let a = px[idx + 3];
            if a == 0 {
                continue;
            }
            ctx.set_rgb_fill_color(
                px[idx] as f64 / 255.0,
                px[idx + 1] as f64 / 255.0,
                px[idx + 2] as f64 / 255.0,
                a as f64 / 255.0,
            );
            ctx.fill_rect(cg_rect(x + col as f64, y + row as f64, 1.0, 1.0));
        }
    }
}

fn draw_editing_overlay(ctx: &CGContext, rect: CGRect) {
    let w = rect.size.width;
    let h = rect.size.height;
    ctx.set_should_antialias(true);

    fill_rounded_rect(ctx, rect, CORNER_RADIUS, BG_DARK);
    stroke_rounded_rect(ctx, rect, CORNER_RADIUS, BORDER_GRAY);

    // 左侧铅笔图标 + 左分割线
    draw_edit_icon(ctx, rect.origin.x + 6.0, rect.origin.y + (h - 18.0) / 2.0);
    let sep_l_x = rect.origin.x + 30.0;
    let cy = rect.origin.y + h / 2.0;
    let sep_half = SEP_HEIGHT / 2.0;
    fill_rect(
        ctx,
        cg_rect(sep_l_x - SEP_WIDTH / 2.0, cy - sep_half, SEP_WIDTH, SEP_HEIGHT),
        BORDER_GRAY,
    );

    // 右侧橙色提交按钮 ⏎
    let bs = STOP_BTN_SIZE;
    let bl = rect.origin.x + w - 25.0;
    let bt = rect.origin.y + (h - bs) / 2.0;
    let btn_rect = cg_rect(bl, bt, bs, bs);
    fill_rounded_rect(ctx, btn_rect, 5.0, BRAND_ORANGE);
    stroke_rounded_rect(
        ctx,
        cg_rect(bl + 0.5, bt + 0.5, bs - 1.0, bs - 1.0),
        5.0,
        BRAND_ORANGE,
    );
    draw_text_styled(btn_rect, "\u{23CE}", BG_DARK, true, FONT_SIZE_SM, false);
}

fn draw_processing_overlay(ctx: &CGContext, rect: CGRect, message: &str) {
    ctx.set_should_antialias(true);
    fill_rounded_rect(ctx, rect, PROC_CORNER_RADIUS, PROC_BG_DARK);
    stroke_rounded_rect(ctx, rect, PROC_CORNER_RADIUS, BORDER_GRAY);
    draw_shimmer(ctx, rect);
    draw_text_styled(rect, message, BRAND_ORANGE, true, FONT_SIZE_SM, false);
}

fn draw_shimmer(ctx: &CGContext, rect: CGRect) {
    let w = rect.size.width;
    let win_h = (rect.size.height - 2.0).max(1.0);
    let glow_w_total = PROC_GLOW_HALF * 2.0;
    let travel = (w + glow_w_total) as f32;
    let phase = ((monotonic_ns() / 1_000_000) % 2400) as f32 / 2400.0;
    let beam_cx = rect.origin.x - PROC_GLOW_HALF + (travel * phase) as f64;
    let slice_w = ((glow_w_total + PROC_SLICES as f64 - 1.0) / PROC_SLICES as f64).max(1.0);

    for i in 0..PROC_SLICES {
        let t = (i as f32 / (PROC_SLICES - 1) as f32) * 2.0 - 1.0;
        let alpha = ((-3.0_f32 * t * t).exp() * 150.0) as u8;
        if alpha == 0 {
            continue;
        }
        let x_dst = beam_cx - PROC_GLOW_HALF + i as f64 * slice_w;
        let x1 = x_dst.max(rect.origin.x + 1.0);
        let x2 = (x_dst + slice_w).min(rect.origin.x + w - 1.0);
        let sw = x2 - x1;
        if sw <= 0.0 {
            continue;
        }
        fill_rect_alpha(
            ctx,
            cg_rect(x1, rect.origin.y + 1.0, sw, win_h),
            PROC_SILVER,
            alpha as f64 / 255.0,
        );
    }
}

fn draw_status_dot_overlay(
    ctx: &CGContext,
    rect: CGRect,
    message: &str,
    dot_color: (f64, f64, f64),
    text_color: (f64, f64, f64),
) {
    let w = rect.size.width;
    let h = rect.size.height;
    ctx.set_should_antialias(true);

    fill_rounded_rect(ctx, rect, CORNER_RADIUS, ERR_BG_DARK);
    stroke_rounded_rect(ctx, rect, CORNER_RADIUS, BORDER_GRAY);

    let circ_d = ERR_CIRCLE_D;
    let circ_x = rect.origin.x + 12.0 + circ_d / 2.0;
    let cy = rect.origin.y + h / 2.0;
    fill_circle(ctx, CGPoint::new(circ_x, cy), circ_d / 2.0, dot_color);

    let text_left = rect.origin.x + STATUS_TEXT_LEFT;
    let text_w = (w - STATUS_TEXT_LEFT - STATUS_TEXT_RIGHT).max(1.0);
    let text_rect = cg_rect(text_left, rect.origin.y + 4.0, text_w, (h - 8.0).max(1.0));
    with_cocoa_clip(text_rect, || {
        draw_text_styled(text_rect, message, text_color, false, FONT_SIZE_TEXT, true);
    });
}

fn draw_error_overlay(ctx: &CGContext, rect: CGRect, message: &str) {
    draw_status_dot_overlay(ctx, rect, message, ERR_RED, BRAND_ORANGE);
}

fn draw_info_overlay(ctx: &CGContext, rect: CGRect, message: &str) {
    draw_status_dot_overlay(ctx, rect, message, INFO_BLUE, TEXT_WHITE);
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PreviewRects {
    pub copy: CGRect,
    pub close: CGRect,
    pub title_close: CGRect,
}

fn preview_geometry(bounds: CGRect) -> PreviewRects {
    let w = bounds.size.width;
    let h = bounds.size.height;
    let total_w = PREVIEW_BTN_W * 2.0 + PREVIEW_BTN_GAP;
    let btn_left = bounds.origin.x + (w - total_w) / 2.0;
    let btn_top = bounds.origin.y + h - PREVIEW_BTN_H - 10.0;
    let copy = cg_rect(btn_left, btn_top, PREVIEW_BTN_W, PREVIEW_BTN_H);
    let close = cg_rect(
        btn_left + PREVIEW_BTN_W + PREVIEW_BTN_GAP,
        btn_top,
        PREVIEW_BTN_W,
        PREVIEW_BTN_H,
    );
    let title_close = cg_rect(bounds.origin.x + w - 26.0, bounds.origin.y + 5.0, 18.0, 18.0);
    PreviewRects {
        copy,
        close,
        title_close,
    }
}

fn draw_preview_overlay(ctx: &CGContext, rect: CGRect, text: &str, scroll: f64) {
    let w = rect.size.width;
    let h = rect.size.height;
    let strings = i18n::get(current_ui_language());

    ctx.set_should_antialias(true);
    fill_rounded_rect(ctx, rect, CORNER_RADIUS, ERR_BG_DARK);
    stroke_rounded_rect(ctx, rect, CORNER_RADIUS, BORDER_GRAY);

    // 标题栏（28px 高）
    let title_rect = cg_rect(
        rect.origin.x + 26.0,
        rect.origin.y + 4.0,
        w - 52.0,
        PREVIEW_TITLE_BAR_H - 8.0,
    );
    draw_text_styled(
        title_rect,
        strings.preview_title_bar,
        BRAND_ORANGE,
        true,
        FONT_SIZE_SM,
        false,
    );

    // 标题分隔线
    fill_rect(
        ctx,
        cg_rect(rect.origin.x + 8.0, rect.origin.y + PREVIEW_TITLE_BAR_H, w - 16.0, 1.0),
        BORDER_GRAY,
    );

    // 正文（多行换行 + 垂直滚动）
    let lay = preview_body_layout(w, h);
    let body_w = (lay.body_right - lay.body_left).max(1.0);
    let body_h = (lay.body_bottom - lay.body_top).max(1.0);
    let content_h = measure_wrapped_text_height(text, FONT_SIZE_TEXT, body_w);
    let max_scroll = preview_max_scroll(content_h, body_h);
    let clamped_scroll = preview_clamp_scroll(scroll, max_scroll);

    let body_clip = cg_rect(
        rect.origin.x + lay.body_left,
        rect.origin.y + lay.body_top,
        body_w,
        body_h,
    );
    let body_draw = cg_rect(
        rect.origin.x + lay.body_left,
        rect.origin.y + lay.body_top - clamped_scroll,
        body_w,
        content_h.max(body_h),
    );
    with_cocoa_clip(body_clip, || {
        draw_wrapped_text(body_draw, text, PREVIEW_BODY_TEXT, FONT_SIZE_TEXT);
    });

    if max_scroll > 0.5 && content_h > 0.0 {
        let thumb_h = (body_h * body_h / content_h).clamp(16.0, body_h);
        let thumb_top =
            rect.origin.y + lay.body_top + (body_h - thumb_h) * clamped_scroll / max_scroll;
        fill_rounded_rect(
            ctx,
            cg_rect(
                rect.origin.x + lay.scrollbar_x,
                thumb_top,
                lay.scrollbar_w,
                thumb_h,
            ),
            3.0,
            BTN_BORDER,
        );
    }

    // 底栏分隔线
    fill_rect(
        ctx,
        cg_rect(rect.origin.x + 8.0, rect.origin.y + h - PREVIEW_BOTTOM_BAR_H, w - 16.0, 1.0),
        BORDER_GRAY,
    );

    let geo = preview_geometry(rect);
    stroke_rounded_rect(ctx, geo.copy, 8.0, BTN_BORDER);
    draw_text_styled(
        geo.copy,
        strings.preview_copy_btn,
        BRAND_ORANGE,
        true,
        FONT_SIZE_SM,
        false,
    );
    stroke_rounded_rect(ctx, geo.close, 8.0, BTN_BORDER);
    draw_text_styled(
        geo.close,
        strings.preview_close,
        GRAY_SILENT,
        true,
        FONT_SIZE_SM,
        false,
    );

    stroke_rounded_rect(ctx, geo.title_close, 6.0, BTN_BORDER);
    draw_text_styled(
        geo.title_close,
        "\u{2715}",
        BRAND_ORANGE,
        true,
        FONT_SIZE_SM,
        false,
    );
}

// =============================================================================
// Cocoa 文本测量与绘制（raw objc2 msg_send，无需额外 Cargo feature）
// =============================================================================

fn ns_string_to_rust(ns: &NSString) -> String {
    let utf8: *const std::ffi::c_char = unsafe { msg_send![ns, UTF8String] };
    if utf8.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(utf8).to_string_lossy().into_owned() }
    }
}

fn build_text_attrs(
    font_size: f64,
    color: (f64, f64, f64),
    line_break_mode: Option<usize>,
) -> Option<Retained<AnyObject>> {
    unsafe {
        let font_cls = AnyClass::get("NSFont")?;
        let font: Retained<AnyObject> = msg_send_id![font_cls, systemFontOfSize: font_size];
        let ns_color = NSColor::colorWithSRGBRed_green_blue_alpha(color.0, color.1, color.2, 1.0);
        let mdict_cls = AnyClass::get("NSMutableDictionary")?;
        let mdict: Retained<AnyObject> = msg_send_id![mdict_cls, dictionary];
        let key_font = NSString::from_str("NSFont");
        let key_color = NSString::from_str("NSColor");
        let _: () = msg_send![&mdict, setObject: &*font, forKey: &*key_font];
        let _: () = msg_send![&mdict, setObject: &*ns_color, forKey: &*key_color];
        if let Some(mode) = line_break_mode {
            if let Some(para_cls) = AnyClass::get("NSMutableParagraphStyle") {
                let para: Retained<AnyObject> = msg_send_id![para_cls, new];
                let _: () = msg_send![&para, setLineBreakMode: mode];
                let key_para = NSString::from_str("NSParagraphStyle");
                let _: () = msg_send![&mdict, setObject: &*para, forKey: &*key_para];
            }
        }
        Some(mdict)
    }
}

fn measure_text_width(text: &str, font_size: f64) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let Some(attrs) = build_text_attrs(font_size, TEXT_WHITE, None) else {
        return text.chars().count() as f64 * font_size * 0.65;
    };
    let ns = NSString::from_str(text);
    let size: NSSize = unsafe { msg_send![&ns, sizeWithAttributes: Some(&*attrs)] };
    size.width.ceil().max(0.0)
}

fn measure_wrapped_text_height(text: &str, font_size: f64, width: f64) -> f64 {
    if text.is_empty() || width <= 1.0 {
        return 0.0;
    }
    // NSLineBreakByWordWrapping = 0
    let Some(attrs) = build_text_attrs(font_size, TEXT_WHITE, Some(0)) else {
        return font_size * 1.4;
    };
    let ns = NSString::from_str(text);
    let constraint = NSSize::new(width, 100_000.0);
    // NSStringDrawingUsesLineFragmentOrigin = 1
    let bounds: NSRect = unsafe {
        msg_send![
            &ns,
            boundingRectWithSize: constraint,
            options: 1_isize,
            attributes: Some(&*attrs),
            context: None::<&AnyObject>
        ]
    };
    bounds.size.height.ceil().max(0.0) + 2.0
}

fn with_cocoa_clip(clip_rect: CGRect, draw_fn: impl FnOnce()) {
    let Some(ctx_cls) = AnyClass::get("NSGraphicsContext") else {
        draw_fn();
        return;
    };
    let Some(path_cls) = AnyClass::get("NSBezierPath") else {
        draw_fn();
        return;
    };
    let clip_ns = ns_rect(
        clip_rect.origin.x,
        clip_rect.origin.y,
        clip_rect.size.width,
        clip_rect.size.height,
    );
    unsafe {
        let _: () = msg_send![ctx_cls, saveGraphicsState];
        let _: () = msg_send![path_cls, clipRect: clip_ns];
        draw_fn();
        let _: () = msg_send![ctx_cls, restoreGraphicsState];
    }
}

fn draw_text_styled(
    rect: CGRect,
    text: &str,
    color: (f64, f64, f64),
    centered: bool,
    font_size: f64,
    truncate_tail: bool,
) {
    // NSLineBreakByTruncatingTail = 4
    let lb = if truncate_tail { Some(4) } else { None };
    let Some(attrs) = build_text_attrs(font_size, color, lb) else {
        return;
    };
    unsafe {
        let ns = NSString::from_str(text);
        let size: NSSize = msg_send![&ns, sizeWithAttributes: Some(&*attrs)];
        let y = rect.origin.y + (rect.size.height - size.height) / 2.0;
        if truncate_tail && size.width > rect.size.width {
            let draw_rect = ns_rect(rect.origin.x, y, rect.size.width, size.height);
            let _: () = msg_send![&ns, drawInRect: draw_rect, withAttributes: Some(&*attrs)];
        } else {
            let x = if centered {
                rect.origin.x + (rect.size.width - size.width) / 2.0
            } else {
                rect.origin.x
            };
            let draw_rect = ns_rect(x, y, size.width, size.height);
            let _: () = msg_send![&ns, drawInRect: draw_rect, withAttributes: Some(&*attrs)];
        }
    }
}

fn draw_wrapped_text(rect: CGRect, text: &str, color: (f64, f64, f64), font_size: f64) {
    // NSLineBreakByWordWrapping = 0
    let Some(attrs) = build_text_attrs(font_size, color, Some(0)) else {
        return;
    };
    let ns = NSString::from_str(text);
    let draw_rect = ns_rect(
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    );
    unsafe {
        // NSStringDrawingUsesLineFragmentOrigin = 1
        let _: () = msg_send![
            &ns,
            drawWithRect: draw_rect,
            options: 1_isize,
            attributes: Some(&*attrs),
            context: None::<&AnyObject>
        ];
    }
}

fn fill_rect_alpha(ctx: &CGContext, rect: CGRect, color: (f64, f64, f64), alpha: f64) {
    ctx.set_rgb_fill_color(color.0, color.1, color.2, alpha);
    ctx.fill_rect(rect);
}

fn rect_contains(rect: CGRect, p: CGPoint) -> bool {
    p.x >= rect.origin.x
        && p.x <= rect.origin.x + rect.size.width
        && p.y >= rect.origin.y
        && p.y <= rect.origin.y + rect.size.height
}

// =============================================================================
// 单元测试（纯算术，无需窗口服务器 / GUI 会话）
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::overlay::{new_audio_level_buf, push_level};

    #[test]
    fn waveform_weight_center_is_largest() {
        let w0 = 0.4f64 + 0.6 * (std::f64::consts::FRAC_PI_2 * 0.0 / 15.0).cos().powi(2);
        let w15 = 0.4f64 + 0.6 * (std::f64::consts::FRAC_PI_2 * 15.0 / 15.0).cos().powi(2);
        assert!((w0 - 1.0).abs() < 0.001, "center weight must be 1.0");
        assert!((w15 - 0.4).abs() < 0.001, "edge weight must be 0.4");
    }

    #[test]
    fn waveform_height_mapping() {
        let gain: f64 = 2.5;
        let vg_high = (1.0 * gain * 1.0).min(1.0);
        assert_eq!(vg_high, 1.0);
        let bh_high = BAR_MIN_H + vg_high * (BAR_MAX_H - BAR_MIN_H);
        assert!((bh_high - BAR_MAX_H).abs() < 0.001);
        let vg_low: f64 = 0.0;
        let bh_low = if vg_low > 0.01 {
            BAR_MIN_H
        } else {
            BAR_STATIC_H
        };
        assert_eq!(bh_low, BAR_STATIC_H);
    }

    #[test]
    fn indicator_state_logic() {
        let levels = new_audio_level_buf();
        assert!(levels.lock().unwrap().is_empty());
        push_level(&levels, 0.5);
        {
            let q = levels.lock().unwrap();
            let audio = !q.is_empty() && q.iter().any(|v| v.current > 0.01);
            assert!(audio);
        }
        let silent = new_audio_level_buf();
        push_level(&silent, 0.0);
        push_level(&silent, 0.0);
        {
            let q = silent.lock().unwrap();
            let audio = !q.is_empty() && q.iter().any(|v| v.current > 0.01);
            assert!(!audio, "0.0 levels must not count as audio");
        }
    }

    #[test]
    fn decay_rate_matches_windows() {
        assert_eq!(DECAY_RATE, 0.02);
    }

    #[test]
    fn waveform_center_symmetric_mapping() {
        let half: usize = 16;
        let snapshot = vec![0.9f32, 0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2];
        for i in 0..half {
            let lx = (half as f64 - 1.0 - i as f64) * BAR_STEP;
            let rx = (half as f64 + i as f64) * BAR_STEP;
            assert!(lx < rx, "left bar must be left of right bar");
        }
        assert!(snapshot.len() <= half);
    }

    static TEST_GUARD: Mutex<()> = Mutex::new(());

    #[test]
    fn request_channel_last_wins() {
        let _guard = TEST_GUARD.lock().unwrap();

        request_overlay(OverlayRequest::Show);
        request_overlay(OverlayRequest::Hide);
        assert_eq!(
            *PENDING_REQUEST.lock().unwrap(),
            Some(OverlayRequest::Hide),
            "Show→Hide 连发，槽内必须只剩 Hide（last wins），Show 不得残留"
        );
        let hide_before = overlay_hide_seq();
        poll_pending_overlay();
        assert!(PENDING_REQUEST.lock().unwrap().is_none(), "poll 后槽应排空");
        assert!(
            overlay_hide_seq() > hide_before,
            "Hide 执行后 overlay_hide_seq 必须递增以唤醒注入线程"
        );
        let suppressed_before = overlay_hide_seq();
        ack_overlay_hide_suppressed();
        assert_eq!(overlay_hide_seq(), suppressed_before + 1);

        request_overlay(OverlayRequest::Hide);
        request_overlay(OverlayRequest::Show);
        assert_eq!(
            *PENDING_REQUEST.lock().unwrap(),
            Some(OverlayRequest::Show),
            "Hide→Show 连发，槽内必须只剩 Show（last wins）"
        );
        poll_pending_overlay();
        assert!(PENDING_REQUEST.lock().unwrap().is_none(), "poll 后槽应排空");
    }

    #[test]
    fn request_channel_cross_thread_last_wins() {
        let _guard = TEST_GUARD.lock().unwrap();

        std::thread::spawn(|| {
            request_overlay(OverlayRequest::Show);
            request_overlay(OverlayRequest::Hide);
        })
        .join()
        .unwrap();
        assert_eq!(
            *PENDING_REQUEST.lock().unwrap(),
            Some(OverlayRequest::Hide),
            "跨线程连发，槽内必须只剩 Hide（last wins）"
        );
        poll_pending_overlay();
        assert!(PENDING_REQUEST.lock().unwrap().is_none(), "poll 后槽应排空");
    }

    #[test]
    fn new_off_main_thread_returns_err() {
        let buf = new_audio_level_buf();
        let result = RecordingOverlay::new(buf);
        assert!(result.is_err(), "非主线程创建必须返回 Err");
    }

    #[test]
    fn poll_show_off_main_thread_no_panic() {
        let _guard = TEST_GUARD.lock().unwrap();

        request_overlay(OverlayRequest::Show);
        poll_pending_overlay();
        OVERLAY.with(|cell| {
            assert!(
                cell.borrow().is_none(),
                "非主线程 poll Show 不得建浮层，slot 必须保持 None"
            );
        });
    }

    #[test]
    fn overlay_frame_anchors_above_bottom_of_visible_frame() {
        let vf = ns_rect(0.0, 60.0, 1440.0, 815.0);
        let small = macos_overlay_frame(vf, SMALL_OVERLAY_W, SMALL_OVERLAY_H);
        assert!((small.origin.x - 600.0).abs() < 0.001);
        assert!((small.origin.y - 124.0).abs() < 0.001);

        let (pw, ph) = preview_overlay_size(1440.0, 815.0);
        let preview = macos_overlay_frame(vf, pw, ph);
        assert!((preview.origin.x - (1440.0 - pw) / 2.0).abs() < 0.001);
        assert!((preview.origin.y - 124.0).abs() < 0.001);
    }

    #[test]
    fn overlay_frame_preserves_secondary_monitor_origin_and_clamps_short_height() {
        let secondary = ns_rect(1440.0, -100.0, 1920.0, 1080.0);
        let frame = macos_overlay_frame(secondary, SMALL_OVERLAY_W, SMALL_OVERLAY_H);
        assert!((frame.origin.x - 2280.0).abs() < 0.001);
        assert!((frame.origin.y - (-36.0)).abs() < 0.001);

        let tiny = ns_rect(0.0, 0.0, 300.0, 80.0);
        let clamped = macos_overlay_frame(tiny, SMALL_OVERLAY_W, SMALL_OVERLAY_H);
        assert!((clamped.origin.y - 44.0).abs() < 0.001);
    }

    #[test]
    fn streaming_and_status_width_clamp_and_scroll_contract() {
        let max_w = overlay_max_width(1440.0);
        assert_eq!(max_w, 720.0);
        assert_eq!(streaming_overlay_width(10.0, max_w, 0.0), SMALL_OVERLAY_W);
        assert_eq!(streaming_overlay_width(300.0, max_w, 0.0), 391.0);
        assert_eq!(streaming_overlay_width(300.0, max_w, EDIT_EXTRA_PADDING), 415.0);
        assert_eq!(streaming_overlay_width(2000.0, max_w, 0.0), 720.0);

        assert_eq!(status_overlay_width(20.0, max_w), SMALL_OVERLAY_W);
        assert_eq!(status_overlay_width(400.0, max_w), 450.0);
        assert_eq!(status_overlay_width(1200.0, max_w), 720.0);

        assert_eq!(streaming_scroll_offset(100.0, 149.0), 0.0);
        assert_eq!(streaming_scroll_offset(240.0, 149.0), 91.0);
    }

    #[test]
    fn advance_width_interpolates_without_snap() {
        assert_eq!(advance_width_f64(240.0, 440.0), 290.0);
        assert_eq!(advance_width_f64(440.0, 240.0), 390.0);
        assert_eq!(advance_width_f64(240.0, 241.0), 241.0);
    }

    #[test]
    fn preview_layout_and_scroll_clamp_match_windows_spec() {
        assert_eq!(preview_overlay_size(1440.0, 900.0), (544.0, 140.0));
        assert_eq!(preview_overlay_size(800.0, 600.0), (400.0, 140.0));

        let lay = preview_body_layout(544.0, 140.0);
        assert_eq!(lay.body_left, 14.0);
        assert_eq!(lay.body_top, 36.0);
        assert_eq!(lay.body_bottom, 108.0);
        assert_eq!(lay.scrollbar_w, 6.0);
        assert!(lay.scrollbar_x > lay.body_right);

        assert_eq!(preview_max_scroll(60.0, 72.0), 0.0);
        assert_eq!(preview_max_scroll(200.0, 72.0), 128.0);
        assert_eq!(preview_clamp_scroll(-10.0, 128.0), 0.0);
        assert_eq!(preview_clamp_scroll(50.0, 128.0), 50.0);
        assert_eq!(preview_clamp_scroll(999.0, 128.0), 128.0);
    }

    #[test]
    fn text_hit_rect_excludes_mic_and_stop_button() {
        let bounds = cg_rect(0.0, 0.0, 360.0, 36.0);
        let hit = text_hit_rect_for_bounds(bounds);
        assert_eq!(hit.origin.x, STREAMING_TEXT_LEFT_MARGIN);
        assert_eq!(hit.origin.x + hit.size.width, 360.0 - STREAMING_TEXT_RIGHT_MARGIN);
        assert!(!rect_contains(hit, CGPoint::new(15.0, 18.0)));
        assert!(!rect_contains(hit, CGPoint::new(340.0, 18.0)));
        assert!(rect_contains(hit, CGPoint::new(100.0, 18.0)));
    }
}
