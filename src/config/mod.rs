use anyhow::Result;
use atomic_write_file::AtomicWriteFile;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;

/// 最大录音时长（秒），硬编码，不可通过 config 修改。
/// 沿革：DUAL-PATH-REFINE-364（Gavin 2026-09-22）300 → **180**（当时为配合路B 全量解码预算）。
/// 🔴 FIX-REMOVE-HARDSPLIT-370（Gavin 2026-09-22）：180 → **300**（5 分钟，产品特性）。
/// **为什么现在能放开**：滑动窗口（367）落地后，录音总时长与 KV 预算**彻底解耦** ——
/// 进模型的永远是「一个窗口」而非整段录音，单次解码输入约 ≤ 12s
/// （381 起：切片超 10s 在字缝切、窗口上限 10s），与录 3 分钟还是 5 分钟无关。实际代价仅两项且都很小：
/// ① 音频缓冲 300s×16000×4B ≈ 18MB；② 松手后只解最后一窗（约 10s），约等 2~3 秒。
/// 对比已摘接线的 363 路B 全量解码（`PATH_B_WIRED_367=false`）：300s 要解整段、约等 123 秒
/// 且 KV 逼近撞顶 —— 那正是当初压到 180s 的原因，该理由现已不成立。
pub const MAX_RECORD_SECONDS: u64 = 300;
/// 最长静默间隔（毫秒），超过此时长无声音则自动停止录音
pub const SILENCE_DURATION_MS: u64 = 30_000;

/// serde 缺省 `true`（FLASH-P3-E）。
fn default_true() -> bool {
    true
}

fn default_auto_learn_threshold() -> u32 {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LlmConfig {
    pub api_url: String,
    pub api_key: String,
    pub model: String,
    pub enabled: bool,
    #[serde(default)]
    pub connectivity_verified: bool,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.openai.com/v1".to_string(),
            api_key: String::new(),
            model: "gpt-4o-mini".to_string(),
            enabled: true,
            connectivity_verified: false,
        }
    }
}

/// How the hotkey triggers recording.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum HotkeyMode {
    /// Hold key → record; release → process
    PushToTalk,
    /// First press → start; second press → process
    Toggle,
}

impl Default for HotkeyMode {
    fn default() -> Self {
        HotkeyMode::Toggle
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HotkeyConfig {
    /// Virtual key code (Windows VK_ constants)
    pub vk_code: u32,
    /// Modifier flags: 0x0001=Alt, 0x0002=Ctrl, 0x0004=Shift, 0x0008=Win
    pub modifiers: u32,
    pub display_name: String,
    /// Recording trigger mode
    pub mode: HotkeyMode,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        // Default: F9 (no modifiers), Toggle mode
        Self {
            vk_code: 0x78, // VK_F9
            modifiers: 0,
            display_name: "F9".to_string(),
            mode: HotkeyMode::Toggle,
        }
    }
}

/// Target language for translation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum TranslationLanguage {
    /// Chinese output. Simplified/traditional follows audio.chinese_script.
    Chinese,
    English,
}

impl Default for TranslationLanguage {
    fn default() -> Self {
        TranslationLanguage::Chinese
    }
}

/// Translation hotkey and target configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranslationConfig {
    pub enabled: bool,
    /// Virtual key code for the translation modifier. 0 = unset.
    pub vk_code: u32,
    pub display_name: String,
    /// TRANS-BIDIR-001: direction is now auto-derived from content (contains_han).
    /// This field is retained as a "last-used direction cache" for engine preloading
    /// at startup — it is NOT a user-facing setting and no longer gates translation.
    pub target_language: TranslationLanguage,
}

impl Default for TranslationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            vk_code: 0,
            display_name: String::new(),
            target_language: TranslationLanguage::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioConfig {
    pub silence_threshold: f32,
    /// ASR transcription language: "zh", "en", "ja", "ko", "auto", etc.
    pub transcription_language: String,
    /// Chinese output script (only applies when transcription_language is "zh").
    #[serde(default)]
    pub chinese_script: ChineseScript,
    /// Opacity of the recording overlay window (0.3 – 1.0).  Default 0.75.
    #[serde(default = "default_overlay_opacity")]
    pub overlay_opacity: f32,
    /// Selected audio input device name (empty = use system default)
    #[serde(default)]
    pub input_device: String,
    /// Enable streaming ASR mode (2-pass: streaming + offline correction)
    #[serde(default)]
    pub enable_streaming: bool,
    /// ASR 模型选择（FLASH-P3-A，DEC-114 起只剩两项）：
    /// "feiyin_server"（连识别服务 flashasr，新装默认）| "fun_asr_realtime"（直连阿里 FunASR，用户自己的 Key）。
    /// 旧值 performance / accuracy / local_realtime / qwen_audio_online / qwen3_online（及任何未知值）
    /// 加载时静默迁移为 "feiyin_server"（见 `migrate_legacy_asr_model`）；缺字段同样落 "feiyin_server"。
    #[serde(default = "default_asr_model")]
    pub asr_model: String,
    /// 在线 ASR API Key（DEC-028，ASR-041-B 改名为通用名，与具体模型代号解耦）
    /// #[serde(alias)] 保证存量 config.toml 里的 `qwen3_api_key` 仍能正确读入
    /// ASR-056: qwen_audio_online 与 fun_asr_realtime 两族共用同一 API Key（同 workspace）
    #[serde(default, alias = "qwen3_api_key")]
    pub asr_online_api_key: String,
    /// 在线 ASR 服务 URL（ASR-041-B 改名为通用名，与具体模型代号解耦）
    /// 默认北京 region：wss://{WorkspaceId}.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference
    /// #[serde(alias)] 免疫含 038-A 字段名的存量配置
    /// ASR-056: qwen_audio_online 与 fun_asr_realtime 两族共用同一端点（官方文档并列两模型）
    #[serde(default = "default_asr_online_url", alias = "qwen_asr_url")]
    pub asr_online_url: String,
    /// 在线 ASR 模型 ID（ASR-041-B 改名为通用名）
    /// ASR-056: 此字段为「当前生效的在线模型串」，加载时经 resolve_online_model_id 守卫：
    /// 配置串前缀必须与所选族匹配，否则回落到族默认（FLASH-P3-A 起只剩 fun_asr_realtime → "fun-asr-realtime"）。
    /// 前缀守卫防「选 fun-asr 但配置串还是 qwen 的」静默串味（主控 2026-08-18 裁决）
    #[serde(default = "default_asr_online_model", alias = "qwen_asr_model")]
    pub asr_online_model: String,
    /// ASR-056: VAD 断句静音阈值（ms），config.toml 隐藏字段（不进 UI，DEC-031）。
    ///
    /// ASR-SEG-229（2026-09-20）：默认 800 → 2000。
    /// 800 比官方默认 1300 还激进，Gavin 端测「稍一停顿就被判句尾，输出切碎且每段带标点」。
    /// 提阈值让中句停顿不再触发服务端 VAD 断句，从源头减少碎句与句末标点。
    /// 端点预览走中间结果、「final_text = confirmed + current」不丢尾字，故提阈值零成本。
    /// 官方文档默认 1300ms，范围 200-6000ms。
    #[serde(default = "default_asr_online_max_sentence_silence")]
    pub asr_online_max_sentence_silence: i64,
    /// ASR-SEG-229: 在线 ASR 语义断句/标点开关，config.toml 隐藏字段（不进 UI，DEC-031）。
    ///
    /// 官方 `semantic_punctuation_enabled`：true=服务端按语义断句（更准但延迟高）、
    /// false=按 `asr_online_max_sentence_silence` 静音阈值做 VAD 断句。
    /// ASR-SEG-229 两轴的第二轴；与 `asr_online_max_sentence_silence` 同属在线 ASR 隐藏调参。
    /// FLASH-P3-E（Gavin 10-30「直连阿里直接采用语义断句，这个不必要再测试了，以前测试过」）：缺省改 true ——
    /// 按停顿断句会在话没说完的停顿处收句号（DEC-108），输入法已无本地标点模型做接缝重判。
    #[serde(default = "default_true")]
    pub asr_online_semantic_punctuation_enabled: bool,
    // FLASH-P3-A：`asr_local_realtime_unlocked`（本地实时档解锁开关）随本地档删除；
    // 存量 config.toml 里的该字段由 serde 忽略（未设 deny_unknown_fields），下次保存时自然消失。
}

fn default_overlay_opacity() -> f32 {
    1.0
}

/// 存量配置缺 `asr_model` 字段时的回落值。FLASH-P3-A：原回落值 "performance"（本地档）已删除 ⇒ 同新装默认。
fn default_asr_model() -> String {
    NEW_INSTALL_ASR_MODEL.to_string()
}

/// FLASH-P3-A（DEC-114）：**新装**默认模型 = 连识别服务 flashasr（输入法不再带本地模型）。
/// 用于 `AudioConfig::default()`（无配置文件 = 新装）与 `assets/default-config.toml`。
pub(crate) const NEW_INSTALL_ASR_MODEL: &str = "feiyin_server";

/// FLASH-P3-A：配置里 `asr_model` 的合法取值（其余一律迁移为 [`NEW_INSTALL_ASR_MODEL`]）。
const VALID_ASR_MODELS: [&str; 2] = ["feiyin_server", "fun_asr_realtime"];

/// FLASH-P3-A：旧档位静默迁移（参照原 ASR-HIDE-ACCURACY-001 accuracy→performance 写法）。
/// performance / accuracy / local_realtime / qwen_audio_online / qwen3_online 及任何未知值 ⇒ "feiyin_server"。
/// 返回是否改写（调用方据此落盘，避免下次启动重复迁移 + 设置界面与后台一致）。
fn migrate_legacy_asr_model(cfg: &mut AppConfig) -> bool {
    if VALID_ASR_MODELS.contains(&cfg.audio.asr_model.as_str()) {
        return false;
    }
    log::info!(
        "FLASH-P3-A: migrating legacy asr_model='{}' -> '{}'",
        cfg.audio.asr_model,
        NEW_INSTALL_ASR_MODEL
    );
    cfg.audio.asr_model = NEW_INSTALL_ASR_MODEL.to_string();
    true
}

fn default_asr_online_url() -> String {
    // ASR-038-B: Inference API 端点主机名须为 {WorkspaceId}.{region}.maas.aliyuncs.com
    // （035 研究文档 A6）。现有项目 WorkspaceId = llm-kudx4dj2bfqn4gr2（北京 region），
    // 与旧 Realtime API 同一 workspace 同一 key，仅路径 /realtime → /inference。
    "wss://llm-kudx4dj2bfqn4gr2.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference".to_string()
}

fn default_asr_online_model() -> String {
    // FLASH-P3-A：qwen_audio_online 族已删除，默认模型串改为 fun_asr_realtime 族默认（见 default_online_model_for_family）。
    "fun-asr-realtime".to_string()
}

/// ASR-056: VAD 断句静音阈值默认值（ms）
///
/// ASR-SEG-229（2026-09-20）：默认 800 → 2000。
/// 800 比官方默认 1300 还激进，Gavin 端测出现碎句 + 满屏句号；提阈值从源头减少
/// 服务端 VAD 断句次数（端点预览走中间结果，不依赖确认句，故零代价）。
/// 官方文档默认 1300ms，范围 200-6000ms；A/B 时可改 config.toml 独立验证。
fn default_asr_online_max_sentence_silence() -> i64 {
    2000
}

