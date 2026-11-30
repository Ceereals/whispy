//! Daemon configuration: parsed from TOML, with the defaults baked into the binary.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::display::{Backend, DisplayServer};
use crate::engine::{Engine, STT_BIN};

/// Built-in defaults, embedded so the daemon runs without an installed config file.
const DEFAULT_TOML: &str = include_str!("../../../config/default.toml");

/// The hallucination blacklist baked into the binary (runtime fallback + `setup` seed).
const DEFAULT_HALLUCINATIONS_TOML: &str = include_str!("../../../config/hallucinations.toml");

/// Longest `audio.max_clip_secs` accepted: 30 min of 16 kHz s16 audio is a
/// ~58 MB WAV, under whispy-stt's 64 MiB request cap.
const MAX_CLIP_SECS_LIMIT: f64 = 1800.0;

/// The embedded `default.toml`, exposed so `setup` can seed a user config file.
pub fn default_config_toml() -> &'static str {
    DEFAULT_TOML
}

/// The embedded `hallucinations.toml`, exposed so `setup` can seed a user copy.
pub fn default_hallucinations_toml() -> &'static str {
    DEFAULT_HALLUCINATIONS_TOML
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub stt: Stt,
    pub audio: Audio,
    pub filter: Filter,
    pub injection: Injection,
    pub ipc: Ipc,
    #[serde(default)]
    pub dictionary: Dictionary,
    #[serde(default)]
    pub snippets: Snippets,
    #[serde(default)]
    pub llm: Llm,
    #[serde(default)]
    pub ui: Ui,
    #[serde(default)]
    pub workflow: Vec<Workflow>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Stt {
    pub host: String,
    pub port: u16,
    pub model: String,
    pub model_path: String,
    pub language: String,
    pub server_bin: String,
    /// Compute backend the STT server is built with (`setup`) and, for whispy-stt,
    /// runs on (see [`ComputeBackend`]). An installed whisper-server keeps whatever
    /// it was built with.
    #[serde(default)]
    pub backend: ComputeBackend,
    /// Hard cap on a single `/inference` request, per started 30 s of audio
    /// (see `stt::request_timeout`). Without it a hung whisper-server (e.g. a
    /// GPU/Vulkan lockup) would strand the daemon in `transcribing` forever.
    #[serde(default = "default_stt_timeout_secs")]
    pub timeout_secs: u64,
    /// Speech-to-text engine the daemon runs as its STT server (see [`Engine`]).
    /// Configs written before this option keep whisper.
    #[serde(default)]
    pub engine: Engine,
    /// Parakeet GGUF model (`engine = "parakeet"`).
    #[serde(default = "default_parakeet_model_path")]
    pub parakeet_model_path: String,
    /// `whispy-stt` binary (`engine = "parakeet"`). Empty: the one installed next
    /// to `whispy-daemon`, else the first on `PATH`.
    #[serde(default)]
    pub parakeet_bin: String,
}

fn default_parakeet_model_path() -> String {
    "~/.local/share/whispy/models/parakeet-ultra-Q8_0.gguf".to_string()
}

fn default_stt_timeout_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
pub struct Audio {
    pub rate: u32,
    pub channels: u16,
    /// Longest recording: at this length capture stops and what was said is
    /// transcribed and delivered, as if the user had stopped.
    pub max_clip_secs: f64,
    pub min_clip_ms: u64,
    pub rms_interval_ms: u64,
    /// Linear gain applied to captured samples (saturating). The mic is quiet
    /// (see docs/stt-benchmark.md); raise this for a more responsive meter.
    #[serde(default = "default_gain")]
    pub gain: f32,
    /// Trailing-silence auto-stop: once speech has been heard, this many
    /// milliseconds of continuous silence stops capture and transcribes what was
    /// said. `0` disables it (stop only on the explicit command or `max_clip_secs`).
    #[serde(default = "default_silence_timeout_ms")]
    pub silence_timeout_ms: u64,
    /// RMS (normalized to `[0, 1]`) at or below which an RMS window counts as
    /// silence for the trailing-silence auto-stop. Tune to your mic/gain.
    #[serde(default = "default_silence_rms_threshold")]
    pub silence_rms_threshold: f32,
    /// `PipeWire` source (node name) to capture from, passed to `pw-record --target`.
    /// Empty uses the session's default source.
    #[serde(default)]
    pub source: String,
}

