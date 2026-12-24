use anyhow::Result;
use atomic_write_file::AtomicWriteFile;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;

/// 最大录音时长（秒），硬编码，不可通过 config 修改。
/// 🔴 FIX-REMOVE-HARDSPLIT-370：与主程序 `src/config/mod.rs` 的
/// `MAX_RECORD_SECONDS` **保持同值**（180 → 300，Gavin 定）；本文件当前无引用点，
/// 保留作 UI 侧镜像，改主程序时必须同步此值。
pub const MAX_RECORD_SECONDS: u64 = 300;
/// 最长静默间隔（毫秒），超过此时长无声音则自动停止录音
pub const SILENCE_DURATION_MS: u64 = 8_000;

/// FLASH-P3-E：语义断句缺省开（与主程序 `default_true` 同值）。
fn default_semantic_punctuation() -> bool {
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioConfig {
    pub silence_threshold: f32,
    /// Deprecated (LANG-AUTO-001): kept for serde compatibility only. Runtime no
    /// longer reads this field; language is auto-detected from the transcribed text.
    pub transcription_language: String,
    /// Chinese output script. Used for zhconv normalization based on actual text content.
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
    /// "feiyin_server"（连识别服务 flashasr，新装默认）| "fun_asr_realtime"（直连阿里 FunASR）。
    /// 旧值（performance / accuracy / local_realtime / qwen_audio_online 等）加载时迁移为 "feiyin_server"。
    /// 必须与主程序 src/config/mod.rs AudioConfig.asr_model 同步，
    /// 否则配置界面保存时会静默丢弃主程序写入的 asr_model（round-trip 数据丢失）
    #[serde(default = "default_asr_model")]
    pub asr_model: String,
    /// 在线 ASR API Key（ASR-041-B 改名为通用名，与具体模型代号解耦）
    /// #[serde(alias)] 保证存量 config.toml 里的 `qwen3_api_key` 仍能正确读入
    /// ASR-056: qwen_audio_online 与 fun_asr_realtime 两族共用同一 API Key
    #[serde(default, alias = "qwen3_api_key")]
    pub asr_online_api_key: String,
    /// 在线 ASR 服务 URL（ASR-041-B 改名为通用名）
    /// 必须与主程序 src/config/mod.rs 同步（round-trip 数据丢失防护）
    /// ASR-056: 两族共用同一端点
    #[serde(default = "default_asr_online_url", alias = "qwen_asr_url")]
    pub asr_online_url: String,
    /// 在线 ASR 模型 ID（ASR-041-B 改名为通用名）
    /// ASR-056: 此字段存「当前生效的在线模型串」，由 asr_model 顶层选择器决定族。
    /// 前缀守卫在主程序 src/config/mod.rs::resolve_online_model_id 实现，
    /// 镜像侧不重复守卫逻辑（主程序 load 时已落盘回写，镜像 load 时读到的是已守卫的值）。
    #[serde(default = "default_asr_online_model", alias = "qwen_asr_model")]
    pub asr_online_model: String,
    /// ASR-056: VAD 断句静音阈值（ms），config.toml 隐藏字段（不进 UI，DEC-031）。
    /// ASR-SEG-229（2026-09-20）：默认 800 → 2000（从源头减少服务端 VAD 碎句）。
    /// 必须与主程序 src/config/mod.rs 同步（round-trip 数据丢失防护）。
    #[serde(default = "default_asr_online_max_sentence_silence")]
    pub asr_online_max_sentence_silence: i64,
    /// ASR-SEG-229: 在线 ASR 语义断句/标点开关（隐藏字段，不进 UI，DEC-031）。
    /// 官方 `semantic_punctuation_enabled`；FLASH-P3-E 起缺省 true = 语义断句（Gavin 10-30）。
    /// 必须与主程序 src/config/mod.rs 同步（round-trip 数据丢失防护）。
    #[serde(default = "default_semantic_punctuation")]
    pub asr_online_semantic_punctuation_enabled: bool,
    // FLASH-P3-A：`asr_local_realtime_unlocked` 随本地档删除（与主程序同步；旧字段 serde 忽略）。
}

fn default_overlay_opacity() -> f32 {
    0.75
}

/// 存量配置缺 `asr_model` 字段时的回落值（与主程序 `src/config/mod.rs` 同步；FLASH-P3-A 起同新装默认）。
fn default_asr_model() -> String {
    NEW_INSTALL_ASR_MODEL.to_string()
}

/// FLASH-P3-A：新装默认模型（与主程序 `NEW_INSTALL_ASR_MODEL` 同步）。
const NEW_INSTALL_ASR_MODEL: &str = "feiyin_server";

/// FLASH-P3-A：合法取值（与主程序 `VALID_ASR_MODELS` 同步），其余一律迁移为新装默认。
const VALID_ASR_MODELS: [&str; 2] = ["feiyin_server", "fun_asr_realtime"];

/// FLASH-P3-A：旧档位迁移（镜像主程序 `migrate_legacy_asr_model`；镜像侧只改内存，落盘由主程序负责）。
fn migrate_legacy_asr_model(cfg: &mut AppConfig) {
    if !VALID_ASR_MODELS.contains(&cfg.audio.asr_model.as_str()) {
        cfg.audio.asr_model = NEW_INSTALL_ASR_MODEL.to_string();
    }
}

fn default_asr_online_url() -> String {
    "wss://llm-kudx4dj2bfqn4gr2.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference".to_string()
}

fn default_asr_online_model() -> String {
    // FLASH-P3-A：qwen_audio_online 族已删，默认改为 fun-asr-realtime（与主程序 default_asr_online_model 同步）。
    // 镜像侧不重复族判定逻辑（主程序 load 时已落盘回写已守卫的值）。
    "fun-asr-realtime".to_string()
}

/// ASR-056: VAD 断句静音阈值默认值（ms），与主程序 default_asr_online_max_sentence_silence 同步
/// ASR-SEG-229（2026-09-20）：主程序默认 800 → 2000，镜像必须逐值同步。
fn default_asr_online_max_sentence_silence() -> i64 {
    2000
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
            // ASR-SEG-229 / FLASH-P3-E: 默认 true = 语义断句（Gavin 10-30）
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
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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
    Japanese,
}

impl Default for UiLanguage {
    fn default() -> Self {
        UiLanguage::Chinese
    }
}

/// Target language for translation feature.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum TranslationLanguage {
    Chinese,
    English,
}