/// ASR-056: 每个在线 ASR 族的默认模型串（前缀守卫回落用）
///
/// 族由 `asr_model` 顶层选择器决定。FLASH-P3-A 起在线族只剩 "fun_asr_realtime"（qwen_audio_online 已删）。
/// 前缀守卫规则（主控 2026-08-18 裁决）：
/// - 配置里的 `asr_online_model` 串前缀必须与所选族的默认串前缀相符
///   （前缀 = 第一个 `-` 之前的部分，如 "qwen-audio..." → "qwen-audio"，
///   "fun-asr..." → "fun-asr"）。这样 `fun-asr-realtime-2025-11-07` 快照版
///   仍能覆盖默认 `fun-asr-realtime`。
/// - 冲突（UI 选 fun-asr 但配置串还是 qwen 的）→ 打警告 + 回落到族默认串
/// - 两族都不匹配（自建/代理/未知前缀）→ 照用并记一条日志
pub fn default_online_model_for_family(asr_model: &str) -> &'static str {
    match asr_model {
        // FLASH-P3-A：只剩 fun_asr_realtime 一族；其他值（feiyin_server 不用此串）同样回落 fun-asr 默认。
        _ => "fun-asr-realtime",
    }
}

/// ASR-056: 提取模型串的族前缀（前两段，用 `-` 分割取 2 段再 join，小写化）
///
/// 主控 2026-08-18 验收裁决：取第一个 `-` 之前的部分会得到 "qwen"/"fun"，
/// 而 known_prefixes 是 ["qwen-audio","fun-asr"]，永远匹配不上 → 守卫失效。
/// 修法：取前**两段**，与注释、known_prefixes、测试期望一致。
///
/// 例："qwen-audio-3.0-asr-flash-streaming" → "qwen-audio"
///     "fun-asr-realtime" → "fun-asr"
///     "fun-asr-realtime-2025-11-07" → "fun-asr"
///     "my-custom-model" → "my-custom"
///     "nodash" → "nodash"
///     "single-dash" → "single-dash"
fn model_family_prefix(model_id: &str) -> String {
    // 🔴 必须是「前两段」而不是 splitn(2)：splitn 会把余下全部留在第二段
    // （"qwen-audio-3.0-asr" → ["qwen", "audio-3.0-asr"]），拼回去等于原串，
    // 于是与 known_prefixes 永远比不上、守卫静默失效。用 split + take(2)。
    let mut it = model_id.split('-');
    match (it.next(), it.next()) {
        (Some(first), Some(second)) => {
            format!("{}-{}", first.to_lowercase(), second.to_lowercase())
        }
        (Some(first), None) => first.to_lowercase(),
        _ => String::new(),
    }
}

/// ASR-056: 在线模型串前缀守卫（纯函数，可单测）
///
/// 根据顶层 `asr_model` 选择器（族权威）与配置里的 `asr_online_model` 串（可能过期），
/// 返回实际生效的模型串。
///
/// 规则：
/// - 族前缀匹配 → 照用配置串（允许快照版/自定义版覆盖族默认）
/// - 族前缀不匹配且配置串不属于任何已知族 → 照用并记日志（自建/代理场景）
/// - 族前缀不匹配且配置串属于另一个已知族 → 回落到族默认串 + warn
/// - 配置串为空 → 回落到族默认串（serde default 路径）
pub fn resolve_online_model_id(asr_model: &str, configured_model_id: &str) -> String {
    let family_default = default_online_model_for_family(asr_model);
    let family_prefix = model_family_prefix(family_default);

    let configured_trimmed = configured_model_id.trim();
    if configured_trimmed.is_empty() {
        return family_default.to_string();
    }

    let configured_prefix = model_family_prefix(configured_trimmed);
    if configured_prefix == family_prefix {
        // 族匹配，照用配置串（可能是快照版/自定义版）
        return configured_trimmed.to_string();
    }

    // 检查配置串是否属于另一个已知族
    let known_prefixes = ["qwen-audio", "fun-asr"];
    if known_prefixes.contains(&configured_prefix.as_str()) {
        // 属于另一个已知族 → 静默串味风险，回落 + warn
        log::warn!(
            "ASR-056: online model id '{}' prefix '{}' does not match family '{}' (asr_model='{}'); \
             falling back to family default '{}'",
            configured_trimmed,
            configured_prefix,
            family_prefix,
            asr_model,
            family_default
        );
        return family_default.to_string();
    }

    // 不属于任何已知族（自建/代理）→ 照用并记日志
    log::info!(
        "ASR-056: online model id '{}' has unknown prefix '{}' (not in {:?}); \
         using as-is for family '{}'",
        configured_trimmed,
        configured_prefix,
        known_prefixes,
        asr_model
    );
    configured_trimmed.to_string()
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            silence_threshold: 0.01,
            transcription_language: "zh".to_string(),
            chinese_script: ChineseScript::Simplified,
            overlay_opacity: default_overlay_opacity(),
            input_device: String::new(),
            enable_streaming: false, // 默认使用 offline 模式
            asr_model: NEW_INSTALL_ASR_MODEL.to_string(),
            asr_online_api_key: String::new(),
            asr_online_url: default_asr_online_url(),
            asr_online_model: default_asr_online_model(),
            asr_online_max_sentence_silence: default_asr_online_max_sentence_silence(),
            // ASR-SEG-229: 默认 false = VAD 断句（保持既有行为），A/B 走 config.toml
            asr_online_semantic_punctuation_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InjectionConfig {
    /// true = clipboard+Ctrl+V, false = SendInput char-by-char
    pub use_clipboard: bool,
    /// ms to wait before restoring clipboard
    pub clipboard_delay_ms: u64,
}

impl Default for InjectionConfig {
    fn default() -> Self {
        Self {
            use_clipboard: true,
            clipboard_delay_ms: 150,
        }
    }
}

/// Which Chinese character script to output (only used when transcription_language is "zh").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChineseScript {
    Simplified,
    Traditional,
}

impl Default for ChineseScript {
    fn default() -> Self {
        ChineseScript::Simplified
    }
}

/// UI display language.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum UiLanguage {
    Chinese,
    TraditionalChinese,
    English,
}

impl Default for UiLanguage {
    fn default() -> Self {
        UiLanguage::Chinese
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PunctuationConfig {
    #[serde(default = "default_punctuation_enabled")]
    pub enabled: bool,
    /// V091-PUNCT-TAIL-214: 句尾不显示标点符号开关。
    ///
    /// true 时无视文本长度恒剥末尾标点（复用 `strip_trailing_punctuation`）；
    /// false 时行为与改动前逐字一致（仅短文本剥尾）。默认关。
    #[serde(default = "default_strip_trailing")]
    pub strip_trailing: bool,
    /// flashasr API.md v1.5.0: 启用增强结巴 / 口水 / 重复词优化（parameters.feiyin.enhanced_disfluency）。
    /// true 时启用后端增强管线，false 时回落既有保守规则和流程。默认关。
    #[serde(default)]
    pub enhanced_disfluency: bool,
}

fn default_punctuation_enabled() -> bool {
    true
}

fn default_strip_trailing() -> bool {
    false
}

impl Default for PunctuationConfig {
    fn default() -> Self {
        Self {
            enabled: default_punctuation_enabled(),
            strip_trailing: default_strip_trailing(),
            enhanced_disfluency: false,
        }
    }
}

/// SC-LLM-485 / SC-PUNCT-486（Gavin 10-14）：功能开关的全局快捷方式 =
/// **分左右**的一个 Ctrl / Alt / Command（macOS） + 一个字母或数字（「保留 右Ctrl+1/2/3 兼容并放开 Command」）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShortcutBinding {
    /// 功能键 VK：`0xA2` 左Ctrl / `0xA3` 右Ctrl / `0xA4` 左Alt(Option) / `0xA5` 右Alt(Option) / `0x5B` 左Command / `0x5C` 右Command；0 = 未设置。
    pub modifier: u32,
    /// 字母 `0x41..=0x5A` / 数字 `0x30..=0x39`；0 = 未设置。
    pub key: u32,
}

pub const VK_LCONTROL: u32 = 0xA2;
pub const VK_RCONTROL: u32 = 0xA3;
pub const VK_LMENU: u32 = 0xA4;
pub const VK_RMENU: u32 = 0xA5;
pub const VK_LWIN: u32 = 0x5B;
pub const VK_RWIN: u32 = 0x5C;

impl ShortcutBinding {
    pub const fn new(modifier: u32, key: u32) -> Self {
        Self { modifier, key }
    }

    /// 功能键是左右 Ctrl / Alt / Command 之一、主键是字母或数字 ⇒ 可用；否则视为未设置。
    pub fn is_valid(&self) -> bool {
        matches!(
            self.modifier,
            VK_LCONTROL | VK_RCONTROL | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN
        ) && matches!(self.key, 0x30..=0x39 | 0x41..=0x5A)
    }

    /// 与热键冲突的原因（Gavin「要判断，当前用户设置的功能键是否已经设置为热键」）。
    /// 冲突的快捷方式不生效：功能键被录音热键钩子吞掉、按了也只会开始录音。
    pub fn conflict_with(
        &self,
        hotkey: &HotkeyConfig,
        translation: &TranslationConfig,
    ) -> Option<ShortcutConflict> {
        if !self.is_valid() {
            return None;
        }
        if hotkey.vk_code == self.modifier {
            return Some(ShortcutConflict::RecordingKey);
        }
        if translation.enabled && translation.vk_code != 0 && translation.vk_code == self.modifier {
            return Some(ShortcutConflict::TranslationKey);
        }
        let mod_flag = match self.modifier {
            VK_LCONTROL | VK_RCONTROL => 0x0002,
            VK_LMENU | VK_RMENU => 0x0001,
            VK_LWIN | VK_RWIN => 0x0008,
            _ => 0,
        };
        if hotkey.vk_code == self.key && hotkey.modifiers == mod_flag {
            return Some(ShortcutConflict::SameAsRecording);
        }
        None
    }
}

/// [`ShortcutBinding::conflict_with`] 的冲突类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutConflict {
    /// 功能键本身就是录音热键（如录音热键 = 右Alt，快捷方式 = 右Alt+1）。
    RecordingKey,
    /// 功能键本身就是（已启用的）翻译热键。
    TranslationKey,
    /// 整个组合与录音热键相同（录音热键 = Ctrl+1 这类组合键）。
    SameAsRecording,
}

/// 哪个功能开关的快捷方式（主程序按键监听 → 控制器）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    /// 「启用LLM输出优化」（`llm.enabled`）。
    LlmToggle,
    /// 「句尾不显示标点符号」（`punctuation.strip_trailing`）。
    StripTrailingToggle,
    /// SC-SCRIPT-489：「中文输出」简体 ↔ 繁体（`audio.chinese_script`）。
    ChineseScriptToggle,
    /// flashasr API.md v1.5.0：「增强结巴重复词优化」（`punctuation.enhanced_disfluency`）。
    EnhancedDisfluencyToggle,
}

impl ShortcutAction {
    /// 全部快捷方式，**顺序即重复时的优先级**（相同组合只有排在前面的生效）。
    /// 设置界面 `SHORTCUT_ACTIONS` 同序。
    pub const ALL: [ShortcutAction; 4] = [
        ShortcutAction::LlmToggle,
        ShortcutAction::StripTrailingToggle,
        ShortcutAction::ChineseScriptToggle,
        ShortcutAction::EnhancedDisfluencyToggle,
    ];
}

fn default_llm_toggle_shortcut() -> ShortcutBinding {
    // 默认 右Ctrl+1：左Ctrl+1 / 左Ctrl+2 是浏览器切标签、Excel 设置格式等常用组合，全局拦截会把它们吃掉。
    ShortcutBinding::new(VK_RCONTROL, 0x31)
}