fn default_gain() -> f32 {
    1.0
}

fn default_silence_timeout_ms() -> u64 {
    2000
}

fn default_silence_rms_threshold() -> f32 {
    0.0015
}

impl Audio {
    /// Total samples at which capture auto-stops and the clip is transcribed.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "float-to-int `as` saturates (negative -> 0), which is the intended clamp"
    )]
    pub fn max_samples(&self) -> usize {
        (f64::from(self.rate) * self.max_clip_secs) as usize
    }

    /// Below this sample count a clip is discarded silently.
    pub fn min_samples(&self) -> usize {
        (u64::from(self.rate) * self.min_clip_ms / 1000) as usize
    }

    /// Number of samples per RMS reporting window.
    pub fn rms_window(&self) -> usize {
        ((u64::from(self.rate) * self.rms_interval_ms / 1000) as usize).max(1)
    }

    /// Consecutive silent RMS windows that trigger the trailing-silence auto-stop,
    /// or `None` when the feature is disabled (`silence_timeout_ms == 0`).
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux targets are 64-bit; window counts fit usize"
    )]
    pub fn silence_windows(&self) -> Option<usize> {
        if self.silence_timeout_ms == 0 {
            return None;
        }
        let window_ms = self.rms_interval_ms.max(1);
        Some((self.silence_timeout_ms.div_ceil(window_ms) as usize).max(1))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Filter {
    pub no_speech_prob_max: f32,
    pub avg_logprob_min: f32,
    pub fuzzy_ratio: f64,
    pub hallucinations_path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Injection {
    /// How the transcript reaches the focused window (see [`InjectMode`]).
    #[serde(default)]
    pub mode: InjectMode,
    /// Display server / injection backend (see [`Backend`]). ydotool delivers the
    /// paste keystroke on both.
    #[serde(default)]
    pub backend: Backend,
    pub restore_clipboard_delay_ms: u64,
    pub paste_keys: String,
    /// Delay between ydotool key events. Without it the Ctrl+V events fire in one
    /// instant and apps miss the held modifier, so the paste silently no-ops.
    #[serde(default = "default_key_delay")]
    pub key_delay_ms: u64,
}

fn default_key_delay() -> u64 {
    25
}

/// UI / status-feedback options.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Ui {
    /// Desktop notifications on transient state transitions (`success`/`error`),
    /// for sessions without the Quickshell pill, plus notices the pill can't
    /// show (see [`NotifyMode`]).
    #[serde(default)]
    pub notify: NotifyMode,
}

/// A config value that is one of a fixed set of lowercase keywords (`stt.engine`,
/// `stt.backend`, `injection.mode`, `injection.backend`, `ui.notify`).
///
/// serde parses each such field into its enum when the config loads, so an unknown
/// keyword fails there, with the offending `key = "value"` line in the error, and
/// code past loading never sees one. This trait names and lists the keywords for
/// whoever writes them back (the settings screen).
pub trait ConfigChoice: Copy + 'static {
    /// Every value, in the order the settings screen lists them.
    const ALL: &'static [Self];

    /// The keyword as written in `config.toml`.
    fn as_str(self) -> &'static str;

    /// Parse a keyword exactly as config loading does (lowercase, no aliases).
    fn parse(value: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == value)
    }
}

/// How a transcript reaches the focused window (`injection.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InjectMode {
    /// Clipboard + ydotool Ctrl+V: keeps accents, GUI apps only.
    #[default]
    Paste,
    /// wtype/xdotool types the transcript directly: works in terminals too.
    Type,
}

impl InjectMode {
    /// Whether this mode presses keys through ydotool, so `ydotoold` must run.
    pub fn needs_ydotoold(self) -> bool {
        self == Self::Paste
    }
}