impl Default for TranslationLanguage {
    fn default() -> Self {
        TranslationLanguage::Chinese
    }
}

/// Translation hotkey configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranslationConfig {
    /// Whether translation feature is enabled.
    pub enabled: bool,
    /// Virtual key code for translation hotkey (0 = not set).
    pub vk_code: u32,
    /// Display name for the hotkey (e.g., "Left Ctrl").
    pub display_name: String,
    /// Deprecated (LANG-AUTO-001): kept for serde compatibility only. Runtime no
    /// longer reads this field; translation direction is inferred from the
    /// transcribed text content.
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

/// Punctuation restoration configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PunctuationConfig {
    /// Enable punctuation restoration after transcription.
    pub enabled: bool,
    /// V091-PUNCT-TAIL-214: always strip trailing punctuation regardless of text
    /// length. Mirrors `src/config/mod.rs`; must stay in sync or the UI save path
    /// silently drops the field (Tauri deserializes into this struct and re-serializes).
    #[serde(default)]
    pub strip_trailing: bool,
    /// flashasr API.md v1.5.0: mirrors `src/config/mod.rs` so the UI save path
    /// preserves `parameters.feiyin.enhanced_disfluency`.
    #[serde(default)]
    pub enhanced_disfluency: bool,
}

impl Default for PunctuationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            strip_trailing: false,
            enhanced_disfluency: false,
        }
    }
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
    #[serde(default)]
    pub scene: SceneConfig,
    /// SC-LLM-485 / SC-PUNCT-486: feature-toggle shortcuts. Mirrors `src/config/mod.rs`;
    /// must stay in sync or the UI save path silently drops the table.
    #[serde(default)]
    pub shortcuts: ShortcutsConfig,
}