fn default_strip_trailing_shortcut() -> ShortcutBinding {
    ShortcutBinding::new(VK_RCONTROL, 0x32)
}

fn default_chinese_script_shortcut() -> ShortcutBinding {
    ShortcutBinding::new(VK_RCONTROL, 0x33)
}

fn default_enhanced_disfluency_shortcut() -> ShortcutBinding {
    // 与 1/2/3 一致默认使用 右Ctrl+4，避免吃掉浏览器切标签等 左Ctrl+4 组合。
    ShortcutBinding::new(VK_RCONTROL, 0x34)
}

/// SC-LLM-485 / SC-PUNCT-486 / SC-SCRIPT-489：功能开关快捷方式。字段定义与 src-tauri/src/config.rs 保持一致。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShortcutsConfig {
    #[serde(default = "default_llm_toggle_shortcut")]
    pub llm_toggle: ShortcutBinding,
    #[serde(default = "default_strip_trailing_shortcut")]
    pub strip_trailing_toggle: ShortcutBinding,
    /// 0.9.6 首包没有此项 ⇒ 读到旧配置补默认 右Ctrl+3。
    #[serde(default = "default_chinese_script_shortcut")]
    pub chinese_script_toggle: ShortcutBinding,
    /// 旧配置没有此项 ⇒ 补默认 右Ctrl+4。
    #[serde(default = "default_enhanced_disfluency_shortcut")]
    pub enhanced_disfluency_toggle: ShortcutBinding,
}

impl Default for ShortcutsConfig {
    fn default() -> Self {
        Self {
            llm_toggle: default_llm_toggle_shortcut(),
            strip_trailing_toggle: default_strip_trailing_shortcut(),
            chinese_script_toggle: default_chinese_script_shortcut(),
            enhanced_disfluency_toggle: default_enhanced_disfluency_shortcut(),
        }
    }
}

impl ShortcutsConfig {
    pub fn binding(&self, action: ShortcutAction) -> ShortcutBinding {
        match action {
            ShortcutAction::LlmToggle => self.llm_toggle,
            ShortcutAction::StripTrailingToggle => self.strip_trailing_toggle,
            ShortcutAction::ChineseScriptToggle => self.chinese_script_toggle,
            ShortcutAction::EnhancedDisfluencyToggle => self.enhanced_disfluency_toggle,
        }
    }
}

impl AppConfig {
    /// 当前**生效**的快捷方式（未设置 / 与热键冲突的剔除；组合相同时只留 [`ShortcutAction::ALL`] 里靠前的）。
    pub fn active_shortcuts(&self) -> Vec<(ShortcutAction, ShortcutBinding)> {
        let mut out: Vec<(ShortcutAction, ShortcutBinding)> = Vec::new();
        for action in ShortcutAction::ALL {
            let binding = self.shortcuts.binding(action);
            if binding.is_valid()
                && binding
                    .conflict_with(&self.hotkey, &self.translation)
                    .is_none()
                && !out.iter().any(|(_, b)| *b == binding)
            {
                out.push((action, binding));
            }
        }
        out
    }

    /// 快捷方式切换开关 —— 与设置界面点开关**同一规则**。
    /// 连 FlashASR（`feiyin_server`）时开启「LLM输出优化」需要服务端已配置/开启（由 `server_llm_configured` 传入）；
    /// 其它第三方 ASR 模型须本机接口地址 / 密钥 / 模型齐全且通过连接测试；否则不动、返回 `Blocked`。
    /// 关闭不设闸门。
    pub fn apply_shortcut_with_server_llm(
        &mut self,
        action: ShortcutAction,
        server_llm_configured: Option<bool>,
    ) -> ShortcutOutcome {
        match action {
            ShortcutAction::LlmToggle => {
                if self.llm.enabled {
                    self.llm.enabled = false;
                    ShortcutOutcome::Disabled
                } else if self.audio.asr_model == "feiyin_server" {
                    if server_llm_configured == Some(true) {
                        self.llm.enabled = true;
                        ShortcutOutcome::Enabled
                    } else {
                        ShortcutOutcome::Blocked
                    }
                } else if self.llm.connectivity_verified
                    && !self.llm.api_url.trim().is_empty()
                    && !self.llm.api_key.trim().is_empty()
                    && !self.llm.model.trim().is_empty()
                {
                    self.llm.enabled = true;
                    ShortcutOutcome::Enabled
                } else {
                    ShortcutOutcome::Blocked
                }
            }
            ShortcutAction::StripTrailingToggle => {
                self.punctuation.strip_trailing = !self.punctuation.strip_trailing;
                if self.punctuation.strip_trailing {
                    ShortcutOutcome::Enabled
                } else {
                    ShortcutOutcome::Disabled
                }
            }
            ShortcutAction::ChineseScriptToggle => {
                self.audio.chinese_script = match self.audio.chinese_script {
                    ChineseScript::Simplified => ChineseScript::Traditional,
                    ChineseScript::Traditional => ChineseScript::Simplified,
                };
                ShortcutOutcome::Switched(self.audio.chinese_script)
            }
            ShortcutAction::EnhancedDisfluencyToggle => {
                self.punctuation.enhanced_disfluency = !self.punctuation.enhanced_disfluency;
                if self.punctuation.enhanced_disfluency {
                    ShortcutOutcome::Enabled
                } else {
                    ShortcutOutcome::Disabled
                }
            }
        }
    }

    /// 无实时服务端探测结果时的快捷方式入口（等价于 `server_llm_configured = None`）。
    #[allow(dead_code)]
    pub fn apply_shortcut(&mut self, action: ShortcutAction) -> ShortcutOutcome {
        self.apply_shortcut_with_server_llm(action, None)
    }
}

/// [`AppConfig::apply_shortcut`] 的结果（决定提示窗文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutOutcome {
    Enabled,
    Disabled,
    /// 「输出优化」接口未配好 / 未通过连接测试 ⇒ 不打开（与界面开关同规则）。
    Blocked,
    /// 「中文输出」切换后的结果（Gavin「提示切换的结果」）。
    Switched(ChineseScript),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppConfig {
    pub llm: LlmConfig,
    pub hotkey: HotkeyConfig,
    pub audio: AudioConfig,
    pub injection: InjectionConfig,
    pub ui_language: UiLanguage,
    #[serde(default = "default_auto_learn_threshold")]
    pub auto_learn_threshold: u32,
    #[serde(default)]
    pub auto_start: bool, // 开机自动启动
    #[serde(default)]
    pub translation: TranslationConfig,
    #[serde(default)]
    pub punctuation: PunctuationConfig,
    /// SCENE-SENSE-001-CORE (DEC-031-⑤): 场景感知配置。
    /// 纯本地采集（进程名+窗口标题），默认开启；未命中安全降级 Unknown。
    /// send_window_title 控制窗口标题是否上送 LLM（隐私敏感，默认关）。
    /// 字段定义与 src-tauri/src/config.rs 的 SceneConfig 保持一致。
    #[serde(default)]
    pub scene: SceneConfig,
    /// SC-LLM-485 / SC-PUNCT-486 / SC-SCRIPT-489：功能开关快捷方式（旧配置无此表 ⇒ 默认 右Ctrl+1 / 2 / 3）。
    #[serde(default)]
    pub shortcuts: ShortcutsConfig,
}

/// SCENE-SENSE-001-CORE (DEC-031-⑤): 场景感知配置。
/// 纯本地采集（进程名+窗口标题），默认开启；未命中安全降级 Unknown。
/// send_window_title 控制窗口标题是否上送 LLM（隐私敏感，默认关）。
/// 与 src-tauri/src/config.rs 的 SceneConfig 字段保持一致。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SceneConfig {
    /// 场景感知总开关。false 时完全走 Phase 1 现状路径（含 flatten），零行为变化。
    #[serde(default = "default_scene_enabled")]
    pub enabled: bool,
    /// 窗口标题上送 LLM（隐私敏感，默认关）。
    /// true 时 F4 段可含截断标题（上限 50 字符）以提升场景判断。
    #[serde(default)]
    pub send_window_title: bool,
}

fn default_scene_enabled() -> bool {
    true
}