impl ConfigChoice for InjectMode {
    const ALL: &'static [Self] = &[Self::Type, Self::Paste];

    fn as_str(self) -> &'static str {
        match self {
            Self::Paste => "paste",
            Self::Type => "type",
        }
    }
}

impl fmt::Display for InjectMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// When to raise desktop notifications (`ui.notify`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyMode {
    /// Only where the Quickshell pill can't run (X11, no layer-shell).
    #[default]
    Auto,
    /// Always.
    On,
    /// Never.
    Off,
}

impl NotifyMode {
    /// Whether to fire a desktop notification for a transient state transition on
    /// `server`. `Auto` stays quiet on Wayland, where the pill shows it instead.
    pub fn should_notify(self, server: DisplayServer) -> bool {
        match self {
            Self::Auto => server == DisplayServer::X11,
            Self::On => true,
            Self::Off => false,
        }
    }

    /// Whether to fire a notice the pill has no way to show (e.g. a recording
    /// cut at `audio.max_clip_secs`): everywhere unless notifications are off.
    pub fn should_notice(self) -> bool {
        self != Self::Off
    }
}

impl ConfigChoice for NotifyMode {
    const ALL: &'static [Self] = &[Self::Auto, Self::On, Self::Off];

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

impl fmt::Display for NotifyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The STT server's compute backend (`stt.backend`). `setup` resolves `Auto` to a
/// concrete build; whispy-stt takes the keyword as its `--backend` and resolves it
/// itself at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComputeBackend {
    /// Vulkan when its loader is present, else CPU.
    #[default]
    Auto,
    /// The Vulkan GPU backend (needs libvulkan + a GPU ICD).
    Vulkan,
    /// CPU only (whisper.cpp enables OpenBLAS when it's installed).
    Cpu,
}

impl ConfigChoice for ComputeBackend {
    const ALL: &'static [Self] = &[Self::Auto, Self::Vulkan, Self::Cpu];

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vulkan => "vulkan",
            Self::Cpu => "cpu",
        }
    }
}

impl fmt::Display for ComputeBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ipc {
    pub socket_path: String,
    pub state_path: String,
    pub state_max_hz: u32,
}

/// Custom vocabulary (biases the STT prompt) and literal corrections (post-fix).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Dictionary {
    /// Words/names joined into the whisper prompt to bias recognition.
    #[serde(default)]
    pub vocabulary: Vec<String>,
    /// Case-insensitive whole-word replacements applied to accepted transcripts.
    #[serde(default)]
    pub corrections: std::collections::BTreeMap<String, String>,
}

/// Text-expansion shortcuts (trigger -> replacement, with placeholders).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Snippets {
    /// Trigger phrase -> replacement. Replacement may contain `{{DATE}}`,
    /// `{{TIME}}`, `{{CLIPBOARD}}` placeholders.
    #[serde(default)]
    pub entries: std::collections::BTreeMap<String, String>,
}

/// OpenAI-compatible chat endpoint used by AI workflows (local ollama by default).
#[derive(Debug, Clone, Deserialize)]
pub struct Llm {
    #[serde(default = "default_llm_base_url")]
    pub base_url: String,
    /// Model name. Empty disables LLM workflows.
    #[serde(default)]
    pub model: String,
    /// Bearer token for cloud providers; empty for local.
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_llm_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for Llm {
    fn default() -> Self {
        Self {
            base_url: default_llm_base_url(),
            model: String::new(),
            api_key: String::new(),
            timeout_secs: default_llm_timeout_secs(),
        }
    }
}

fn default_llm_base_url() -> String {
    "http://127.0.0.1:11434/v1".to_string()
}

fn default_llm_timeout_secs() -> u64 {
    20
}

/// One AI workflow: a system prompt plus the app window-classes it auto-applies to.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Workflow {
    pub name: String,
    #[serde(default)]
    pub prompt: String,
    /// Focused-window classes that auto-select this workflow (empty = manual only).
    #[serde(default)]
    pub apps: Vec<String>,
}

