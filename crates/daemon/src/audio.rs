//! `PipeWire` audio capture via `pw-record` (raw s16le mono), with RMS metering,
//! digital gain, and clip-duration limits.
//!
//! `pw-record --raw --format s16 -` streams headerless little-endian PCM to stdout.
//! `--raw` is required: without it, current `PipeWire` (1.6) wraps stdout in a Sun AU
//! container whose samples are big-endian, and reading those as little-endian turns
//! speech into noise (whisper then hallucinates). See [`record_args`]. A
//! reader thread parses it into `i16` samples, applies `audio.gain`, reports RMS
//! every `audio.rms_interval_ms`, and stops at `audio.max_clip_secs` (firing
//! `on_max_length`; what was captured is kept). The first ~50 ms are dropped to
//! skip the USB codec's stream-start transient, which would otherwise dominate
//! peak normalization.
//!
//! On stop, the buffer is peak-normalized (only amplifying quiet clips) before
//! transcription — the mic records ~20-25 dB low (see docs/stt-benchmark.md).

use std::io::{BufReader, ErrorKind, Read};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use tracing::{debug, warn};

use crate::config::Audio;

/// Milliseconds dropped at capture start to skip the codec stream-start transient.
const SKIP_MS: u64 = 50;
/// Peak target for normalization (~ -0.1 dBFS).
const NORM_TARGET: f32 = 32_440.0;
/// Peaks at or below this are treated as silence and left unamplified.
const SILENCE_FLOOR: i32 = 200;

/// Flags shared between a [`Capture`] and its reader thread. `stop` is set by the
/// owner to request shutdown; `auto_stopped` and `speech_heard` are set by the
/// reader to report why it ended and whether it heard any speech.
#[derive(Clone, Default)]
struct Signals {
    stop: Arc<AtomicBool>,
    auto_stopped: Arc<AtomicBool>,
    speech_heard: Arc<AtomicBool>,
}

/// Spawns capture sessions using the configured audio parameters.
#[derive(Clone)]
pub struct Recorder {
    cfg: Audio,
}

impl Recorder {
    pub fn new(cfg: Audio) -> Self {
        Self { cfg }
    }

    /// Start capturing. `on_rms` is called roughly every `rms_interval_ms` with a
    /// normalized RMS in `[0, 1]`. `on_max_length` fires once if the clip reaches
    /// `max_clip_secs` (capture stops accumulating; the samples are kept for
    /// [`Capture::finish`]). `on_silence` fires once if, after speech has been
    /// heard, the clip goes silent for `silence_timeout_ms`.
    pub fn start<R, M, S>(
        &self,
        on_rms: R,
        on_max_length: M,
        on_silence: S,
    ) -> std::io::Result<Capture>
    where
        R: Fn(f32) + Send + 'static,
        M: FnOnce() + Send + 'static,
        S: FnOnce() + Send + 'static,
    {
        let mut child = Command::new("pw-record")
            .args(record_args(
                self.cfg.rate,
                self.cfg.channels,
                &self.cfg.source,
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let stdout = child.stdout.take().expect("stdout piped");
        let signals = Signals::default();

        let cfg = self.cfg.clone();
        let reader_signals = signals.clone();
        let reader = std::thread::spawn(move || {
            read_loop(
                stdout,
                &cfg,
                reader_signals,
                on_rms,
                on_max_length,
                on_silence,
            )
        });

        debug!(pid = child.id(), "capture started");
        Ok(Capture {
            child,
            reader: Some(reader),
            signals,
        })
    }
}

/// A running capture: the `pw-record` child plus its reader thread.
pub struct Capture {
    child: Child,
    reader: Option<JoinHandle<Vec<i16>>>,
    signals: Signals,
}

impl Capture {
    /// True if capture hit the max-duration cap.
    pub fn auto_stopped(&self) -> bool {
        self.signals.auto_stopped.load(Ordering::Relaxed)
    }

    /// Stop capture and return the peak-normalized samples, or `None` if the clip
    /// is too short (`< min_samples`) or contained no detected speech — both
    /// dropped silently so a silent clip is never sent to whisper (which would
    /// confidently hallucinate "Thank you." / "All right." on pure silence).
    pub fn finish(mut self, min_samples: usize) -> Option<Vec<i16>> {
        let buf = self.teardown();
        let speech = self.signals.speech_heard.load(Ordering::Relaxed);
        debug!(
            samples = buf.len(),
            min = min_samples,
            speech,
            "capture finished"
        );
        if buf.len() < min_samples || !speech {
            return None;
        }
        Some(normalize_peak(buf))
    }

    /// Stop capture and discard the buffer.
    pub fn cancel(mut self) {
        let _ = self.teardown();
        debug!("capture cancelled");
    }

    /// Signal stop, kill `pw-record` (closing the pipe -> reader EOF), and join.
    fn teardown(&mut self) -> Vec<i16> {
        self.signals.stop.store(true, Ordering::Relaxed);
        self.child.kill().ok();
        let buf = self
            .reader
            .take()
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        self.child.wait().ok();
        buf
    }
}

/// Parse raw s16le PCM from `stdout` (`pw-record`'s pipe) until EOF, a stop
/// request, the max length or trailing silence, and return the samples read.
fn read_loop<P, R, M, S>(
    stdout: P,
    cfg: &Audio,
    signals: Signals,
    on_rms: R,
    on_max_length: M,
    on_silence: S,
) -> Vec<i16>
where
    P: Read,
    R: Fn(f32),
    M: FnOnce(),
    S: FnOnce(),
{
    let mut reader = BufReader::new(stdout);
    let mut chunk = [0u8; 8192];
    let mut leftover: Vec<u8> = Vec::new();

    let mut samples: Vec<i16> = Vec::with_capacity(cfg.rate as usize * 4);
    let window_len = cfg.rms_window();
    let max_samples = cfg.max_samples();
    let skip_samples = (u64::from(cfg.rate) * SKIP_MS / 1000) as usize;
    let gain = cfg.gain;

    // Speech-energy bookkeeping. A window above `silence_threshold` counts as
    // speech; `speech_seen` gates both the no-speech drop (a clip that never
    // crossed the threshold is silence) and arming the trailing-silence auto-stop
    // (so lead-in silence before the user starts talking is ignored).
    let silence_limit = cfg.silence_windows();
    let silence_threshold = cfg.silence_rms_threshold;
    let mut speech_seen = false;
    let mut silent_windows = 0usize;
    let mut hit_silence = false;

    let mut skipped = 0usize;
    let mut sq_sum = 0.0f64;
    let mut window_count = 0usize;
    let mut hit_max = false;

    'outer: loop {
        if signals.stop.load(Ordering::Relaxed) {
            break;
        }
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                warn!(error = %e, "capture read error");
                break;
            }
        };