impl Default for SceneConfig {
    fn default() -> Self {
        Self {
            enabled: default_scene_enabled(),
            send_window_title: false,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            llm: LlmConfig::default(),
            hotkey: HotkeyConfig::default(),
            audio: AudioConfig::default(),
            injection: InjectionConfig::default(),
            ui_language: UiLanguage::default(),
            auto_learn_threshold: default_auto_learn_threshold(),
            auto_start: false,
            translation: TranslationConfig::default(),
            punctuation: PunctuationConfig::default(),
            scene: SceneConfig::default(),
            shortcuts: ShortcutsConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        #[cfg(all(target_os = "macos", not(test)))]
        {
            if let Some(dir) = dirs::config_dir().or_else(dirs::data_dir) {
                return dir.join("feiyin-ime").join("config.toml");
            }
        }
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("config.toml")
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.exists() {
            let cfg = AppConfig::default();
            cfg.save()?;
            return Ok(cfg);
        }
        let content = std::fs::read_to_string(&path)?;
        let mut cfg: AppConfig = toml::from_str(&content)?;

        // PROMPT-BASE-207: 基座提示词已改为编译期常量（llm::SYSTEM_BASE_PROMPT），
        // 原 system_prompt / system_prompt_zh / system_prompt_en 三字段连同其迁移逻辑一并移除。
        // 旧 config.toml 里的同名字段被 serde 忽略（未设 deny_unknown_fields），无需清理动作。
        if cfg.auto_learn_threshold == 0 {
            cfg.auto_learn_threshold = default_auto_learn_threshold();
        }

        // FLASH-P3-A：本地档 / qwen_audio_online 等旧值静默迁移为 feiyin_server 并落盘。
        if migrate_legacy_asr_model(&mut cfg) {
            if let Err(e) = cfg.save() {
                log::warn!("FLASH-P3-A: failed to persist migrated config: {}", e);
            }
        }

        // ASR-056: 在线模型串前缀守卫——防止 UI 选 fun-asr 但配置串还是 qwen 的静默串味。
        // 只对直连阿里（fun_asr_realtime）生效；连识别服务不用该串。
        if cfg.audio.asr_model == "fun_asr_realtime" {
            let resolved =
                resolve_online_model_id(&cfg.audio.asr_model, &cfg.audio.asr_online_model);
            if resolved != cfg.audio.asr_online_model {
                log::warn!(
                    "ASR-056: online model id resolved '{}' -> '{}' (asr_model='{}'), persisting",
                    cfg.audio.asr_online_model,
                    resolved,
                    cfg.audio.asr_model
                );
                cfg.audio.asr_online_model = resolved;
                if let Err(e) = cfg.save() {
                    log::warn!("ASR-056: failed to persist resolved online model id: {}", e);
                }
            }
        }

        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        self.save_to(&path)
    }

    /// TRANS-BIDIR-001 / REFACTOR-SHARE-TRANSDIR-001: Update the cached last-used
    /// translation direction. Platform-neutral (DEC-033) — macOS side can call this
    /// directly. Returns true if the value changed (caller may use this to decide
    /// whether to save).
    ///
    /// This does NOT save to disk — saving is the caller's responsibility (platform
    /// runtime concern: Windows uses config_path(), macOS may differ).
    pub fn remember_translation_direction(&mut self, direction: TranslationLanguage) -> bool {
        if self.translation.target_language != direction {
            self.translation.target_language = direction;
            true
        } else {
            false
        }
    }

    /// Save config to an explicit path (useful for tests and tooling).
    pub fn save_to(&self, path: &std::path::Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = toml::to_string_pretty(self)?;
        let mut file = AtomicWriteFile::options().open(path)?;
        file.write_all(content.as_bytes())?;
        file.commit()?;
        Ok(())
    }

    /// Load config from an explicit path (useful for tests and tooling).
    pub fn load_from(path: &std::path::Path) -> Result<Self> {
        if !path.exists() {
            let cfg = AppConfig::default();
            cfg.save_to(path)?;
            return Ok(cfg);
        }
        let content = std::fs::read_to_string(path)?;
        let mut cfg: AppConfig = toml::from_str(&content)?;

        // PROMPT-BASE-207: 基座提示词已改为编译期常量（llm::SYSTEM_BASE_PROMPT），
        // 原 system_prompt / system_prompt_zh / system_prompt_en 三字段连同其迁移逻辑一并移除。
        // 旧 config.toml 里的同名字段被 serde 忽略（未设 deny_unknown_fields），无需清理动作。
        if cfg.auto_learn_threshold == 0 {
            cfg.auto_learn_threshold = default_auto_learn_threshold();
        }

        // FLASH-P3-A：旧档位静默迁移（load_from 同 load）。
        if migrate_legacy_asr_model(&mut cfg) {
            if let Err(e) = cfg.save_to(path) {
                log::warn!("FLASH-P3-A: failed to persist migrated config: {}", e);
            }
        }

        // ASR-056: 在线模型串前缀守卫（load_from 同 load）。
        if cfg.audio.asr_model == "fun_asr_realtime" {
            let resolved =
                resolve_online_model_id(&cfg.audio.asr_model, &cfg.audio.asr_online_model);
            if resolved != cfg.audio.asr_online_model {
                log::warn!(
                    "ASR-056: online model id resolved '{}' -> '{}' (asr_model='{}'), persisting (load_from)",
                    cfg.audio.asr_online_model,
                    resolved,
                    cfg.audio.asr_model
                );
                cfg.audio.asr_online_model = resolved;
                if let Err(e) = cfg.save_to(path) {
                    log::warn!("ASR-056: failed to persist resolved online model id: {}", e);
                }
            }
        }

        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // ============================================================
    // TEST-SYNC-CONFIG-WATCHER-001 测试对齐
    // P1: atomic save 单元测试
    // P2: config file watcher 手动验证占位（待 coder-1 实现）
    // ============================================================

    /// 测试用临时目录，确保不污染用户真实配置
    struct TestEnv {
        temp_dir: PathBuf,
    }

    impl TestEnv {
        fn new() -> Self {
            // FIX-TESTENV-231: 每实例唯一目录。旧实现所有用例共用
            // `voice-ime-test-{pid}`，而 `Drop` 对整个目录 `remove_dir_all` ⇒
            // 并发用例的目录会被另一用例的 Drop 删掉。23/25 用例靠 TEST_MUTEX
            // 串行掩盖多年，无锁用例增至 2 个即必现（TEST-EXEC-229）。
            // 进程内以原子计数器保证唯一（跨进程由 pid 保证）；
            // Drop 只删自己这一份，不再存在共享目录被误删。
            //
            // 🔴 为什么不给那 2 个无锁用例补 TEST_MUTEX：该锁的职责是保护
            // `AppConfig::config_path` 的**全局状态**，而它们走 `save_to(&path)` /
            // `load_from(&path)` 显式路径、不碰全局状态，本就不该被迫取锁。
            // 补锁是抄惯例不是修根因，且会把同一个坑留给下一个照抄的人
            // ——本次已是第二次踩（asr_229 照抄 asr_056 写法，连 bug 一起抄）。
            // 全文判据见 troubleshooting `[TESTENV-SHARED-DIR-RACE-001]`。
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp_dir =
                std::env::temp_dir().join(format!("voice-ime-test-{}-{}", std::process::id(), seq));
            std::fs::create_dir_all(&temp_dir).unwrap();
            Self { temp_dir }
        }

        fn config_path(&self) -> PathBuf {
            self.temp_dir.join("config.toml")
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.temp_dir);
        }
    }

    // 使用 Mutex 保护 AppConfig::config_path 的全局状态
    static TEST_MUTEX: Mutex<()> = Mutex::new(());

    /// ATOMIC-SAVE-001: 保存后文件存在且为有效 TOML
    /// 验证 atomic save 的写入结果可被正确读取
    #[test]
    fn atomic_save_creates_valid_toml_file() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();
        let cfg = AppConfig::default();

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        assert!(
            env.config_path().exists(),
            "config file should exist after save"
        );

        let content = std::fs::read_to_string(env.config_path()).expect("file should be readable");
        let loaded: AppConfig = toml::from_str(&content).expect("content should be valid TOML");

        // Verify default values survived roundtrip
        assert_eq!(loaded.hotkey.vk_code, 0x78);
        assert_eq!(loaded.audio.transcription_language, "zh");
        assert_eq!(loaded.translation, TranslationConfig::default());
    }

    /// ATOMIC-SAVE-002: 保存前后配置值一致性验证
    /// 验证 save → load 往返后配置值不变
    #[test]
    fn save_load_roundtrip_preserves_values() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let mut cfg = AppConfig::default();
        cfg.hotkey.vk_code = 0x70; // F1 instead of F9
        cfg.audio.transcription_language = "en".to_string();
        cfg.llm.api_url = "https://api.example.com/v1".to_string();
        cfg.injection.use_clipboard = false;
        cfg.auto_learn_threshold = 5;
        cfg.translation.enabled = true;
        cfg.translation.vk_code = 0x12; // Alt
        cfg.translation.display_name = "Alt".to_string();
        cfg.translation.target_language = TranslationLanguage::English;

        cfg.save_to(&env.config_path())
            .expect("save should succeed");

        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");

        assert_eq!(loaded.hotkey.vk_code, 0x70, "vk_code should be preserved");
        assert_eq!(
            loaded.audio.transcription_language, "en",
            "language should be preserved"
        );
        assert_eq!(
            loaded.llm.api_url, "https://api.example.com/v1",
            "api_url should be preserved"
        );
        assert_eq!(
            loaded.injection.use_clipboard, false,
            "clipboard mode should be preserved"
        );
        assert_eq!(
            loaded.auto_learn_threshold, 5,
            "threshold should be preserved"
        );
        assert_eq!(
            loaded.translation.enabled, true,
            "translation enabled should be preserved"
        );
        assert_eq!(
            loaded.translation.vk_code, 0x12,
            "translation vk should be preserved"
        );
        assert_eq!(
            loaded.translation.display_name, "Alt",
            "translation display name should be preserved"
        );
        assert_eq!(
            loaded.translation.target_language,
            TranslationLanguage::English,
            "translation target should be preserved"
        );
    }

    #[test]
    fn missing_translation_config_deserializes_to_default() {
        let toml = r#"
ui_language = "Chinese"
auto_learn_threshold = 2
auto_start = false

[llm]
api_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4o-mini"
system_prompt = "prompt"
enabled = true
connectivity_verified = false

[hotkey]
vk_code = 120
modifiers = 0
display_name = "F9"
mode = "Toggle"

[audio]
silence_threshold = 0.01
transcription_language = "zh"
chinese_script = "Simplified"
overlay_opacity = 1.0
input_device = ""
enable_streaming = false

[injection]
use_clipboard = true
clipboard_delay_ms = 150
"#;

        let cfg: AppConfig = toml::from_str(toml).expect("legacy config should deserialize");

        assert_eq!(cfg.translation, TranslationConfig::default());
    }

    /// ATOMIC-SAVE-003: 并发保存不会损坏文件（原子性验证）
    /// 验证快速连续两次 save 不会产生部分写入或空文件
    #[test]
    fn concurrent_saves_do_not_corrupt_file() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let cfg1 = AppConfig::default();
        let mut cfg2 = AppConfig::default();
        cfg2.hotkey.vk_code = 0x79; // Different value

        cfg1.save_to(&env.config_path())
            .expect("first save should succeed");
        cfg2.save_to(&env.config_path())
            .expect("second save should succeed");

        // File should not be empty or partially written
        assert!(env.config_path().exists(), "file should exist");
        let content = std::fs::read_to_string(&env.config_path()).expect("file should be readable");
        assert!(!content.is_empty(), "file should not be empty");

        // Should parse as valid TOML
        let loaded =
            AppConfig::load_from(&env.config_path()).expect("content should be valid TOML");

        // Should have the second config's values (last write wins with atomic save)
        assert_eq!(
            loaded.hotkey.vk_code, 0x79,
            "should have cfg2 values after concurrent saves"
        );
    }

    /// WATCHER-001: 配置文件变更后 watcher 触发 reload
    /// 手动验证占位：需要真实文件 watcher 运行环境
    #[test]
    #[ignore = "requires notify file watcher implementation (TEST-SYNC-CONFIG-WATCHER-001 P2)"]
    fn watcher_reloads_on_external_config_change() {
        // 预期手动验证步骤：
        // 1. 启动 voice-ime.exe -debug
        // 2. 修改 config.toml（如修改 hotkey.vk_code）
        // 3. 观察日志中是否出现 "Config file changed, reloading..."
        // 4. 验证新配置值在 Arc 中生效
        // 5. 验证无 panic 或 crash
        //
        // E2E 验证脚本（PowerShell）：
        //   $configPath = "$env:APPDATA\voice-ime\config.toml"
        //   # 修改 vk_code 为 0x70 (F1)
        //   (Get-Content $configPath) -replace 'vk_code = 0x78', 'vk_code = 0x70' | Set-Content $configPath
        //   # 观察日志
        assert!(
            true,
            "Manual E2E verification required for config file watcher"
        );
    }

    /// UI-I18N-001: TraditionalChinese 序列化/反序列化正确
    #[test]
    fn ui_language_traditional_chinese_serializes_correctly() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();
        let mut cfg = AppConfig::default();
        cfg.ui_language = UiLanguage::TraditionalChinese;

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");

        assert_eq!(loaded.ui_language, UiLanguage::TraditionalChinese);

        // Verify TOML contains the expected string value
        let content = std::fs::read_to_string(env.config_path()).expect("file should be readable");
        assert!(
            content.contains(r#"ui_language = "TraditionalChinese""#),
            "TOML should contain TraditionalChinese variant name, got:\n{}",
            content
        );
    }

    /// WATCHER-002: 频繁修改不会导致重复 reload（debounce 验证）
    #[test]
    #[ignore = "requires notify file watcher with debounce (TEST-SYNC-CONFIG-WATCHER-001 P2)"]
    fn watcher_debounces_rapid_changes() {
        // 预期手动验证步骤：
        // 1. 启动 voice-ime.exe -debug
        // 2. 在 500ms 内快速修改 config.toml 5 次
        // 3. 观察日志：应该只触发 1 次 reload（而非 5 次）
        // 4. 验证 debounce 间隔配置（默认 ~500ms）

        assert!(
            true,
            "Manual E2E verification required for watcher debounce"
        );
    }

    // ============================================================
    // TEST-SYNC-TRANS-001 翻译功能测试同步
    // ============================================================

    /// TRANS-CONFIG-001: TranslationConfig 默认值正确
    #[test]
    fn translation_config_default_values() {
        let cfg = AppConfig::default();
        assert!(
            !cfg.translation.enabled,
            "translation should be disabled by default"
        );
        assert_eq!(
            cfg.translation.vk_code, 0,
            "translation vk_code should be 0 (not set)"
        );
        assert!(cfg.translation.display_name.is_empty());
        assert_eq!(
            cfg.translation.target_language,
            TranslationLanguage::Chinese
        );
    }

    /// TRANS-CONFIG-002: TranslationConfig save/load 往返正确（不破坏现有字段）
    #[test]
    fn translation_config_roundtrip_preserves_values() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let mut cfg = AppConfig::default();
        cfg.translation.enabled = true;
        cfg.translation.vk_code = 0xA2; // Left Ctrl
        cfg.translation.display_name = "Left Ctrl".to_string();
        cfg.translation.target_language = TranslationLanguage::English;

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");

        assert!(loaded.translation.enabled);
        assert_eq!(loaded.translation.vk_code, 0xA2);
        assert_eq!(loaded.translation.display_name, "Left Ctrl");
        assert_eq!(
            loaded.translation.target_language,
            TranslationLanguage::English
        );
    }

    /// TRANS-CONFIG-003: 旧 config.toml（无 translation 字段）加载时使用默认值
    #[test]
    fn translation_config_missing_field_uses_default() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        // 写入一个不含 translation 字段的旧格式 config
        let old_toml = r#"