impl Config {
    /// Load config from `explicit` if given, else `$XDG_CONFIG_HOME/whispy/config.toml`,
    /// else the built-in defaults.
    pub fn load(explicit: Option<&Path>) -> Result<Self, String> {
        let text = if let Some(path) = explicit {
            std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?
        } else if let Some(path) = user_config_path().filter(|p| p.exists()) {
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?
        } else {
            DEFAULT_TOML.to_string()
        };
        toml::from_str(&text).map_err(|e| e.to_string())
    }

    /// Validate the loaded config before the daemon commits to starting. Catches
    /// the misconfigurations that would otherwise fail opaquely at first dictation
    /// (missing model, no paste keys, out-of-range thresholds).
    pub fn validate(&self) -> Result<(), String> {
        // Unknown keywords ([`ConfigChoice`] fields) already failed deserialization.
        let engine = self.stt.engine;
        let bin = self.stt.server_bin_path();
        if !bin.exists() {
            return Err(format!(
                "{} not found at {} — run `whispy-daemon setup {}`",
                engine.server_name(),
                bin.display(),
                engine.setup_step()
            ));
        }
        let model = self.stt.model_file();
        if !model.exists() {
            return Err(format!(
                "model file not found at {} — run `whispy-daemon setup model`",
                model.display()
            ));
        }

        // The clip goes to whisper as a WAV that is always labeled 16 kHz mono
        // (whisper's native input); any other capture format would be misread.
        let rate = whispy_common::inference::SAMPLE_RATE;
        if self.audio.rate != rate || self.audio.channels != 1 {
            return Err(format!(
                "audio.rate must be {rate} and audio.channels 1 (whisper's input format), got {} Hz / {} ch",
                self.audio.rate, self.audio.channels
            ));
        }

        if self.injection.mode == InjectMode::Paste && self.injection.paste_keys.trim().is_empty() {
            return Err("injection.paste_keys must be set when mode = \"paste\"".into());
        }

        if self.audio.gain <= 0.0 || !self.audio.gain.is_finite() {
            return Err(format!("audio.gain must be > 0, got {}", self.audio.gain));
        }
        let min_clip_secs = Duration::from_millis(self.audio.min_clip_ms).as_secs_f64();
        let max_clip_secs = self.audio.max_clip_secs;
        if !(max_clip_secs > min_clip_secs && max_clip_secs <= MAX_CLIP_SECS_LIMIT) {
            return Err(format!(
                "audio.max_clip_secs must be above audio.min_clip_ms ({min_clip_secs} s) \
                 and at most {MAX_CLIP_SECS_LIMIT} s, got {max_clip_secs}"
            ));
        }
        if !(0.0..=1.0).contains(&self.filter.fuzzy_ratio) {
            return Err(format!(
                "filter.fuzzy_ratio must be in [0.0, 1.0], got {}",
                self.filter.fuzzy_ratio
            ));
        }
        if self.audio.silence_rms_threshold < 0.0 {
            return Err(format!(
                "audio.silence_rms_threshold must be >= 0, got {}",
                self.audio.silence_rms_threshold
            ));
        }

        Ok(())
    }
}

impl Stt {
    /// The STT server binary the daemon runs for the configured engine.
    pub fn server_bin_path(&self) -> PathBuf {
        self.engine.server_bin(self)
    }

    /// The model file for the configured engine.
    pub fn model_file(&self) -> PathBuf {
        self.engine.model_file(self)
    }

    /// whisper.cpp's whisper-server (built by `setup whisper`), whatever the engine.
    pub fn whisper_server_bin(&self) -> PathBuf {
        expand(&self.server_bin)
    }

    /// `whispy-stt`: `parakeet_bin` if set, else next to this executable, else on
    /// `PATH`, else `~/.cargo/bin/whispy-stt` (where `setup stt` installs it).
    pub fn parakeet_bin_path(&self) -> PathBuf {
        if !self.parakeet_bin.is_empty() {
            return expand(&self.parakeet_bin);
        }
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(STT_BIN)));
        let on_path: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| {
                std::env::split_paths(&p)
                    .map(|dir| dir.join(STT_BIN))
                    .collect()
            })
            .unwrap_or_default();
        first_existing(sibling.into_iter().chain(on_path))
            .unwrap_or_else(|| expand("~/.cargo/bin").join(STT_BIN))
    }
}