        leftover.extend_from_slice(&chunk[..n]);
        let full = leftover.len() - (leftover.len() % 2);
        for pair in leftover[..full].as_chunks::<2>().0 {
            // Drop the stream-start transient.
            if skipped < skip_samples {
                skipped += 1;
                continue;
            }
            let sample = apply_gain(i16::from_le_bytes([pair[0], pair[1]]), gain);
            samples.push(sample);

            let norm = f64::from(sample) / 32768.0;
            sq_sum += norm * norm;
            window_count += 1;
            if window_count >= window_len {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "RMS of normalized samples lies in [0, 1]; f32 is plenty"
                )]
                let rms = ((sq_sum / window_count as f64).sqrt() as f32).clamp(0.0, 1.0);
                on_rms(rms);
                sq_sum = 0.0;
                window_count = 0;

                if rms > silence_threshold {
                    speech_seen = true;
                    silent_windows = 0;
                } else if speech_seen {
                    // Trailing silence after speech: arm the auto-stop if enabled.
                    silent_windows += 1;
                    if let Some(limit) = silence_limit
                        && silent_windows >= limit
                    {
                        hit_silence = true;
                        break 'outer;
                    }
                }
            }

            if samples.len() >= max_samples {
                hit_max = true;
                break 'outer;
            }
        }
        leftover.drain(..full);
    }

    signals.speech_heard.store(speech_seen, Ordering::Relaxed);

    if hit_max {
        signals.auto_stopped.store(true, Ordering::Relaxed);
        on_max_length();
    } else if hit_silence {
        debug!(silent_windows, "trailing-silence auto-stop");
        on_silence();
    }
    samples
}

/// Arguments for `pw-record`: headerless (`--raw`) s16 PCM on stdout, which the
/// reader parses as native little-endian. Without `--raw`, `PipeWire` 1.6 writes a
/// big-endian Sun AU stream to stdout instead. A non-empty `source` pins the
/// capture to that `PipeWire` node; empty follows the default source.
fn record_args(rate: u32, channels: u16, source: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if !source.is_empty() {
        args.extend(["--target".into(), source.into()]);
    }
    args.extend([
        "--raw".into(),
        "--rate".into(),
        rate.to_string(),
        "--channels".into(),
        channels.to_string(),
        "--format".into(),
        "s16".into(),
        "-".into(),
    ]);
    args
}

/// Apply a linear gain with saturation.
#[expect(
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    reason = "1.0 is an exact config value meaning 'no gain'; the result is clamped to i16 range before the cast"
)]
fn apply_gain(sample: i16, gain: f32) -> i16 {
    if gain == 1.0 {
        return sample;
    }
    (f32::from(sample) * gain).round().clamp(-32768.0, 32767.0) as i16
}