ui_language = "Chinese"
auto_learn_threshold = 2
auto_start = false

[llm]
api_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4o-mini"
enabled = true
connectivity_verified = false

[hotkey]
vk_code = 120
modifiers = 0
display_name = "F9"
mode = "Toggle"

[audio]
silence_threshold = 0.01
transcription_language = "zh"
overlay_opacity = 1.0

[injection]
use_clipboard = true
clipboard_delay_ms = 150
"#;
        std::fs::write(&env.config_path(), old_toml).unwrap();
        let loaded = AppConfig::load_from(&env.config_path()).expect("should load old config");
        assert!(!loaded.translation.enabled, "default should be disabled");
        assert_eq!(loaded.translation.vk_code, 0);
    }

    // ============================================================
    // TEST-SYNC-PUNCT-001 标点功能测试同步
    // ============================================================

    /// PUNCT-CONFIG-001: PunctuationConfig 默认值为 true
    #[test]
    fn punctuation_config_default_enabled() {
        let cfg = PunctuationConfig::default();
        assert!(
            cfg.enabled,
            "PunctuationConfig should be enabled by default"
        );
    }

    /// PUNCT-CONFIG-002: AppConfig 默认包含 PunctuationConfig
    #[test]
    fn app_config_default_includes_punctuation() {
        let cfg = AppConfig::default();
        assert!(
            cfg.punctuation.enabled,
            "AppConfig default should have punctuation enabled"
        );
    }

    /// PUNCT-CONFIG-003: PunctuationConfig save/load 往返正确
    #[test]
    fn punctuation_config_roundtrip_preserves_values() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let mut cfg = AppConfig::default();
        cfg.punctuation.enabled = false;

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");

        assert!(
            !loaded.punctuation.enabled,
            "disabled punctuation should survive roundtrip"
        );
    }

    /// PUNCT-CONFIG-004: 旧 config.toml（无 punctuation 字段）加载时使用默认值 enabled=true
    #[test]
    fn punctuation_config_missing_field_uses_default_enabled() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let old_toml = r#"
ui_language = "Chinese"
auto_learn_threshold = 2
auto_start = false

[llm]
api_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4o-mini"
enabled = true
connectivity_verified = false

[hotkey]
vk_code = 120
modifiers = 0
display_name = "F9"
mode = "Toggle"

[audio]
silence_threshold = 0.01
transcription_language = "zh"
chinese_script = "Simplified"
overlay_opacity = 1.0
input_device = ""
enable_streaming = false

[injection]
use_clipboard = true
clipboard_delay_ms = 150
"#;
        std::fs::write(&env.config_path(), old_toml).unwrap();
        let loaded = AppConfig::load_from(&env.config_path()).expect("should load old config");
        assert!(
            loaded.punctuation.enabled,
            "missing punctuation field should default to true"
        );
    }

    /// PUNCT-CONFIG-005: PunctuationConfig 显式 enabled=true 可正常序列化
    #[test]
    fn punctuation_config_explicit_true_roundtrip() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let mut cfg = AppConfig::default();
        cfg.punctuation.enabled = true;

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
        assert!(
            loaded.punctuation.enabled,
            "explicit true should survive roundtrip"
        );
    }

    // ============================================================
    // ASR-DUAL-B-001 双模型配置兼容性测试
    // ============================================================

    /// FLASH-P3-A（原 ASR-DEFAULT-LRT-506）：新装（无配置文件）默认 asr_model 为 "feiyin_server"
    #[test]
    fn p3a_asr_model_default_is_feiyin_server_for_new_install() {
        let cfg = AppConfig::default();
        assert_eq!(
            cfg.audio.asr_model, "feiyin_server",
            "new-install default asr_model must be 'feiyin_server'"
        );
    }

    /// FLASH-P3-A：安装包随附的默认配置（安装器复制为用户 config.toml）必须是连识别服务。
    #[test]
    fn shipped_default_config_uses_new_install_model() {
        let cfg: AppConfig = toml::from_str(include_str!("../../assets/default-config.toml"))
            .expect("default-config.toml 须可解析");
        assert_eq!(cfg.audio.asr_model, NEW_INSTALL_ASR_MODEL);
        assert_eq!(NEW_INSTALL_ASR_MODEL, "feiyin_server");
    }

    /// FLASH-P3-A（原 ASR-CONFIG-002）：旧 config.toml（无 asr_model 字段）加载时落 "feiyin_server"
    /// （原回落值 "performance" 是本地档，已删）。
    #[test]
    fn p3a_asr_model_missing_field_uses_feiyin_server() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let env = TestEnv::new();

        let old_toml = r#"
ui_language = "Chinese"
auto_learn_threshold = 2
auto_start = false

[llm]
api_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4o-mini"
system_prompt = "prompt"
enabled = true
connectivity_verified = false

[hotkey]
vk_code = 120
modifiers = 0
display_name = "F9"
mode = "Toggle"

[audio]
silence_threshold = 0.01
transcription_language = "zh"
chinese_script = "Simplified"
overlay_opacity = 1.0
input_device = ""
enable_streaming = false

[injection]
use_clipboard = true
clipboard_delay_ms = 150
"#;
        std::fs::write(&env.config_path(), old_toml).unwrap();
        let loaded = AppConfig::load_from(&env.config_path()).expect("should load old config");
        assert_eq!(
            loaded.audio.asr_model, "feiyin_server",
            "missing asr_model field should default to 'feiyin_server'"
        );
    }

    /// FLASH-P3-A（替换 ASR-HIDE-ACCURACY-001 / ASR-041 两组迁移测试）：本地档与已删在线档的旧值
    /// 加载时静默迁移为 "feiyin_server" 并落盘（再次加载不重复迁移）；本地实时解锁旧字段被忽略不报错。
    #[test]
    fn p3a_legacy_asr_models_migrate_to_feiyin_server() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let env = TestEnv::new();
        for old in [
            "performance",
            "accuracy",
            "local_realtime",
            "qwen_audio_online",
            "qwen3_online",
            "garbage",
        ] {
            let mut cfg = AppConfig::default();
            cfg.audio.asr_model = old.to_string();
            cfg.save_to(&env.config_path())
                .expect("save should succeed");
            // 旧版本写出的本地实时解锁字段（已删）须被 serde 忽略
            let mut text = std::fs::read_to_string(env.config_path()).unwrap();
            text = text.replace("[audio]\n", "[audio]\nasr_local_realtime_unlocked = true\n");
            std::fs::write(env.config_path(), text).unwrap();
            let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
            assert_eq!(loaded.audio.asr_model, "feiyin_server", "{old} 须迁移");
            let on_disk = std::fs::read_to_string(env.config_path()).unwrap();
            assert!(
                on_disk.contains("asr_model = \"feiyin_server\""),
                "{old}：迁移结果须落盘"
            );
        }
    }

    /// FLASH-P3-A：两个合法值原样保留（不受迁移影响）。
    #[test]
    fn p3a_valid_asr_models_unchanged_by_migration() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let env = TestEnv::new();
        for keep in ["feiyin_server", "fun_asr_realtime"] {
            let mut cfg = AppConfig::default();
            cfg.audio.asr_model = keep.to_string();
            cfg.save_to(&env.config_path())
                .expect("save should succeed");
            let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
            assert_eq!(loaded.audio.asr_model, keep);
        }
    }

    // ============================================================
    // TEST-SYNC-QWEN3-001: Qwen3 配置字段 serde 测试
    // ============================================================

    /// QWEN3-CONFIG-001: qwen3 三个字段默认值序列化/反序列化正确
    #[test]
    fn qwen3_fields_default_values_roundtrip() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let cfg = AppConfig::default();
        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");

        assert_eq!(
            loaded.audio.asr_online_api_key, "",
            "asr_online_api_key default should be empty"
        );
    }

    /// QWEN3-CONFIG-002: asr_online_api_key 非空值往返正确
    #[test]
    fn asr_online_api_key_custom_value_roundtrip() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_api_key = "sk-test-key-123456".to_string();

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
        assert_eq!(
            loaded.audio.asr_online_api_key, "sk-test-key-123456",
            "asr_online_api_key custom value should survive roundtrip"
        );
    }

    /// QWEN3-CONFIG-003: 旧 config.toml（无 qwen3 字段）加载时使用默认值
    /// 保证向后兼容：DEC-028 新增字段不破坏现有配置
    #[test]
    fn qwen3_fields_missing_in_old_config_uses_defaults() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let old_toml = r#"
ui_language = "Chinese"
auto_learn_threshold = 2
auto_start = false

[llm]
api_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4o-mini"
system_prompt = "prompt"
enabled = true
connectivity_verified = false

[hotkey]
vk_code = 120
modifiers = 0
display_name = "F9"
mode = "Toggle"

[audio]
silence_threshold = 0.01
transcription_language = "zh"
chinese_script = "Simplified"
overlay_opacity = 1.0
input_device = ""
enable_streaming = false
asr_model = "performance"