/// The first candidate path that exists.
fn first_existing(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|p| p.is_file())
}

impl Filter {
    /// Resolved path to the hallucination blacklist (expands a leading `~/`).
    pub fn hallucinations_file(&self) -> PathBuf {
        expand(&self.hallucinations_path)
    }
}

impl Ipc {
    /// Resolved Unix socket path (config value or `$XDG_RUNTIME_DIR/whispy/whispy.sock`).
    pub fn socket_path(&self) -> PathBuf {
        if self.socket_path.is_empty() {
            runtime_dir().join("whispy").join("whispy.sock")
        } else {
            expand(&self.socket_path)
        }
    }

    /// Resolved state.json path (config value or `$XDG_RUNTIME_DIR/whispy/state.json`).
    pub fn state_path(&self) -> PathBuf {
        if self.state_path.is_empty() {
            runtime_dir().join("whispy").join("state.json")
        } else {
            expand(&self.state_path)
        }
    }
}

/// `$XDG_CONFIG_HOME/whispy` (default `~/.config/whispy`): user config + blacklist.
pub fn user_config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("whispy"))
}

pub fn user_config_path() -> Option<PathBuf> {
    user_config_dir().map(|d| d.join("config.toml"))
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

/// `$XDG_STATE_HOME/whispy` (default `~/.local/state/whispy`): logs and transcripts.
pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("whispy")
}