/// Peak-normalize toward [`NORM_TARGET`]. Only amplifies (quiet clips); never
/// attenuates, and leaves near-silent buffers untouched.
fn normalize_peak(mut buf: Vec<i16>) -> Vec<i16> {
    let peak = buf
        .iter()
        .map(|s| i32::from(s.unsigned_abs()))
        .max()
        .unwrap_or(0);
    if peak <= SILENCE_FLOOR {
        return buf;
    }
    let factor = NORM_TARGET / peak as f32;
    if factor <= 1.0 {
        return buf;
    }
    debug!(peak, factor, "peak-normalizing clip");
    for s in &mut buf {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "clamped to i16 range before the cast"
        )]
        let scaled = (f32::from(*s) * factor).round().clamp(-32768.0, 32767.0) as i16;
        *s = scaled;
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_args_request_raw_s16_on_stdout() {
        // Regression: without --raw, pw-record emits big-endian AU on stdout and
        // the little-endian reader turns speech into noise.
        let args = record_args(16000, 1, "");
        assert_eq!(
            args,
            [
                "--raw",
                "--rate",
                "16000",
                "--channels",
                "1",
                "--format",
                "s16",
                "-"
            ]
        );
    }

    #[test]
    fn record_args_target_the_configured_source() {
        let args = record_args(16000, 1, "podmic-mono");
        assert_eq!(args[..3], ["--target", "podmic-mono", "--raw"]);
    }

    /// The embedded default audio settings.
    fn default_audio() -> Audio {
        let cfg: crate::config::Config =
            toml::from_str(crate::config::default_config_toml()).expect("defaults parse");
        cfg.audio
    }

    /// `secs` of a loud square wave as `pw-record --raw` emits it.
    fn speech_pcm(rate: u32, secs: u32) -> Vec<u8> {
        (0..rate * secs)
            .flat_map(|i| if i % 32 < 16 { 8000_i16 } else { -8000 }.to_le_bytes())
            .collect()
    }

    #[test]
    fn reaching_the_max_length_keeps_what_was_captured() {
        // Regression (#15): the clip at the limit must survive for transcription.
        let mut cfg = default_audio();
        cfg.max_clip_secs = 0.5;
        cfg.silence_timeout_ms = 0;
        let signals = Signals::default();
        let fired = std::cell::Cell::new(false);
        let samples = read_loop(
            std::io::Cursor::new(speech_pcm(cfg.rate, 2)),
            &cfg,
            signals.clone(),
            |_| {},
            || fired.set(true),
            || panic!("no silence in a square wave"),
        );

        assert!(fired.get(), "on_max_length fires");
        assert_eq!(samples.len(), cfg.max_samples());
        assert!(signals.auto_stopped.load(Ordering::Relaxed));
        assert!(signals.speech_heard.load(Ordering::Relaxed));
    }

    #[test]
    fn a_clip_under_the_max_length_reads_to_eof() {
        let mut cfg = default_audio();
        cfg.silence_timeout_ms = 0;
        let signals = Signals::default();
        let samples = read_loop(
            std::io::Cursor::new(speech_pcm(cfg.rate, 1)),
            &cfg,
            signals.clone(),
            |_| {},
            || panic!("under the limit"),
            || panic!("no silence in a square wave"),
        );

        let skipped = (u64::from(cfg.rate) * SKIP_MS / 1000) as usize;
        assert_eq!(samples.len(), cfg.rate as usize - skipped);
        assert!(!signals.auto_stopped.load(Ordering::Relaxed));
    }

    #[test]
    fn gain_saturates() {
        assert_eq!(apply_gain(20000, 2.0), 32767);
        assert_eq!(apply_gain(-20000, 2.0), -32768);
        assert_eq!(apply_gain(100, 1.0), 100);
    }

    #[test]
    fn normalize_amplifies_quiet_only() {
        // Quiet clip gets amplified so its peak approaches the target.
        let out = normalize_peak(vec![0, 1000, -1000, 500]);
        let peak = out
            .iter()
            .map(|s| i32::from(s.unsigned_abs()))
            .max()
            .unwrap_or(0);
        assert!(peak > 30_000, "quiet clip should be amplified, peak={peak}");

        // A clip already at/above the target peak is left as-is (never attenuated).
        let loud = vec![0, 32600, -32600];
        assert_eq!(normalize_peak(loud.clone()), loud);

        // Near-silence is untouched.
        let silence = vec![0, 50, -40];
        assert_eq!(normalize_peak(silence.clone()), silence);
    }
}