/// SC-LLM-485 / SC-PUNCT-486: one sided Ctrl/Alt (VK 0xA2..=0xA5) or Command (0x5B..=0x5C) + one letter/digit; 0 = unset.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub modifier: u32,
    pub key: u32,
}

/// Defaults (modifier, key): 右Ctrl+1 / 右Ctrl+2 / 右Ctrl+3 / 右Ctrl+4 — same values as the main config
/// (`src/config/mod.rs` guard `settings_ui_mirror_uses_same_defaults` greps these lines).
pub const DEFAULT_LLM_TOGGLE_SHORTCUT: (u32, u32) = (0xA3, 0x31);
pub const DEFAULT_STRIP_TRAILING_SHORTCUT: (u32, u32) = (0xA3, 0x32);
pub const DEFAULT_CHINESE_SCRIPT_SHORTCUT: (u32, u32) = (0xA3, 0x33);
pub const DEFAULT_ENHANCED_DISFLUENCY_SHORTCUT: (u32, u32) = (0xA3, 0x34);

fn default_llm_toggle_shortcut() -> ShortcutBinding {
    let (modifier, key) = DEFAULT_LLM_TOGGLE_SHORTCUT;
    ShortcutBinding { modifier, key }
}

fn default_strip_trailing_shortcut() -> ShortcutBinding {
    let (modifier, key) = DEFAULT_STRIP_TRAILING_SHORTCUT;
    ShortcutBinding { modifier, key }
}

fn default_chinese_script_shortcut() -> ShortcutBinding {
    let (modifier, key) = DEFAULT_CHINESE_SCRIPT_SHORTCUT;
    ShortcutBinding { modifier, key }
}