/// Size caps for the files the daemon appends to in [`state_dir`]. Each keeps one
/// rotated generation (`<name>.1`), so disk use stays under twice the cap.
pub const DAEMON_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const STT_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const TRANSCRIPTS_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// The previous generation of a rotated file: `<path>.1`.
pub fn rotated(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// If `path` has grown past `max_bytes`, move it to `<path>.1` (replacing any older
/// generation) so the next write starts a fresh file. Best-effort: a missing
/// file is not an error, and the caller just keeps appending if the rename fails.
pub fn rotate_if_larger(path: &Path, max_bytes: u64) -> std::io::Result<()> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > max_bytes => std::fs::rename(path, rotated(path)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Expand a leading `~/` to `$HOME`.
pub(crate) fn expand(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_if_larger_moves_only_oversized_files() {
        let dir = std::env::temp_dir().join(format!("whispy-rotate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("transcripts.jsonl");

        // Missing file: nothing to do.
        rotate_if_larger(&log, 4).expect("missing file is fine");

        // At or under the cap: left alone.
        std::fs::write(&log, b"1234").unwrap();
        rotate_if_larger(&log, 4).unwrap();
        assert!(log.exists());
        assert!(!rotated(&log).exists());

        // Over the cap: moved to .1, replacing an older generation.
        std::fs::write(rotated(&log), b"old").unwrap();
        std::fs::write(&log, b"12345").unwrap();
        rotate_if_larger(&log, 4).unwrap();
        assert!(!log.exists());
        assert_eq!(std::fs::read(rotated(&log)).unwrap(), b"12345");
        assert_eq!(rotated(&log), dir.join("transcripts.jsonl.1"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn configs_without_an_engine_stay_on_whisper() {
        // A config.toml written before `stt.engine` existed keeps its whisper setup.
        let old: String = DEFAULT_TOML
            .lines()
            .filter(|l| !l.trim_start().starts_with("engine"))
            .collect::<Vec<_>>()
            .join("\n");
        let cfg: Config = toml::from_str(&old).expect("old config parses");
        assert_eq!(cfg.stt.engine, Engine::Whisper);
        assert_eq!(cfg.stt.model_file(), expand(&cfg.stt.model_path));
        assert_eq!(cfg.stt.server_bin_path(), cfg.stt.whisper_server_bin());
    }

    #[test]
    fn parakeet_engine_uses_its_own_model_and_server() {
        let mut cfg: Config = toml::from_str(DEFAULT_TOML).expect("defaults parse");
        cfg.stt.engine = Engine::Parakeet;
        cfg.stt.parakeet_bin = "/opt/whispy/whispy-stt".into();
        assert_eq!(
            cfg.stt.server_bin_path(),
            PathBuf::from("/opt/whispy/whispy-stt")
        );
        assert_eq!(cfg.stt.model_file(), expand(&cfg.stt.parakeet_model_path));
        assert_eq!(
            cfg.stt.model_file().extension().and_then(|e| e.to_str()),
            Some("gguf")
        );
    }

    #[test]
    fn unknown_engine_is_rejected() {
        let text = DEFAULT_TOML.replace("engine = \"parakeet\"", "engine = \"vosk\"");
        let err = toml::from_str::<Config>(&text).unwrap_err().to_string();
        assert!(err.contains("vosk"), "{err}");
    }

    #[test]
    fn first_existing_skips_missing_candidates() {
        let here = std::env::current_exe().expect("test binary path");
        assert_eq!(
            first_existing([PathBuf::from("/nonexistent/whispy-stt"), here.clone()]),
            Some(here)
        );
        assert_eq!(first_existing([PathBuf::from("/nonexistent")]), None);
    }

    #[test]
    fn embedded_defaults_parse() {
        let cfg: Config = toml::from_str(DEFAULT_TOML).expect("default.toml must parse");
        assert_eq!(cfg.audio.rate, 16000);
        assert_eq!(cfg.audio.channels, 1);
        assert!(cfg.filter.fuzzy_ratio > 0.0);
        assert!(cfg.workflow.is_empty());
        assert_eq!(cfg.llm.base_url, "http://127.0.0.1:11434/v1");
    }

    #[test]
    fn silence_windows_respects_timeout_and_interval() {
        let mut audio = Config::load(None).unwrap().audio;
        audio.rms_interval_ms = 80;

        audio.silence_timeout_ms = 0;
        assert_eq!(audio.silence_windows(), None, "0 disables auto-stop");

        audio.silence_timeout_ms = 2000;
        assert_eq!(
            audio.silence_windows(),
            Some(25),
            "2000ms / 80ms = 25 windows"
        );

        // Rounds up so a sub-window timeout still arms at least one window.
        audio.silence_timeout_ms = 50;
        assert_eq!(audio.silence_windows(), Some(1));
    }

    #[test]
    fn socket_path_falls_back_to_runtime_dir() {
        let ipc = Ipc {
            socket_path: String::new(),
            state_path: String::new(),
            state_max_hz: 20,
        };
        assert!(ipc.socket_path().ends_with("whispy.sock"));
        assert!(ipc.state_path().ends_with("state.json"));
    }

    #[test]
    fn expand_resolves_leading_tilde() {
        // Read (don't mutate) HOME so this is safe under parallel test execution.
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(expand("~/x/y"), PathBuf::from(home).join("x/y"));
        }
        // Absolute and bare paths pass through untouched.
        assert_eq!(
            expand("/etc/whispy.toml"),
            PathBuf::from("/etc/whispy.toml")
        );
        assert_eq!(expand("relative/path"), PathBuf::from("relative/path"));
        // A `~` not followed by `/` is left alone.
        assert_eq!(expand("~tilde"), PathBuf::from("~tilde"));
    }

    /// A config that passes `validate()`: defaults with `server_bin`/`model_path`
    /// pointed at real temp files (existence is one of the checks).
    fn valid_config() -> (Config, tempfiles::Guard) {
        let guard = tempfiles::two();
        // The embedded defaults, not Config::load(None): that would read the
        // developer's own ~/.config/whispy/config.toml.
        let mut cfg: Config = toml::from_str(DEFAULT_TOML).unwrap();
        // These checks exercise the whisper paths; parakeet's are covered below.
        cfg.stt.engine = Engine::Whisper;
        cfg.stt.server_bin = guard.bin.to_string_lossy().into_owned();
        cfg.stt.model_path = guard.model.to_string_lossy().into_owned();
        (cfg, guard)
    }

    #[test]
    fn validate_checks_the_parakeet_engine_files() {
        let (mut cfg, g) = valid_config();
        cfg.stt.engine = Engine::Parakeet;
        cfg.stt.parakeet_bin = g.bin.to_string_lossy().into_owned();
        cfg.stt.parakeet_model_path = g.model.to_string_lossy().into_owned();
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        cfg.stt.parakeet_model_path = "/nonexistent/parakeet.gguf".into();
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("model file not found"), "{err}");
        cfg.stt.parakeet_bin = "/nonexistent/whispy-stt".into();
        let err = cfg.validate().unwrap_err();
        assert!(
            err.contains("whispy-stt not found") && err.contains("setup stt"),
            "{err}"
        );
    }

    #[test]
    fn validate_accepts_a_good_config() {
        let (cfg, _g) = valid_config();
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
    }

    #[test]
    fn validate_rejects_bad_fields() {
        let (mut cfg, _g) = valid_config();
        cfg.audio.rate = 48000;
        assert!(cfg.validate().is_err());

        let (mut cfg, _g) = valid_config();
        cfg.audio.channels = 2;
        assert!(cfg.validate().is_err());

        let (mut cfg, _g) = valid_config();
        cfg.injection.mode = InjectMode::Paste;
        cfg.injection.paste_keys = "  ".into();
        assert!(cfg.validate().is_err());

        let (mut cfg, _g) = valid_config();
        cfg.audio.gain = 0.0;
        assert!(cfg.validate().is_err());

        // At or below min_clip_ms (400 ms by default) every clip would be dropped;
        // past the limit the WAV outgrows whispy-stt's request cap.
        for bad in [0.0, -60.0, 0.4, f64::NAN, f64::INFINITY, 1800.5] {
            let (mut cfg, _g) = valid_config();
            cfg.audio.max_clip_secs = bad;
            let err = cfg.validate().unwrap_err();
            assert!(err.contains("audio.max_clip_secs"), "{bad}: {err}");
        }
        for good in [0.5, 60.0, 1800.0] {
            let (mut cfg, _g) = valid_config();
            cfg.audio.max_clip_secs = good;
            assert!(cfg.validate().is_ok(), "{good}: {:?}", cfg.validate());
        }

        let (mut cfg, _g) = valid_config();
        cfg.filter.fuzzy_ratio = 1.5;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_needs_paste_keys_only_in_paste_mode() {
        let (mut cfg, _g) = valid_config();
        cfg.injection.mode = InjectMode::Type;
        cfg.injection.paste_keys = "  ".into();
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
    }

    /// The embedded defaults with `[section] key` set to the string `value`, or
    /// removed when `value` is `None`, parsed the way the daemon loads a config.
    fn load_with(section: &str, key: &str, value: Option<&str>) -> Result<Config, String> {
        let mut doc: toml_edit::DocumentMut = DEFAULT_TOML.parse().unwrap();
        let table = doc[section].as_table_mut().unwrap();
        match value {
            Some(v) => {
                table.insert(key, toml_edit::value(v));
            }
            None => {
                table.remove(key).unwrap();
            }
        }
        toml::from_str(&doc.to_string()).map_err(|e| e.to_string())
    }

    /// Every keyword of `T` loads as that value, and `ConfigChoice` / `Display`
    /// agree with serde on its spelling.
    fn assert_keywords<T>(section: &str, key: &str, get: impl Fn(&Config) -> T)
    where
        T: ConfigChoice + PartialEq + fmt::Debug + fmt::Display,
    {
        for &choice in T::ALL {
            let cfg = load_with(section, key, Some(choice.as_str())).unwrap();
            assert_eq!(get(&cfg), choice, "{section}.{key} = {choice}");
            assert_eq!(T::parse(choice.as_str()), Some(choice));
            assert_eq!(choice.to_string(), choice.as_str());
        }
    }

    /// An unknown keyword fails loading, and the error shows the key and value.
    fn assert_rejects(section: &str, key: &str, bad: &str) {
        let err = load_with(section, key, Some(bad)).unwrap_err();
        assert!(err.contains(&format!("{key} = \"{bad}\"")), "{err}");
        assert!(err.contains("unknown variant"), "{err}");
    }

    #[test]
    fn injection_mode_loads_as_an_enum() {
        assert_keywords("injection", "mode", |c| c.injection.mode);
        assert_rejects("injection", "mode", "nope");
        assert_rejects("injection", "mode", "Paste");
        let cfg = load_with("injection", "mode", None).unwrap();
        assert_eq!(cfg.injection.mode, InjectMode::Paste, "default");
        assert!(InjectMode::Paste.needs_ydotoold());
        assert!(!InjectMode::Type.needs_ydotoold());
    }

    #[test]
    fn injection_backend_loads_as_an_enum() {
        assert_keywords("injection", "backend", |c| c.injection.backend);
        assert_rejects("injection", "backend", "mir");
        let cfg = load_with("injection", "backend", None).unwrap();
        assert_eq!(cfg.injection.backend, Backend::Auto, "default");
    }

    #[test]
    fn ui_notify_loads_as_an_enum() {
        assert_keywords("ui", "notify", |c| c.ui.notify);
        assert_rejects("ui", "notify", "popup");
        let cfg = load_with("ui", "notify", None).unwrap();
        assert_eq!(cfg.ui.notify, NotifyMode::Auto, "default");
        // Configs without a [ui] table at all.
        let text = DEFAULT_TOML.replace("[ui]", "[ui_gone]");
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.ui.notify, NotifyMode::Auto);
    }

    #[test]
    fn stt_backend_loads_as_an_enum() {
        assert_keywords("stt", "backend", |c| c.stt.backend);
        assert_rejects("stt", "backend", "rocm");
        let cfg = load_with("stt", "backend", None).unwrap();
        assert_eq!(cfg.stt.backend, ComputeBackend::Auto, "default");
    }

    #[test]
    fn engine_is_a_config_choice_too() {
        assert_keywords("stt", "engine", |c| c.stt.engine);
        assert_rejects("stt", "engine", "vosk");
    }

    #[test]
    fn notify_off_never_fires() {
        assert!(!NotifyMode::Off.should_notify(DisplayServer::X11));
        assert!(!NotifyMode::Off.should_notify(DisplayServer::Wayland));
    }

    #[test]
    fn notify_on_always_fires() {
        assert!(NotifyMode::On.should_notify(DisplayServer::X11));
        assert!(NotifyMode::On.should_notify(DisplayServer::Wayland));
    }

    #[test]
    fn notify_auto_fires_only_on_x11() {
        // X11 has no layer-shell pill, so the notification is the only UI there.
        assert!(NotifyMode::Auto.should_notify(DisplayServer::X11));
        // Wayland gets the Quickshell pill, so auto stays quiet to avoid double-serving.
        assert!(!NotifyMode::Auto.should_notify(DisplayServer::Wayland));
    }

    #[test]
    fn notices_the_pill_cannot_show_fire_unless_off() {
        assert!(NotifyMode::Auto.should_notice());
        assert!(NotifyMode::On.should_notice());
        assert!(!NotifyMode::Off.should_notice());
    }

    #[test]
    fn validate_reports_missing_model() {
        let (mut cfg, _g) = valid_config();
        cfg.stt.model_path = "/nonexistent/model.bin".into();
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("model file not found"), "{err}");
    }

    /// Tiny helper to create two throwaway files for the path-existence checks.
    mod tempfiles {
        use std::path::PathBuf;

        pub struct Guard {
            pub bin: PathBuf,
            pub model: PathBuf,
            dir: PathBuf,
        }

        impl Drop for Guard {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.dir).ok();
            }
        }

        pub fn two() -> Guard {
            let dir = std::env::temp_dir().join(format!(
                "whispy-cfg-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let bin = dir.join("whisper-server");
            let model = dir.join("model.bin");
            std::fs::write(&bin, b"").unwrap();
            std::fs::write(&model, b"").unwrap();
            Guard { bin, model, dir }
        }
    }
}
