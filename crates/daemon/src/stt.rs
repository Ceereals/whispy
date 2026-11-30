//! whisper-server HTTP client.
//!
//! POSTs the captured audio to whisper-server's `/inference` endpoint as a
//! `multipart/form-data` WAV upload (`response_format=verbose_json`) and parses
//! the response into a [`Transcription`]: the transcript text plus the
//! per-segment confidence signals (`avg_logprob`, `no_speech_prob`) the filter
//! uses to reject hallucinations. The wire format itself is the shared
//! [`whispy_common::inference`] contract; this module adds transport and aggregation.

use std::fmt;
use std::io::Cursor;
use std::time::Duration;

use tracing::{debug, warn};
use whispy_common::inference::{self, BOUNDARY, Request, Response, SAMPLE_RATE};

/// Audio covered by one `stt.timeout_secs`; longer clips get proportionally more.
const TIMEOUT_AUDIO_SECS: usize = 30;

/// HTTP client for a running whisper-server instance.
pub struct SttClient {
    base_url: String,
    language: String,
    prompt: Option<String>,
    timeout_secs: u64,
    agent: ureq::Agent,
}

/// The result of transcribing one audio clip.
#[derive(Debug, Clone)]
pub struct Transcription {
    /// Transcript text with internal whitespace runs collapsed to single spaces.
    pub text: String,
    /// Mean of per-segment `avg_logprob` (0.0 if no segments).
    pub avg_logprob: f32,
    /// Max of per-segment `no_speech_prob`, i.e. the most "silence-like" segment (0.0 if none).
    pub no_speech_prob: f32,
    /// whisper's `detected_language`, if present.
    pub language: Option<String>,
}

/// Errors raised while talking to whisper-server.
#[derive(Debug)]
pub enum SttError {
    /// Transport failure or non-2xx HTTP status.
    Http(String),
    /// Response body was not valid `verbose_json`.
    Parse(String),
    /// WAV encoding of the input samples failed.
    Audio(String),
}

impl fmt::Display for SttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(msg) => write!(f, "whisper-server HTTP error: {msg}"),
            Self::Parse(msg) => write!(f, "failed to parse whisper-server response: {msg}"),
            Self::Audio(msg) => write!(f, "failed to encode audio: {msg}"),
        }
    }
}

impl std::error::Error for SttError {}

impl SttClient {
    /// Build from config (base URL = `http://host:port`).
    pub fn new(cfg: &crate::config::Stt, prompt: Option<String>) -> Self {
        let prompt = prompt.filter(|p| !p.trim().is_empty());
        Self {
            base_url: base_url(&cfg.host, cfg.port),
            language: cfg.language.clone(),
            prompt,
            timeout_secs: cfg.timeout_secs,
            // Non-2xx responses come back as `Ok` so the error body can be reported.
            // whisper-server is always local: never route audio through an
            // environment proxy (ureq 3 honors HTTP(S)_PROXY by default).
            // The timeout is set per request, sized to the clip.
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .proxy(None)
                .build()
                .into(),
        }
    }

    /// Transcribe 16 kHz mono signed-16-bit PCM. Encodes it to a WAV in memory and
    /// POSTs to whisper-server's `/inference` endpoint.
    pub fn transcribe(&self, samples: &[i16]) -> Result<Transcription, SttError> {
        let wav = encode_wav(samples)?;
        debug!(
            samples = samples.len(),
            wav_bytes = wav.len(),
            "encoded WAV for inference"
        );

        let request = Request {
            language: &self.language,
            prompt: self.prompt.as_deref(),
        };
        let body = inference::build_multipart(BOUNDARY, &request, &wav);
        let url = format!("{}{}", self.base_url, inference::PATH);

        let mut resp = self
            .agent
            .post(&url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .config()
            .timeout_global(Some(request_timeout(self.timeout_secs, samples.len())))
            .build()
            .send(&body[..])
            .map_err(|e| SttError::Http(format!("transport error contacting {url}: {e}")))?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let detail = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(SttError::Http(format!(
                "{url} returned status {code}: {detail}"
            )));
        }

        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| SttError::Http(format!("failed to read response body: {e}")))?;

        let parsed: Response =
            serde_json::from_str(&text).map_err(|e| SttError::Parse(e.to_string()))?;

        Ok(aggregate(parsed))
    }
}

/// How long one `/inference` request for `samples` may take: `timeout_secs`
/// for every started [`TIMEOUT_AUDIO_SECS`] of audio, so a long dictation isn't
/// cut off by a budget sized for a short one.
fn request_timeout(timeout_secs: u64, samples: usize) -> Duration {
    let per_slice = SAMPLE_RATE as usize * TIMEOUT_AUDIO_SECS;
    let slices = samples.div_ceil(per_slice).max(1);
    Duration::from_secs(timeout_secs.saturating_mul(slices as u64))
}

/// `http://host:port`, bracketing an IPv6 literal host (`[::1]`).
fn base_url(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// Encode signed-16-bit mono PCM at [`SAMPLE_RATE`] into an in-memory WAV file.
fn encode_wav(samples: &[i16]) -> Result<Vec<u8>, SttError> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer =
            hound::WavWriter::new(&mut cursor, spec).map_err(|e| SttError::Audio(e.to_string()))?;
        for &sample in samples {
            writer
                .write_sample(sample)
                .map_err(|e| SttError::Audio(e.to_string()))?;
        }
        writer
            .finalize()
            .map_err(|e| SttError::Audio(e.to_string()))?;
    }
    Ok(cursor.into_inner())
}