fn default_enhanced_disfluency_shortcut() -> ShortcutBinding {
    let (modifier, key) = DEFAULT_ENHANCED_DISFLUENCY_SHORTCUT;
    ShortcutBinding { modifier, key }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShortcutsConfig {
    #[serde(default = "default_llm_toggle_shortcut")]
    pub llm_toggle: ShortcutBinding,
    #[serde(default = "default_strip_trailing_shortcut")]
    pub strip_trailing_toggle: ShortcutBinding,
    /// SC-SCRIPT-489: 中文输出 简体 ↔ 繁体（0.9.6 首包配置无此项 ⇒ 默认）。
    #[serde(default = "default_chinese_script_shortcut")]
    pub chinese_script_toggle: ShortcutBinding,
    /// flashasr API.md v1.5.0: 增强结巴重复词优化（旧配置无此项 ⇒ 默认 右Ctrl+4）。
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

fn default_scene_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SceneConfig {
    #[serde(default = "default_scene_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub send_window_title: bool,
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

        // PROMPT-BASE-207: 基座提示词已改为主程序侧编译期常量，配置项移除。
        if cfg.auto_learn_threshold == 0 {
            cfg.auto_learn_threshold = default_auto_learn_threshold();
        }
        // FLASH-P3-A：本地档 / 已删在线档的旧值迁移为 feiyin_server（界面与主程序一致）。
        migrate_legacy_asr_model(&mut cfg);

        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        self.save_to(&path)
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

        // PROMPT-BASE-207: 基座提示词已改为主程序侧编译期常量，配置项移除。
        if cfg.auto_learn_threshold == 0 {
            cfg.auto_learn_threshold = default_auto_learn_threshold();
        }
        // FLASH-P3-A：mirror migration for load_from path.
        migrate_legacy_asr_model(&mut cfg);

        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_minimal_cfg_with_asr_model(asr_model: &str) -> AppConfig {
        AppConfig {
            audio: AudioConfig {
                silence_threshold: 0.01,
                transcription_language: "zh".to_string(),
                chinese_script: ChineseScript::Simplified,
                overlay_opacity: 0.75,
                input_device: String::new(),
                enable_streaming: false,
                asr_model: asr_model.to_string(),
                asr_online_api_key: String::new(),
                asr_online_url: default_asr_online_url(),
                asr_online_model: default_asr_online_model(),
                asr_online_max_sentence_silence: default_asr_online_max_sentence_silence(),
                asr_online_semantic_punctuation_enabled: false,
            },
            llm: LlmConfig::default(),
            hotkey: HotkeyConfig::default(),
            injection: InjectionConfig::default(),
            ui_language: UiLanguage::Chinese,
            auto_learn_threshold: default_auto_learn_threshold(),
            auto_start: false,
            translation: TranslationConfig::default(),
            punctuation: PunctuationConfig::default(),
            scene: SceneConfig::default(),
            shortcuts: ShortcutsConfig::default(),
        }
    }

    fn temp_config_path(name: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("voice-ime-config-test-{}", name));
        path
    }

    fn cleanup(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
    }

    /// FLASH-P3-A（替换 accuracy→performance / qwen3_online 原样两条）：旧档位迁移为 feiyin_server，
    /// 两个合法值原样保留（与主程序 `migrate_legacy_asr_model` 同口径）。
    #[test]
    fn p3a_load_from_migrates_legacy_asr_models() {
        for (old, want) in [
            ("performance", "feiyin_server"),
            ("accuracy", "feiyin_server"),
            ("local_realtime", "feiyin_server"),
            ("qwen_audio_online", "feiyin_server"),
            ("qwen3_online", "feiyin_server"),
            ("feiyin_server", "feiyin_server"),
            ("fun_asr_realtime", "fun_asr_realtime"),
        ] {
            let path = temp_config_path(&format!("p3a-{old}"));
            cleanup(&path);
            let cfg = make_minimal_cfg_with_asr_model(old);
            cfg.save_to(&path).unwrap();
            let loaded = AppConfig::load_from(&path).unwrap();
            cleanup(&path);
            assert_eq!(loaded.audio.asr_model, want, "{old}");
        }
    }

    /// TEST-SYNC-038-B: src-tauri 镜像与主程序 config 字段一致性护栏。
    /// 038-A 曾因镜像缺字段导致设置界面保存时静默丢弃（round-trip 数据丢失），
    /// 041-B 已补。本测试用「字符串字面值」钉住镜像的 4 个 ASR 字段默认值，
    /// 必须与 src/config/mod.rs 的对应字面值逐字符一致 —— 任何一侧漂移即红。
    /// 这属于跨 crate 一致性，无法直接引用主 crate 类型，只能用字面值对照。
    #[test]
    fn mirror_asr_fields_match_main_config_literals() {
        let cfg = AppConfig::default();
        // 字段默认值（对应主程序 src/config/mod.rs 的 default_asr_model / default_asr_online_url / default_asr_online_model）
        // FLASH-P3-A：新装默认 = 主程序 NEW_INSTALL_ASR_MODEL = feiyin_server；缺字段回落同新装默认。
        assert_eq!(
            cfg.audio.asr_model, "feiyin_server",
            "mirror asr_model default must match main config"
        );
        assert_eq!(default_asr_model(), "feiyin_server");
        assert_eq!(
            cfg.audio.asr_online_url,
            "wss://llm-kudx4dj2bfqn4gr2.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference",
            "mirror asr_online_url default must match main config (round-trip data loss guard)"
        );
        assert_eq!(
            cfg.audio.asr_online_model, "fun-asr-realtime",
            "mirror asr_online_model default must match main config"
        );
        assert_eq!(
            cfg.audio.asr_online_max_sentence_silence,
            2000,
            "mirror asr_online_max_sentence_silence default must match main config (2000ms, ASR-SEG-229)"
        );
        // ASR-SEG-229 / FLASH-P3-E: 语义断句开关镜像默认值必须 true（与主程序一致）
        assert_eq!(
            cfg.audio.asr_online_semantic_punctuation_enabled, true,
            "mirror asr_online_semantic_punctuation_enabled default must match main config (true)"
        );
        // alias 字段名同步（镜像缺 alias 也会静默丢数据，041-B 已补）
        assert_eq!(cfg.audio.asr_online_api_key, "");
    }

    /// ASR-056: 镜像必须能正确往返 fun_asr_realtime 新增的 asr_model 值，
    /// 否则 UI 保存后重读会静默丢失（038-A 同款事故防护）。
    #[test]
    fn asr_056_mirror_fun_asr_realtime_roundtrip() {
        let path = temp_config_path("fun_asr_realtime");
        cleanup(&path);
        let mut cfg = make_minimal_cfg_with_asr_model("fun_asr_realtime");
        cfg.audio.asr_online_model = "fun-asr-realtime".to_string();
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        cleanup(&path);
        assert_eq!(
            loaded.audio.asr_model, "fun_asr_realtime",
            "ASR-056: fun_asr_realtime must survive mirror roundtrip (038-A guard)"
        );
        assert_eq!(
            loaded.audio.asr_online_model, "fun-asr-realtime",
            "ASR-056: fun-asr-realtime model id must survive mirror roundtrip"
        );
    }

    /// TEST-SYNC-056 ④: 隐藏字段 asr_online_max_sentence_silence 镜像往返不丢
    /// （038-A 同款：镜像缺字段会让 UI 保存时静默丢弃主程序写入的值）。
    #[test]
    fn mirror_asr_online_max_sentence_silence_roundtrip() {
        let path = temp_config_path("silence_roundtrip");
        cleanup(&path);
        let mut cfg = make_minimal_cfg_with_asr_model("feiyin_server");
        cfg.audio.asr_online_max_sentence_silence = 500;
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        cleanup(&path);
        assert_eq!(
            loaded.audio.asr_online_max_sentence_silence, 500,
            "mirror must roundtrip hidden max_sentence_silence field (silent-drop guard)"
        );
    }

    /// ASR-SEG-229: 隐藏字段 asr_online_semantic_punctuation_enabled 镜像往返不丢
    /// （038-A 同款：镜像缺字段会让 UI 保存时静默丢弃主程序写入的值）。
    #[test]
    fn mirror_asr_online_semantic_punctuation_roundtrip() {
        let path = temp_config_path("semantic_punctuation_roundtrip");
        cleanup(&path);
        let mut cfg = make_minimal_cfg_with_asr_model("feiyin_server");
        cfg.audio.asr_online_semantic_punctuation_enabled = true;
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        cleanup(&path);
        assert_eq!(
            loaded.audio.asr_online_semantic_punctuation_enabled, true,
            "mirror must roundtrip hidden semantic_punctuation_enabled field (silent-drop guard)"
        );
    }

    /// TEST-SYNC-038-B: 镜像 alias 实测 —— 含旧字段名 qwen_asr_url / qwen_asr_model 的
    /// toml 必须能读入镜像（与主 config 的 alias 行为对齐）。
    #[test]
    fn mirror_asr_online_url_model_serde_alias_reads_legacy_fields() {
        let path = temp_config_path("mirror_alias");
        cleanup(&path);
        let mut cfg = make_minimal_cfg_with_asr_model("fun_asr_realtime");
        cfg.save_to(&path).unwrap();

        let toml_content = std::fs::read_to_string(&path).unwrap();
        let patched = toml_content
            .replace("asr_online_url", "qwen_asr_url")
            .replace("asr_online_model", "qwen_asr_model");
        std::fs::write(&path, patched).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        cleanup(&path);
        assert_eq!(
            loaded.audio.asr_online_url,
            "wss://llm-kudx4dj2bfqn4gr2.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference",
            "mirror serde alias must read legacy 'qwen_asr_url'"
        );
        // FLASH-P3-A：默认模型串改为 fun-asr-realtime（存进去的就是它）。
        assert_eq!(
            loaded.audio.asr_online_model, "fun-asr-realtime",
            "mirror serde alias must read legacy 'qwen_asr_model'"
        );
    }
}