[injection]
use_clipboard = true
clipboard_delay_ms = 150
"#;
        std::fs::write(&env.config_path(), old_toml).unwrap();
        let loaded = AppConfig::load_from(&env.config_path()).expect("should load old config");
        assert_eq!(
            loaded.audio.asr_online_api_key, "",
            "missing asr_online_api_key should default to empty"
        );
    }

    /// ASR-041-B: serde alias 实测 —— 含旧字段名 `qwen3_api_key` 的 toml 能正确读入
    /// 这是本单的生死线：没有 alias，Gavin 的 API key 会被静默丢弃
    #[test]
    fn asr_online_api_key_serde_alias_reads_legacy_qwen3_api_key() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();
        // 先用 default 保存完整配置（确保所有必填段都在）
        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_api_key = "sk-legacy-key".to_string();
        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        // 然后把保存的 toml 里的 asr_online_api_key 改回旧字段名 qwen3_api_key
        let toml_content = std::fs::read_to_string(&env.config_path()).expect("read toml");
        let patched = toml_content.replace("asr_online_api_key", "qwen3_api_key");
        std::fs::write(&env.config_path(), patched).expect("write patched toml");
        // 加载 —— alias 应该把旧字段名 qwen3_api_key 读入 asr_online_api_key
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
        assert_eq!(
            loaded.audio.asr_online_api_key, "sk-legacy-key",
            "serde alias must read legacy 'qwen3_api_key' field into 'asr_online_api_key'"
        );
    }

    /// ASR-041-B: 含旧字段 qwen3_asr_url / qwen3_asr_model 的 toml 仍能正常解析
    /// 任务书验收项6：这条必须实测，不能推断。
    /// 这两个字段已从结构体删除，serde 默认忽略未知字段（未设 deny_unknown_fields）。
    /// Gavin 的 config.toml 实打实有这两行，必须确认不会解析失败。
    #[test]
    fn legacy_qwen3_asr_fields_ignored_without_error() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();
        // 用 default 保存完整配置
        let cfg = AppConfig::default();
        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        // 在 toml 里追加旧字段（模拟 Gavin 的存量 config）
        let toml_content = std::fs::read_to_string(&env.config_path()).expect("read toml");
        let patched = format!(
            "{}qwen3_asr_url = \"wss://dashscope.aliyuncs.com/api-ws/v1/realtime\"\nqwen3_asr_model = \"qwen3-asr-flash-realtime\"\n",
            toml_content
        );
        std::fs::write(&env.config_path(), patched).expect("write patched toml");
        // 加载 —— 旧字段应被忽略，不报错，其余字段正确读入
        let loaded =
            AppConfig::load_from(&env.config_path()).expect("load with legacy fields must succeed");
        // 确认关键字段未受影响
        assert_eq!(
            loaded.audio.asr_model, cfg.audio.asr_model,
            "asr_model must not be affected by legacy qwen3_asr_* fields"
        );
        assert_eq!(
            loaded.audio.asr_online_api_key, cfg.audio.asr_online_api_key,
            "asr_online_api_key must not be affected by legacy qwen3_asr_* fields"
        );
    }

    /// ASR-041-B-补: `asr_online_url` 的 serde alias —— 含旧字段名 `qwen_asr_url` 的 toml
    /// 必须把 URL 读入 `asr_online_url`（否则 038-A 时代配置在设置界面保存后静默丢失）。
    /// 对照已验证的 `asr_online_api_key` alias（QWEN3-CONFIG-004 同族）补齐 url 侧。
    #[test]
    fn asr_online_url_serde_alias_reads_legacy_qwen_asr_url() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();
        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_url =
            "wss://llm-kudx4dj2bfqn4gr2.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference"
                .to_string();
        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        // 把保存的 toml 里的 asr_online_url 改回旧字段名 qwen_asr_url
        let toml_content = std::fs::read_to_string(&env.config_path()).expect("read toml");
        let patched = toml_content.replace("asr_online_url", "qwen_asr_url");
        std::fs::write(&env.config_path(), patched).expect("write patched toml");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
        assert_eq!(
            loaded.audio.asr_online_url,
            "wss://llm-kudx4dj2bfqn4gr2.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference",
            "serde alias must read legacy 'qwen_asr_url' field into 'asr_online_url'"
        );
    }

    /// ASR-041-B-补: `asr_online_model` 的 serde alias —— 含旧字段名 `qwen_asr_model` 的 toml
    /// 必须把模型名读入 `asr_online_model`（与 url alias 同族，一并对齐防漂移）。
    #[test]
    fn asr_online_model_serde_alias_reads_legacy_qwen_asr_model() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();
        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_model = "qwen-audio-3.0-asr-flash-streaming".to_string();
        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        // 把保存的 toml 里的 asr_online_model 改回旧字段名 qwen_asr_model
        let toml_content = std::fs::read_to_string(&env.config_path()).expect("read toml");
        let patched = toml_content.replace("asr_online_model", "qwen_asr_model");
        std::fs::write(&env.config_path(), patched).expect("write patched toml");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
        assert_eq!(
            loaded.audio.asr_online_model, "qwen-audio-3.0-asr-flash-streaming",
            "serde alias must read legacy 'qwen_asr_model' field into 'asr_online_model'"
        );
    }

    /// ASR-041-补: load() 路径的 qwen3_online → qwen_audio_online 迁移。
    /// load_from() 已由 `asr_model_qwen3_online_migrates_to_qwen_audio_online` 覆盖，
    /// 但 load() 是独立实现（自身读文件 + 迁移 + save 落盘），必须独立测，防两处漂移。
    /// 注意：load() 用 config_path()（current_exe 同级 config.toml），测试进程的
    /// current_exe 是 target/debug/deps/ 下的测试二进制，写这里不污染用户配置；
    /// 用 TEST_MUTEX 串行化防并行冲突。
    #[test]
    fn p3a_legacy_asr_model_migrates_via_load_path() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let path = crate::config::AppConfig::config_path();
        let existed = path.exists();
        // 写一份旧档位（本地实时）的 toml
        let mut cfg = AppConfig::default();
        cfg.audio.asr_model = "local_realtime".to_string();
        cfg.save_to(&path).expect("save should succeed");
        let loaded = AppConfig::load().expect("load should succeed");
        // 迁移生效
        assert_eq!(
            loaded.audio.asr_model, "feiyin_server",
            "load() path must migrate legacy 'local_realtime' to 'feiyin_server'"
        );
        // 落盘后再次 load 应保持 feiyin_server（迁移幂等）
        let reloaded = AppConfig::load().expect("reload should succeed");
        assert_eq!(
            reloaded.audio.asr_model, "feiyin_server",
            "load() migration must be idempotent on disk"
        );
        // 清理：恢复现场（删除或还原为默认配置）
        if existed {
            let _ = AppConfig::default().save_to(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }

    // ============================================================
    // ASR-038-B: QwenAudioOnline Inference API 配置（独立于 Qwen3Online Realtime）
    // 三条端点缺陷的回归防护：
    //   ① default_asr_online_url 必须含 WorkspaceId（非 dashscope.aliyuncs.com）
    //   ② default_asr_online_url 路径必须为 /api-ws/v1/inference（非 /realtime）
    //   ③ asr_online_model 默认值为 qwen-audio-3.0-asr-flash-streaming
    // ============================================================

    /// ASR-038-B-001: default_asr_online_url 必须是 Inference API 端点（含 WorkspaceId + /inference 路径）
    #[test]
    fn asr_online_url_default_is_inference_endpoint_with_workspace_id() {
        let cfg = AppConfig::default();
        let url = &cfg.audio.asr_online_url;
        // 缺陷③回归防护：主机名不得为 dashscope.aliyuncs.com（那是 Realtime API 的主机）
        assert!(
            !url.contains("dashscope.aliyuncs.com"),
            "asr_online_url default must not use dashscope.aliyuncs.com (Realtime API host), got: {}",
            url
        );
        // 必须含 WorkspaceId 子域（035 研究文档 A6：{WorkspaceId}.cn-beijing.maas.aliyuncs.com）
        assert!(
            url.contains("llm-kudx4dj2bfqn4gr2.cn-beijing.maas.aliyuncs.com"),
            "asr_online_url default must contain WorkspaceId subdomain, got: {}",
            url
        );
        // 路径必须是 /api-ws/v1/inference（不是 /realtime）
        assert!(
            url.ends_with("/api-ws/v1/inference"),
            "asr_online_url default must end with /api-ws/v1/inference, got: {}",
            url
        );
    }

    /// ASR-038-B-002 → FLASH-P3-A：qwen_audio_online 族删除后，默认在线模型串为 fun-asr-realtime。
    #[test]
    fn asr_online_model_default_is_streaming_model() {
        let cfg = AppConfig::default();
        assert_eq!(
            cfg.audio.asr_online_model, "fun-asr-realtime",
            "asr_online_model default must be fun-asr-realtime"
        );
    }

    /// ASR-038-B-003: asr_online_url 自定义值往返正确
    #[test]
    fn asr_online_url_custom_value_roundtrip() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_url =
            "wss://my-workspace.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference".to_string();

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
        assert_eq!(
            loaded.audio.asr_online_url,
            "wss://my-workspace.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference",
            "asr_online_url custom value should survive roundtrip"
        );
    }

    /// ASR-038-B-004: asr_online_model 自定义值往返正确
    #[test]
    fn asr_online_model_custom_value_roundtrip() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let env = TestEnv::new();

        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_model = "qwen-audio-3.0-asr-demo".to_string();

        cfg.save_to(&env.config_path())
            .expect("save should succeed");
        let loaded = AppConfig::load_from(&env.config_path()).expect("load should succeed");
        assert_eq!(
            loaded.audio.asr_online_model, "qwen-audio-3.0-asr-demo",
            "asr_online_model custom value should survive roundtrip"
        );
    }

    // ============================================================
    // TEST-SYNC-ITN-TRANS-001: AppConfig::remember_translation_direction
    // 搬迁自 main.rs（REFACTOR-SHARE-TRANSDIR-001）
    // ============================================================

    /// 方向未变时返回 false（调用方据此跳过 save）
    #[test]
    fn remember_direction_returns_false_when_unchanged() {
        let mut cfg = AppConfig::default();
        cfg.translation.target_language = TranslationLanguage::English;
        assert!(
            !cfg.remember_translation_direction(TranslationLanguage::English),
            "same direction should return false"
        );
        assert_eq!(
            cfg.translation.target_language,
            TranslationLanguage::English
        );
    }

    /// 方向变化时更新字段并返回 true
    #[test]
    fn remember_direction_updates_and_returns_true_when_changed() {
        let mut cfg = AppConfig::default();
        cfg.translation.target_language = TranslationLanguage::English;
        assert!(
            cfg.remember_translation_direction(TranslationLanguage::Chinese),
            "changed direction should return true"
        );
        assert_eq!(
            cfg.translation.target_language,
            TranslationLanguage::Chinese
        );
    }

    /// ASR-038-B-008: MAX_RECORD_SECONDS 是录音/轮询硬上限的唯一权威来源，
    /// 039 的 translate poll 硬上限 = MAX_RECORD_SECONDS + 5 依赖此值不被随意改动。
    /// FIX-REMOVE-HARDSPLIT-370（Gavin 2026-09-22）：180 → 300（5 分钟，与 KV 已解耦）。
    #[test]
    fn max_record_seconds_is_300() {
        assert_eq!(
            MAX_RECORD_SECONDS, 300,
            "MAX_RECORD_SECONDS must stay 300s (translate poll hard cap derives from it)"
        );
    }

    // ============================================================
    // ASR-056: 在线模型串前缀守卫纯函数测试
    // 防止 UI 选 fun-asr 但配置串还是 qwen 的静默串味（主控 2026-08-18 裁决）
    // ============================================================

    /// FLASH-P3-A：只剩 fun_asr_realtime 一族；其他值（含已删的 qwen_audio_online / 本地档）同样回落 fun-asr 默认。
    #[test]
    fn asr_056_family_default_is_fun_asr_for_all() {
        for m in [
            "fun_asr_realtime",
            "feiyin_server",
            "qwen_audio_online",
            "performance",
            "unknown",
        ] {
            assert_eq!(
                default_online_model_for_family(m),
                "fun-asr-realtime",
                "{m}"
            );
        }
    }

    #[test]
    fn asr_056_resolve_prefix_match_uses_configured() {
        // 族匹配 → 照用配置串
        assert_eq!(
            resolve_online_model_id("fun_asr_realtime", "fun-asr-realtime"),
            "fun-asr-realtime"
        );
    }

    #[test]
    fn asr_056_resolve_prefix_match_allows_snapshot_version() {
        // 快照版/自定义版覆盖族默认（前缀匹配即可）
        assert_eq!(
            resolve_online_model_id("fun_asr_realtime", "fun-asr-realtime-2025-11-07"),
            "fun-asr-realtime-2025-11-07"
        );
    }

    #[test]
    fn asr_056_resolve_prefix_mismatch_known_family_falls_back() {
        // 选 fun-asr 但配置串还是 qwen 的（qwen_audio_online 迁移遗留）→ 回落到 fun-asr 默认
        assert_eq!(
            resolve_online_model_id("fun_asr_realtime", "qwen-audio-3.0-asr-flash-streaming"),
            "fun-asr-realtime"
        );
    }

    #[test]
    fn asr_056_resolve_empty_configured_falls_back_to_family_default() {
        assert_eq!(
            resolve_online_model_id("fun_asr_realtime", "   "),
            "fun-asr-realtime"
        );
    }

    #[test]
    fn asr_056_resolve_unknown_prefix_uses_as_is() {
        // 自建/代理场景：照用并记日志（这里只验证返回值，日志在运行时观察）
        assert_eq!(
            resolve_online_model_id("qwen_audio_online", "my-custom-model"),
            "my-custom-model"
        );
        assert_eq!(
            resolve_online_model_id("fun_asr_realtime", "proxy-asr-v1"),
            "proxy-asr-v1"
        );
    }

    #[test]
    fn asr_056_resolve_case_insensitive_prefix() {
        // 前缀比较小写化
        assert_eq!(
            resolve_online_model_id("fun_asr_realtime", "Fun-ASR-Realtime"),
            "Fun-ASR-Realtime"
        );
    }

    #[test]
    fn asr_056_model_family_prefix_extracts_correctly() {
        assert_eq!(
            model_family_prefix("qwen-audio-3.0-asr-flash-streaming"),
            "qwen-audio"
        );
        assert_eq!(model_family_prefix("fun-asr-realtime"), "fun-asr");
        assert_eq!(
            model_family_prefix("fun-asr-realtime-2025-11-07"),
            "fun-asr"
        );
        assert_eq!(model_family_prefix("my-custom-model"), "my-custom");
        assert_eq!(model_family_prefix("nodash"), "nodash");
        // TEST-SYNC-056: 实例表 ≥6（补两段/单段/大小写边界）
        assert_eq!(model_family_prefix("single-dash"), "single-dash");
        assert_eq!(model_family_prefix("Fun-ASR-Realtime"), "fun-asr");
        assert_eq!(model_family_prefix("Qwen-Audio-3.0-asr"), "qwen-audio");
    }

    /// TEST-SYNC-056 ①: v2 回归护栏——断言 prefix 严格短于入参（不等于入参本身）。
    ///
    /// 🔴 splitn 是最多分 N 段不是取前 N 段，2026-08-18 在此翻车一次：
    /// `splitn(2, "-")` 会把余下全部留在第二段，拼回等于原串，
    /// 于是与 known_prefixes 永远比不上、守卫静默失效。
    /// 谁再写成 splitn 拼回原串，这个 `assert_ne!` 立刻红。
    #[test]
    fn asr_056_model_family_prefix_v2_splitn_regression_guard() {
        for input in [
            "qwen-audio-3.0-asr-flash-streaming",
            "fun-asr-realtime-2025-11-07",
            "my-custom-model-extra",
        ] {
            let prefix = model_family_prefix(input);
            assert_ne!(
                prefix, input,
                "prefix 必须不等于入参：splitn(2) 拼回等于原串是守卫静默失效的元凶"
            );
            assert!(
                prefix.len() < input.len(),
                "prefix 必须严格短于入参：splitn(2) 会把余下全部留在第二段"
            );
        }
    }

    /// ASR-056: load() 路径前缀守卫集成——选 fun_asr_realtime 但配置串是 qwen 的应回落
    #[test]
    fn asr_056_load_resolves_mismatched_online_model_id() {
        let _guard = TEST_MUTEX.lock().unwrap();
        let path = crate::config::AppConfig::config_path();
        let existed = path.exists();
        let mut cfg = AppConfig::default();
        cfg.audio.asr_model = "fun_asr_realtime".to_string();
        // 故意写一个 qwen 的串——模拟用户从 0.8.0 升上来、UI 选了 fun-asr 但配置串没改
        cfg.audio.asr_online_model = "qwen-audio-3.0-asr-flash-streaming".to_string();
        cfg.save_to(&path).expect("save should succeed");
        let loaded = AppConfig::load().expect("load should succeed");
        // 守卫应回落到 fun-asr-realtime
        assert_eq!(
            loaded.audio.asr_online_model, "fun-asr-realtime",
            "ASR-056: load() must resolve mismatched online model id to family default"
        );
        // 落盘后再次 load 应保持 fun-asr-realtime（幂等）
        let reloaded = AppConfig::load().expect("reload should succeed");
        assert_eq!(
            reloaded.audio.asr_online_model, "fun-asr-realtime",
            "ASR-056: resolved model id must persist on disk"
        );
        // 清理
        if existed {
            let _ = AppConfig::default().save_to(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }

    /// TEST-SYNC-056 ④ / ASR-SEG-229: 隐藏字段 asr_online_max_sentence_silence 默认 2000ms
    /// （DEC-031 不进 UI；ASR-SEG-229 由 800 提到 2000，从源头减少服务端 VAD 碎句，
    ///  A/B 时改 config.toml 即可独立验证）。
    #[test]
    fn asr_056_config_hidden_field_default_silence_2000() {
        let cfg = AppConfig::default();
        assert_eq!(
            cfg.audio.asr_online_max_sentence_silence, 2000,
            "hidden field default must be 2000ms (main config side, ASR-SEG-229)"
        );
    }

    /// TEST-SYNC-056 ④: 隐藏字段 save→load 往返不丢（038-A 同款防镜像丢字段）。
    /// 用 TestEnv 临时目录，不碰真实 config.toml。
    #[test]
    fn asr_056_config_hidden_field_roundtrip_persists() {
        let env = TestEnv::new();
        let path = env.config_path();
        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_max_sentence_silence = 500;
        cfg.save_to(&path).unwrap();
        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(
            loaded.audio.asr_online_max_sentence_silence, 500,
            "hidden field must survive save→load roundtrip"
        );
    }

    /// TEST-SYNC-229 G2: 轴二隐藏字段 asr_online_semantic_punctuation_enabled
    /// 主配置侧 save→load 往返不丢。镜像侧 coder-1 已写同款 roundtrip，主配置侧此前是缺口
    /// （038-A 同款：字段漏改/漏序列化会静默丢用户写入的 A/B 值）。
    /// 用 true（默认 false 之外的值）才能与「写死默认」区分开。
    #[test]
    fn asr_229_config_hidden_field_semantic_punctuation_roundtrip_persists() {
        let env = TestEnv::new();
        let path = env.config_path();
        let mut cfg = AppConfig::default();
        cfg.audio.asr_online_semantic_punctuation_enabled = true;
        cfg.save_to(&path).unwrap();
        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(
            loaded.audio.asr_online_semantic_punctuation_enabled, true,
            "hidden field must survive save→load roundtrip (main config side, ASR-SEG-229 axis 2)"
        );
    }
}

/// SC-LLM-485 / SC-PUNCT-486：功能开关快捷方式的配置规则。
#[cfg(test)]
mod sc485_tests {
    use super::*;

    const RCTRL_1: ShortcutBinding = ShortcutBinding::new(VK_RCONTROL, 0x31);
    const RCTRL_2: ShortcutBinding = ShortcutBinding::new(VK_RCONTROL, 0x32);
    const RCTRL_3: ShortcutBinding = ShortcutBinding::new(VK_RCONTROL, 0x33);
    const RCTRL_4: ShortcutBinding = ShortcutBinding::new(VK_RCONTROL, 0x34);

    fn ready_llm(cfg: &mut AppConfig) {
        cfg.llm.api_url = "https://api.example.com/v1".into();
        cfg.llm.api_key = "sk-test".into();
        cfg.llm.model = "m".into();
        cfg.llm.connectivity_verified = true;
    }

    #[test]
    fn defaults_are_right_ctrl_1_2_3() {
        let s = ShortcutsConfig::default();
        assert_eq!(s.llm_toggle, RCTRL_1);
        assert_eq!(s.strip_trailing_toggle, RCTRL_2);
        assert_eq!(s.chinese_script_toggle, RCTRL_3);
        assert_eq!(s.enhanced_disfluency_toggle, RCTRL_4);
        // binding() 与字段一一对应，ALL 覆盖全部动作
        for action in ShortcutAction::ALL {
            assert!(s.binding(action).is_valid(), "{action:?}");
        }
        assert_eq!(s.binding(ShortcutAction::ChineseScriptToggle), RCTRL_3);
        assert_eq!(s.binding(ShortcutAction::EnhancedDisfluencyToggle), RCTRL_4);
    }

    #[test]
    fn first_096_config_without_script_shortcut_gets_default() {
        // 0.9.6 首包写出的 [shortcuts] 只有两项 —— 读入后第三项补默认 右Ctrl+3，前两项保持用户值。
        let mut cfg = AppConfig::default();
        cfg.shortcuts.llm_toggle = ShortcutBinding::new(VK_LMENU, 0x41);
        let text = toml::to_string_pretty(&cfg).unwrap();
        let start = text
            .find("[shortcuts.chinese_script_toggle]")
            .expect("serialized");
        let rest = &text[start..];
        let end = rest[1..].find("\n[").map(|i| i + 2).unwrap_or(rest.len());
        let stripped = format!("{}{}", &text[..start], &rest[end..]);
        assert!(!stripped.contains("chinese_script_toggle"));
        let loaded: AppConfig = toml::from_str(&stripped).expect("0.9.6 config must parse");
        assert_eq!(
            loaded.shortcuts.llm_toggle,
            ShortcutBinding::new(VK_LMENU, 0x41)
        );
        assert_eq!(loaded.shortcuts.strip_trailing_toggle, RCTRL_2);
        assert_eq!(loaded.shortcuts.chinese_script_toggle, RCTRL_3);
        assert_eq!(loaded.shortcuts.enhanced_disfluency_toggle, RCTRL_4);
    }

    #[test]
    fn old_config_without_shortcuts_table_gets_defaults() {
        // 升级用户的 config.toml 没有 [shortcuts] 段 —— 必须能读、且拿到默认值。
        let mut cfg = AppConfig::default();
        cfg.shortcuts.llm_toggle = ShortcutBinding::new(VK_LMENU, 0x41);
        let text = toml::to_string_pretty(&cfg).unwrap();
        let start = text.find("[shortcuts").expect("shortcuts serialized");
        let rest = &text[start..];
        // 去掉 [shortcuts] 及其子表（直到下一个非 shortcuts 表头）
        let end = rest
            .match_indices("\n[")
            .map(|(i, _)| i + 1)
            .find(|&i| !rest[i..].starts_with("[shortcuts"))
            .unwrap_or(rest.len());
        let stripped = format!("{}{}", &text[..start], &rest[end..]);
        assert!(!stripped.contains("shortcuts"));
        let loaded: AppConfig = toml::from_str(&stripped).expect("old config must parse");
        assert_eq!(loaded.shortcuts, ShortcutsConfig::default());
    }

    #[test]
    fn shortcuts_roundtrip() {
        let mut cfg = AppConfig::default();
        cfg.shortcuts.strip_trailing_toggle = ShortcutBinding::new(VK_RMENU, 0x39);
        let loaded: AppConfig = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(loaded.shortcuts, cfg.shortcuts);
    }

    #[test]
    fn validity_requires_sided_ctrl_alt_or_command_plus_alnum() {
        assert!(RCTRL_1.is_valid());
        assert!(ShortcutBinding::new(VK_LMENU, 0x5A).is_valid());
        assert!(ShortcutBinding::new(VK_LWIN, 0x31).is_valid());
        assert!(ShortcutBinding::new(VK_RWIN, 0x41).is_valid());
        assert!(!ShortcutBinding::new(0, 0).is_valid());
        assert!(!ShortcutBinding::new(0x11, 0x31).is_valid()); // 不分左右的 Ctrl
        assert!(!ShortcutBinding::new(0xA0, 0x31).is_valid()); // Shift
        assert!(!ShortcutBinding::new(VK_RCONTROL, 0x70).is_valid()); // F1
    }

    #[test]
    fn conflict_rules() {
        let mut hk = HotkeyConfig::default();
        let mut tr = TranslationConfig::default();
        hk.vk_code = 0x78;
        hk.modifiers = 0;
        assert_eq!(RCTRL_1.conflict_with(&hk, &tr), None);
        // 功能键本身是录音热键
        hk.vk_code = VK_RCONTROL;
        assert_eq!(
            RCTRL_1.conflict_with(&hk, &tr),
            Some(ShortcutConflict::RecordingKey)
        );
        // 另一侧的 Ctrl 是录音热键 ⇒ 不冲突
        hk.vk_code = VK_LCONTROL;
        assert_eq!(RCTRL_1.conflict_with(&hk, &tr), None);
        // Command 单键是录音热键 ⇒ 只冲突同侧 Command
        hk.vk_code = VK_RWIN;
        assert_eq!(
            ShortcutBinding::new(VK_RWIN, 0x31).conflict_with(&hk, &tr),
            Some(ShortcutConflict::RecordingKey)
        );
        assert_eq!(
            ShortcutBinding::new(VK_LWIN, 0x31).conflict_with(&hk, &tr),
            None
        );
        // 已启用的翻译热键
        hk.vk_code = 0x78;
        tr.enabled = true;
        tr.vk_code = VK_RCONTROL;
        assert_eq!(
            RCTRL_1.conflict_with(&hk, &tr),
            Some(ShortcutConflict::TranslationKey)
        );
        tr.enabled = false;
        assert_eq!(RCTRL_1.conflict_with(&hk, &tr), None);
        // 组合与录音热键 Ctrl+1 相同；Ctrl+Shift+1 不同
        hk.vk_code = 0x31;
        hk.modifiers = 0x0002;
        assert_eq!(
            RCTRL_1.conflict_with(&hk, &tr),
            Some(ShortcutConflict::SameAsRecording)
        );
        hk.modifiers = 0x0006;
        assert_eq!(RCTRL_1.conflict_with(&hk, &tr), None);
        // Alt 组合对 Alt 标志
        hk.modifiers = 0x0001;
        assert_eq!(
            ShortcutBinding::new(VK_LMENU, 0x31).conflict_with(&hk, &tr),
            Some(ShortcutConflict::SameAsRecording)
        );
        // Command 组合对 0x0008 标志（不误判为 Ctrl）
        hk.modifiers = 0x0008;
        assert_eq!(
            ShortcutBinding::new(VK_LWIN, 0x31).conflict_with(&hk, &tr),
            Some(ShortcutConflict::SameAsRecording)
        );
        assert_eq!(RCTRL_1.conflict_with(&hk, &tr), None);
    }

    #[test]
    fn active_shortcuts_drops_conflicting_unset_and_duplicate() {
        let mut cfg = AppConfig::default();
        cfg.hotkey.vk_code = 0x78;
        cfg.hotkey.modifiers = 0;
        assert_eq!(
            cfg.active_shortcuts(),
            vec![
                (ShortcutAction::LlmToggle, RCTRL_1),
                (ShortcutAction::StripTrailingToggle, RCTRL_2),
                (ShortcutAction::ChineseScriptToggle, RCTRL_3),
                (ShortcutAction::EnhancedDisfluencyToggle, RCTRL_4)
            ]
        );
        // 重复 ⇒ 只留「输出优化」
        cfg.shortcuts.strip_trailing_toggle = RCTRL_1;
        assert_eq!(
            cfg.active_shortcuts(),
            vec![
                (ShortcutAction::LlmToggle, RCTRL_1),
                (ShortcutAction::ChineseScriptToggle, RCTRL_3),
                (ShortcutAction::EnhancedDisfluencyToggle, RCTRL_4)
            ]
        );
        // 录音热键 = 右Ctrl ⇒ 全部失效
        cfg.shortcuts.strip_trailing_toggle = RCTRL_2;
        cfg.hotkey.vk_code = VK_RCONTROL;
        assert!(cfg.active_shortcuts().is_empty());
        // 未设置
        cfg.hotkey.vk_code = 0x78;
        cfg.shortcuts.llm_toggle = ShortcutBinding::new(0, 0);
        assert_eq!(
            cfg.active_shortcuts(),
            vec![
                (ShortcutAction::StripTrailingToggle, RCTRL_2),
                (ShortcutAction::ChineseScriptToggle, RCTRL_3),
                (ShortcutAction::EnhancedDisfluencyToggle, RCTRL_4)
            ]
        );
    }

    #[test]
    fn duplicate_priority_follows_all_order() {
        // 相同 ⇒ 只有排最前的生效；前一个失效（冲突 / 未设置）时让给下一个
        let mut cfg = AppConfig::default();
        cfg.hotkey.vk_code = 0x78;
        cfg.hotkey.modifiers = 0;
        cfg.shortcuts.strip_trailing_toggle = RCTRL_3;
        assert_eq!(
            cfg.active_shortcuts(),
            vec![
                (ShortcutAction::LlmToggle, RCTRL_1),
                (ShortcutAction::StripTrailingToggle, RCTRL_3),
                (ShortcutAction::EnhancedDisfluencyToggle, RCTRL_4)
            ]
        );
        cfg.shortcuts.strip_trailing_toggle = ShortcutBinding::new(0, 0);
        assert_eq!(
            cfg.active_shortcuts(),
            vec![
                (ShortcutAction::LlmToggle, RCTRL_1),
                (ShortcutAction::ChineseScriptToggle, RCTRL_3),
                (ShortcutAction::EnhancedDisfluencyToggle, RCTRL_4)
            ]
        );
    }

    #[test]
    fn chinese_script_toggles_between_simplified_and_traditional() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.audio.chinese_script, ChineseScript::Simplified);
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::ChineseScriptToggle),
            ShortcutOutcome::Switched(ChineseScript::Traditional)
        );
        assert_eq!(cfg.audio.chinese_script, ChineseScript::Traditional);
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::ChineseScriptToggle),
            ShortcutOutcome::Switched(ChineseScript::Simplified)
        );
        assert_eq!(cfg.audio.chinese_script, ChineseScript::Simplified);
        // 只动中文输出一项
        let before = cfg.clone();
        cfg.apply_shortcut(ShortcutAction::ChineseScriptToggle);
        cfg.audio.chinese_script = before.audio.chinese_script;
        assert_eq!(cfg, before);
    }

    #[test]
    fn llm_toggle_uses_same_gate_as_settings_switch() {
        let mut cfg = AppConfig::default();
        // FLASH-P3-C：本机闸门只在直连阿里时生效（连 flashasr 见下一条）。
        cfg.audio.asr_model = "fun_asr_realtime".into();
        cfg.llm.enabled = false;
        cfg.llm.connectivity_verified = false;
        // 未通过连接测试 ⇒ 打不开，配置不动
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::LlmToggle),
            ShortcutOutcome::Blocked
        );
        assert!(!cfg.llm.enabled);
        ready_llm(&mut cfg);
        cfg.llm.model = "  ".into();
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::LlmToggle),
            ShortcutOutcome::Blocked
        );
        ready_llm(&mut cfg);
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::LlmToggle),
            ShortcutOutcome::Enabled
        );
        assert!(cfg.llm.enabled);
        // 关闭不设闸门
        cfg.llm.connectivity_verified = false;
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::LlmToggle),
            ShortcutOutcome::Disabled
        );
        assert!(!cfg.llm.enabled);
    }

    /// 连 FlashASR 时开启输出优化须确认后端 `llm_configured == true`；关闭不受限。
    #[test]
    fn llm_toggle_requires_server_llm_when_connected_to_flashasr() {
        let mut cfg = AppConfig::default();
        cfg.audio.asr_model = "feiyin_server".into();
        cfg.llm.enabled = false;
        cfg.llm.connectivity_verified = false;
        cfg.llm.api_key = String::new();
        assert_eq!(
            cfg.apply_shortcut_with_server_llm(ShortcutAction::LlmToggle, Some(false)),
            ShortcutOutcome::Blocked
        );
        assert!(!cfg.llm.enabled);
        assert_eq!(
            cfg.apply_shortcut_with_server_llm(ShortcutAction::LlmToggle, None),
            ShortcutOutcome::Blocked
        );
        assert!(!cfg.llm.enabled);
        assert_eq!(
            cfg.apply_shortcut_with_server_llm(ShortcutAction::LlmToggle, Some(true)),
            ShortcutOutcome::Enabled
        );
        assert!(cfg.llm.enabled);
        assert_eq!(
            cfg.apply_shortcut_with_server_llm(ShortcutAction::LlmToggle, Some(false)),
            ShortcutOutcome::Disabled
        );
        assert!(!cfg.llm.enabled);
    }

    #[test]
    fn enhanced_disfluency_toggles_freely() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.punctuation.enhanced_disfluency);
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::EnhancedDisfluencyToggle),
            ShortcutOutcome::Enabled
        );
        assert!(cfg.punctuation.enhanced_disfluency);
        assert_eq!(
            cfg.apply_shortcut(ShortcutAction::EnhancedDisfluencyToggle),
            ShortcutOutcome::Disabled
        );
        assert!(!cfg.punctuation.enhanced_disfluency);
    }

    #[test]
    fn strip_trailing_toggles_freely() {
        let mut cfg = AppConfig::default();
        let before = cfg.punctuation.strip_trailing;
        let first = cfg.apply_shortcut(ShortcutAction::StripTrailingToggle);
        assert_eq!(cfg.punctuation.strip_trailing, !before);
        assert_eq!(
            first,
            if before {
                ShortcutOutcome::Disabled
            } else {
                ShortcutOutcome::Enabled
            }
        );
        cfg.apply_shortcut(ShortcutAction::StripTrailingToggle);
        assert_eq!(cfg.punctuation.strip_trailing, before);
    }

    #[test]
    fn settings_ui_mirror_uses_same_defaults() {
        // src-tauri 是独立 crate、整份保存配置：默认值不一致会让「界面显示」与「实际生效」分叉。
        let ui = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src-tauri/src/config.rs"
        ));
        let line = |name: &str, b: ShortcutBinding| {
            // `{:#04X}` ⇒ `0xA3`（Rust 的 # 前缀恒为小写 0x）
            format!(
                "pub const {name}: (u32, u32) = ({:#04X}, {:#04X});",
                b.modifier, b.key
            )
        };
        let defaults = ShortcutsConfig::default();
        for expected in [
            line("DEFAULT_LLM_TOGGLE_SHORTCUT", defaults.llm_toggle),
            line(
                "DEFAULT_STRIP_TRAILING_SHORTCUT",
                defaults.strip_trailing_toggle,
            ),
            line(
                "DEFAULT_CHINESE_SCRIPT_SHORTCUT",
                defaults.chinese_script_toggle,
            ),
            line(
                "DEFAULT_ENHANCED_DISFLUENCY_SHORTCUT",
                defaults.enhanced_disfluency_toggle,
            ),
        ] {
            assert!(
                ui.contains(&expected),
                "settings UI default drifted: {expected}"
            );
        }
        assert!(ui.contains("pub shortcuts: ShortcutsConfig"));
    }
}