/// Collapse the raw response into the aggregate confidence signals the filter uses.
fn aggregate(resp: Response) -> Transcription {
    let avg_logprob = if resp.segments.is_empty() {
        0.0
    } else {
        let sum: f32 = resp.segments.iter().map(|s| s.avg_logprob).sum();
        sum / resp.segments.len() as f32
    };

    let no_speech_prob = resp
        .segments
        .iter()
        .map(|s| s.no_speech_prob)
        .fold(0.0_f32, f32::max);

    if resp.segments.is_empty() {
        warn!("whisper-server returned no segments");
    }

    Transcription {
        text: normalize_whitespace(&resp.text),
        avg_logprob,
        no_speech_prob,
        language: resp.detected_language,
    }
}

/// Collapse internal whitespace runs into single spaces and trim the ends.
///
/// whisper-server's `verbose_json` `text` field joins per-segment text with
/// newlines, so a multi-segment clip arrives with embedded `\n`. Dictation
/// output should be a single flowing line, so we fold every whitespace run
/// (newlines, tabs, repeated spaces) down to one space.
fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use whispy_common::inference::Segment;

    #[test]
    fn base_url_brackets_ipv6_hosts() {
        assert_eq!(base_url("127.0.0.1", 8181), "http://127.0.0.1:8181");
        assert_eq!(base_url("localhost", 8181), "http://localhost:8181");
        assert_eq!(base_url("::1", 8181), "http://[::1]:8181");
        assert_eq!(base_url("[::1]", 8181), "http://[::1]:8181");
    }

    #[test]
    fn request_timeout_grows_with_the_clip() {
        let secs =
            |audio_secs: usize| request_timeout(30, audio_secs * SAMPLE_RATE as usize).as_secs();
        assert_eq!(request_timeout(30, 0).as_secs(), 30);
        assert_eq!(secs(5), 30);
        assert_eq!(secs(30), 30);
        assert_eq!(secs(31), 60);
        assert_eq!(secs(300), 300);
    }

    #[test]
    fn encodes_riff_wav() {
        let samples = [0_i16, 1000, -1000, 32767, -32768];
        let wav = encode_wav(&samples).expect("WAV encoding must succeed");
        assert_eq!(&wav[0..4], b"RIFF", "WAV must start with RIFF magic");
        assert_eq!(&wav[8..12], b"WAVE", "RIFF type must be WAVE");
    }

    #[test]
    fn aggregates_empty_segments_to_zero() {
        let resp = Response {
            text: "  hello world  ".to_string(),
            segments: Vec::new(),
            detected_language: Some("en".to_string()),
        };
        let t = aggregate(resp);
        assert_eq!(t.text, "hello world");
        assert!(t.avg_logprob.abs() < f32::EPSILON);
        assert!(t.no_speech_prob.abs() < f32::EPSILON);
        assert_eq!(t.language.as_deref(), Some("en"));
    }

    #[test]
    fn collapses_internal_newlines_and_whitespace() {
        let resp = Response {
            text: "primo segmento\n secondo segmento\nterzo".to_string(),
            segments: vec![Segment {
                avg_logprob: -0.2,
                no_speech_prob: 0.1,
                ..Segment::default()
            }],
            detected_language: None,
        };
        let t = aggregate(resp);
        assert_eq!(t.text, "primo segmento secondo segmento terzo");
    }

    #[test]
    fn aggregates_mean_and_max() {
        let resp = Response {
            text: "x".to_string(),
            segments: vec![
                Segment {
                    avg_logprob: -0.2,
                    no_speech_prob: 0.1,
                    ..Segment::default()
                },
                Segment {
                    avg_logprob: -0.4,
                    no_speech_prob: 0.9,
                    ..Segment::default()
                },
            ],
            detected_language: None,
        };
        let t = aggregate(resp);
        assert!((t.avg_logprob - -0.3).abs() < 1e-6);
        assert!((t.no_speech_prob - 0.9).abs() < 1e-6);
    }

    /// Serve one canned HTTP response on a loopback port and return a client
    /// pointed at it, so the ureq request/response handling runs for real.
    fn client_for(status: &str, body: &'static str) -> SttClient {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            // Drain the request (headers + multipart body) before answering.
            let mut buf = vec![0u8; 64 * 1024];
            let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
            while matches!(conn.read(&mut buf), Ok(n) if n > 0) {}
            let _ = conn.write_all(head.as_bytes());
            let _ = conn.write_all(body.as_bytes());
        });

        let mut cfg: crate::config::Config =
            toml::from_str(crate::config::default_config_toml()).expect("defaults parse");
        cfg.stt.host = "127.0.0.1".to_string();
        cfg.stt.port = port;
        cfg.stt.timeout_secs = 5;
        SttClient::new(&cfg.stt, None)
    }

    #[test]
    fn transcribe_parses_a_successful_response() {
        let client = client_for(
            "200 OK",
            r#"{"text":" ciao mondo ","segments":[],"detected_language":"it"}"#,
        );
        let t = client.transcribe(&[0_i16; 160]).expect("transcription");
        assert_eq!(t.text, "ciao mondo");
        assert_eq!(t.language.as_deref(), Some("it"));
    }

    #[test]
    fn transcribe_reports_status_and_body_on_server_error() {
        let client = client_for(
            "500 Internal Server Error",
            r#"{"error":"model not loaded"}"#,
        );
        match client.transcribe(&[0_i16; 160]) {
            Err(SttError::Http(msg)) => {
                assert!(msg.contains("status 500"), "{msg}");
                assert!(msg.contains("model not loaded"), "{msg}");
            }
            other => panic!("expected Http error, got {other:?}"),
        }
    }
}
