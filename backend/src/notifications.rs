use std::{
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex, OnceLock},
    time::Duration,
};

use crate::{
    error::AppError,
    models::{ChatSummary, TestNotificationResponse},
};

pub const DISABLE_NOTIFICATIONS_ENV: &str = "HARNESS_DISABLE_NOTIFICATIONS";
pub const CUSTOM_SOUND_FILENAME: &str = "notification_sound.wav";
pub const MAX_SOUND_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
const MAX_SOUND_DURATION_SECS: &str = "15";
const FFMPEG_CONVERT_TIMEOUT: Duration = Duration::from_secs(20);

const APP_USER_MODEL_ID: &str = "Harness2000.Desktop";
const APP_DISPLAY_NAME: &str = "Harness2000";
const MAX_TITLE_CHARS: usize = 72;
const MAX_PREVIEW_WORDS: usize = 8;
const MAX_PREVIEW_CHARS: usize = 96;
const WORKER_QUEUE_CAPACITY: usize = 32;
const SAMPLE_RATE: u32 = 44_100;

/// Payload forwarded from Windows Toast activation back into the Rust backend.
#[derive(Debug, Clone)]
pub struct ToastClickEvent {
    pub chat_id: String,
    pub root_chat_id: Option<String>,
    pub is_side_chat: bool,
    pub chat_title: String,
    pub urgent_alert_id: Option<String>,
}

type ClickHandler = Arc<dyn Fn(ToastClickEvent) + Send + Sync>;

static CLICK_HANDLER: OnceLock<Mutex<Option<ClickHandler>>> = OnceLock::new();

#[derive(Debug, Clone)]
struct NotificationJob {
    tag: String,
    title: String,
    body: String,
    chat_id: String,
    root_chat_id: Option<String>,
    is_side_chat: bool,
    show_toast: bool,
    play_sound: bool,
    sound_volume: u8,
    config_dir: PathBuf,
    urgent_alert_id: Option<String>,
    is_urgent: bool,
}

/// Non-blocking desktop notification + completion sound dispatcher.
#[derive(Clone, Default)]
pub struct NotificationService {
    sender: Arc<Mutex<Option<mpsc::SyncSender<NotificationJob>>>>,
}

impl NotificationService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the process-wide handler called whenever the user clicks a Windows toast.
    pub fn set_click_handler<F>(&self, handler: F)
    where
        F: Fn(ToastClickEvent) + Send + Sync + 'static,
    {
        let cell = CLICK_HANDLER.get_or_init(|| Mutex::new(None));
        *cell
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(handler));

        #[cfg(windows)]
        win_bridge::register_click_callback();
    }

    /// Returns true when OS notifications and sound playback must be suppressed (tests or env override).
    pub fn is_suppressed() -> bool {
        if cfg!(test) {
            return true;
        }
        std::env::var(DISABLE_NOTIFICATIONS_ENV)
            .ok()
            .map(|raw| {
                matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    }

    /// Dispatches a completion notification and/or sound for a finished user-facing chat.
    #[allow(clippy::too_many_arguments)]
    pub fn notify_completion(
        &self,
        config_dir: &Path,
        chat: &ChatSummary,
        response_content: &str,
        is_error: bool,
        show_toast: bool,
        play_sound: bool,
        sound_volume: u8,
    ) -> TestNotificationResponse {
        let effective_sound = play_sound && sound_volume > 0;
        if !show_toast && !effective_sound {
            return TestNotificationResponse {
                notified: false,
                sound_played: false,
                suppressed: false,
            };
        }

        let title = format_notification_title(chat);
        let body = format_response_preview(response_content, is_error);
        let tag = build_toast_tag(&chat.id);
        self.dispatch_job(NotificationJob {
            tag,
            title,
            body,
            chat_id: chat.id.clone(),
            root_chat_id: chat.root_chat_id.clone(),
            is_side_chat: chat.is_side_chat,
            show_toast,
            play_sound: effective_sound,
            sound_volume: sound_volume.min(100),
            config_dir: config_dir.to_path_buf(),
            urgent_alert_id: None,
            is_urgent: false,
        })
    }

    /// Dispatches a preview notification/sound from Settings -> General.
    pub fn notify_test(
        &self,
        config_dir: &Path,
        show_toast: bool,
        play_sound: bool,
        sound_volume: u8,
    ) -> TestNotificationResponse {
        let effective_sound = play_sound && sound_volume > 0;
        if !show_toast && !effective_sound {
            return TestNotificationResponse {
                notified: false,
                sound_played: false,
                suppressed: false,
            };
        }

        self.dispatch_job(NotificationJob {
            tag: "h2k-test".to_string(),
            title: "Harness2000".to_string(),
            body: "Completion notifications are ready.".to_string(),
            chat_id: String::new(),
            root_chat_id: None,
            is_side_chat: false,
            show_toast,
            play_sound: effective_sound,
            sound_volume: sound_volume.min(100),
            config_dir: config_dir.to_path_buf(),
            urgent_alert_id: None,
            is_urgent: false,
        })
    }

    /// Dispatches an urgent owner alert toast (scenario="alarm") + distinct urgent alert sound.
    #[allow(clippy::too_many_arguments)]
    pub fn notify_urgent(
        &self,
        config_dir: &Path,
        chat_id: &str,
        root_chat_id: Option<&str>,
        is_side_chat: bool,
        chat_title: &str,
        reason: &str,
        duration_secs: i64,
        alert_id: &str,
        sound_volume: u8,
    ) -> TestNotificationResponse {
        if Self::is_suppressed() {
            return TestNotificationResponse {
                notified: false,
                sound_played: false,
                suppressed: true,
            };
        }

        let title = format!("Urgent: {}", truncate_chars_clean(chat_title, 48));
        let body = format!(
            "{} ({})",
            truncate_chars_clean(&collapse_whitespace(reason), 140),
            format_duration_short(duration_secs)
        );
        let tag = build_urgent_toast_tag(alert_id);

        self.dispatch_job(NotificationJob {
            tag,
            title,
            body,
            chat_id: chat_id.to_string(),
            root_chat_id: root_chat_id.map(ToString::to_string),
            is_side_chat,
            show_toast: true,
            play_sound: true,
            sound_volume: sound_volume.clamp(70, 100),
            config_dir: config_dir.to_path_buf(),
            urgent_alert_id: Some(alert_id.to_string()),
            is_urgent: true,
        })
    }

    fn dispatch_job(&self, job: NotificationJob) -> TestNotificationResponse {
        if Self::is_suppressed() {
            return TestNotificationResponse {
                notified: false,
                sound_played: false,
                suppressed: true,
            };
        }

        let show_toast = job.show_toast;
        let play_sound = job.play_sound;
        let tx = self.ensure_worker();
        if let Err(err) = tx.try_send(job) {
            tracing::warn!(error = %err, "Dropped desktop notification job: worker queue full or closed");
            return TestNotificationResponse {
                notified: false,
                sound_played: false,
                suppressed: false,
            };
        }

        TestNotificationResponse {
            notified: show_toast,
            sound_played: play_sound,
            suppressed: false,
        }
    }

    fn ensure_worker(&self) -> mpsc::SyncSender<NotificationJob> {
        let mut guard = self
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = guard.as_ref() {
            return tx.clone();
        }

        let (tx, rx) = mpsc::sync_channel::<NotificationJob>(WORKER_QUEUE_CAPACITY);
        let spawn_res = std::thread::Builder::new()
            .name("harness-notify".to_string())
            .spawn(move || {
                // Owned exclusively by this worker; PlaySoundW(NULL, NULL, 0) runs before any drop/replace.
                let mut active_sound_buf: Option<Vec<u8>> = None;
                while let Ok(job) = rx.recv() {
                    execute_notification_job(&job, &mut active_sound_buf);
                }
                #[cfg(windows)]
                win_bridge::stop_sound();
                drop(active_sound_buf);
            });
        if let Err(err) = spawn_res {
            tracing::warn!(error = %err, "Failed to spawn desktop notification worker thread");
        }
        *guard = Some(tx.clone());
        tx
    }
}

/// Attempts to bring the existing Harness2000 browser tab to the foreground; if none exists, opens `fallback_url`.
pub fn focus_harness_browser_or_open(preferred_chat_title: &str, fallback_url: &str) {
    #[cfg(windows)]
    {
        if !win_bridge::focus_browser_tab(preferred_chat_title, APP_DISPLAY_NAME) {
            let _ = win_bridge::open_url(fallback_url);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (preferred_chat_title, fallback_url);
    }
}

/// Returns the on-disk path of the user's custom converted WAV sound inside `config_dir`.
pub fn custom_sound_wav_path(config_dir: &Path) -> PathBuf {
    config_dir.join(CUSTOM_SOUND_FILENAME)
}

/// Returns the active notification WAV bytes (custom sound if present and valid, otherwise the default chime).
pub fn load_notification_sound_wav(config_dir: &Path) -> Vec<u8> {
    let custom_path = custom_sound_wav_path(config_dir);
    if let Ok(bytes) = std::fs::read(&custom_path) {
        if is_valid_pcm16_wav(&bytes) {
            return bytes;
        }
    }
    completion_chime_wav().to_vec()
}

/// Converts an uploaded audio or video file (MP4, MP3, WAV, OGG, M4A, WEBM, FLAC, etc.) into
/// `config/notification_sound.wav` via `ffmpeg` (capped to 15s, 44.1kHz 16-bit stereo PCM).
pub async fn import_custom_sound(
    config_dir: &Path,
    original_filename: &str,
    bytes: &[u8],
) -> Result<String, AppError> {
    if bytes.is_empty() {
        return Err(AppError::BadRequest("Uploaded sound file is empty".into()));
    }
    if bytes.len() > MAX_SOUND_UPLOAD_BYTES {
        return Err(AppError::BadRequest(format!(
            "Sound file exceeds the {} MiB limit",
            MAX_SOUND_UPLOAD_BYTES / (1024 * 1024)
        )));
    }

    std::fs::create_dir_all(config_dir).map_err(|err| {
        AppError::Internal(format!(
            "Failed to create config directory '{}': {err}",
            config_dir.display()
        ))
    })?;

    let display_name = sanitize_display_filename(original_filename);
    let ext = Path::new(&display_name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 10 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("bin");

    let run_id = uuid::Uuid::new_v4();
    let tmp_in = config_dir.join(format!("notification_upload_{run_id}.{ext}"));
    let tmp_out = config_dir.join(format!("notification_sound_{run_id}.wav.tmp"));
    let final_path = custom_sound_wav_path(config_dir);

    std::fs::write(&tmp_in, bytes).map_err(|err| {
        AppError::Internal(format!("Failed to stage uploaded sound file: {err}"))
    })?;

    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-v",
        "error",
        "-i",
        &tmp_in.to_string_lossy(),
        "-vn",
        "-t",
        MAX_SOUND_DURATION_SECS,
        "-acodec",
        "pcm_s16le",
        "-ar",
        "44100",
        "-ac",
        "2",
        "-f",
        "wav",
        &tmp_out.to_string_lossy(),
    ]);

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output_res = tokio::time::timeout(FFMPEG_CONVERT_TIMEOUT, cmd.output()).await;
    let _ = std::fs::remove_file(&tmp_in);

    match output_res {
        Ok(Ok(out)) if out.status.success() => {
            let wav_bytes = std::fs::read(&tmp_out).map_err(|err| {
                let _ = std::fs::remove_file(&tmp_out);
                AppError::Internal(format!("Failed to read converted sound file: {err}"))
            })?;
            if !is_valid_pcm16_wav(&wav_bytes) || !wav_has_audio_data(&wav_bytes) {
                let _ = std::fs::remove_file(&tmp_out);
                return Err(AppError::BadRequest(
                    "Uploaded file does not contain an audio track".into(),
                ));
            }
            if let Err(err) = std::fs::rename(&tmp_out, &final_path) {
                let _ = std::fs::remove_file(&tmp_out);
                return Err(AppError::Internal(format!(
                    "Failed to save converted notification sound: {err}"
                )));
            }
            Ok(display_name)
        }
        Ok(Ok(out)) => {
            let _ = std::fs::remove_file(&tmp_out);
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                "Unsupported audio/video file or missing audio stream".to_string()
            } else {
                stderr.lines().next().unwrap_or(&stderr).to_string()
            };
            Err(AppError::BadRequest(format!(
                "Could not extract audio from '{display_name}': {detail}"
            )))
        }
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&tmp_out);
            if is_valid_pcm16_wav(bytes) && wav_has_audio_data(bytes) {
                std::fs::write(&tmp_out, bytes).map_err(|werr| {
                    AppError::Internal(format!("Failed to write WAV notification sound: {werr}"))
                })?;
                if let Err(rerr) = std::fs::rename(&tmp_out, &final_path) {
                    let _ = std::fs::remove_file(&tmp_out);
                    return Err(AppError::Internal(format!(
                        "Failed to save WAV notification sound: {rerr}"
                    )));
                }
                Ok(display_name)
            } else {
                Err(AppError::BadRequest(
                    "ffmpeg is required on PATH to convert non-WAV files (such as MP4/MP3)".into(),
                ))
            }
        }
        Ok(Err(err)) => {
            let _ = std::fs::remove_file(&tmp_out);
            Err(AppError::Internal(format!("Failed to run ffmpeg: {err}")))
        }
        Err(_) => {
            let _ = std::fs::remove_file(&tmp_out);
            Err(AppError::BadRequest(
                "Timed out converting uploaded sound file".into(),
            ))
        }
    }
}

/// Removes any saved custom notification WAV from `config_dir`.
pub fn remove_custom_sound(config_dir: &Path) -> std::io::Result<()> {
    let path = custom_sound_wav_path(config_dir);
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn sanitize_display_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>();
    let trimmed = base.trim();
    if trimmed.is_empty() {
        "custom_sound".to_string()
    } else {
        truncate_chars_clean(trimmed, 80)
    }
}

/// Formats the Windows toast heading from a chat summary.
pub fn format_notification_title(chat: &ChatSummary) -> String {
    let trimmed = collapse_whitespace(&chat.title);
    let base = if !trimmed.is_empty() {
        trimmed
    } else if chat.is_side_chat {
        match chat
            .agent_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(handle) if handle.starts_with('@') => handle.to_string(),
            Some(handle) => format!("@{handle}"),
            None => "Side Chat".to_string(),
        }
    } else {
        "New Chat".to_string()
    };
    truncate_chars_clean(&base, MAX_TITLE_CHARS)
}

/// Extracts the first few readable plain-text words from an assistant reply (or error summary).
pub fn format_response_preview(raw: &str, is_error: bool) -> String {
    let cleaned = strip_markdown_for_preview(raw);
    if cleaned.is_empty() {
        return if is_error {
            "Error: Turn failed".to_string()
        } else {
            "Finished".to_string()
        };
    }

    let preview = take_first_words(&cleaned, MAX_PREVIEW_WORDS, MAX_PREVIEW_CHARS);
    if !is_error {
        return preview;
    }

    if preview.to_ascii_lowercase().starts_with("error") {
        preview
    } else {
        truncate_chars_clean(&format!("Error: {preview}"), MAX_PREVIEW_CHARS)
    }
}

fn build_toast_tag(chat_id: &str) -> String {
    let compact: String = chat_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    if compact.is_empty() {
        "h2k-done".to_string()
    } else {
        format!("c-{compact}")
    }
}

fn build_urgent_toast_tag(alert_id: &str) -> String {
    let compact: String = alert_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    if compact.is_empty() {
        "u_urgent".to_string()
    } else {
        format!("u_{compact}")
    }
}

fn format_duration_short(duration_secs: i64) -> String {
    let secs = duration_secs.max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins} min")
        } else {
            format!("{mins}m {rem}s")
        }
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
    }
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t' {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn strip_markdown_for_preview(raw: &str) -> String {
    let mut normalized_lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            continue;
        }
        let mut s = trimmed;
        loop {
            let next = s
                .trim_start_matches('#')
                .trim_start_matches('>')
                .trim_start();
            let next = if let Some(rest) = next
                .strip_prefix("- ")
                .or_else(|| next.strip_prefix("* "))
                .or_else(|| next.strip_prefix("+ "))
            {
                rest.trim_start()
            } else {
                next
            };
            if next.len() == s.len() {
                break;
            }
            s = next;
        }
        if !s.is_empty() {
            normalized_lines.push(s);
        }
    }

    let joined = normalized_lines.join(" ");
    let without_links = strip_markdown_links(&joined);
    let mut plain = String::with_capacity(without_links.len());
    for ch in without_links.chars() {
        if matches!(ch, '`' | '*' | '~') {
            continue;
        }
        plain.push(ch);
    }
    collapse_whitespace(&plain)
}

fn strip_markdown_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let is_image = bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[';
        let bracket_start = if is_image { i + 1 } else { i };

        if bytes[bracket_start] == b'[' {
            if let Some(close_bracket_rel) = input[bracket_start + 1..].find(']') {
                let close_bracket = bracket_start + 1 + close_bracket_rel;
                if close_bracket + 1 < bytes.len() && bytes[close_bracket + 1] == b'(' {
                    if let Some(close_paren_rel) = input[close_bracket + 2..].find(')') {
                        let label = &input[bracket_start + 1..close_bracket];
                        out.push_str(label);
                        i = close_bracket + 2 + close_paren_rel + 1;
                        continue;
                    }
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn take_first_words(text: &str, max_words: usize, max_chars: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let mut truncated = words.len() > max_words;

    for (idx, word) in words.iter().take(max_words).enumerate() {
        let sep_len = usize::from(idx > 0);
        let word_chars = word.chars().count();
        let current_chars = out.chars().count();

        if current_chars + sep_len + word_chars > max_chars {
            truncated = true;
            if idx == 0 {
                out = truncate_chars_raw(word, max_chars.saturating_sub(1));
            }
            break;
        }
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }

    if truncated {
        let trimmed = out.trim_end_matches([',', ';', ':', '-', '—', '.']);
        if !trimmed.is_empty() {
            return format!("{trimmed}…");
        }
        return format!("{out}…");
    }
    out
}

fn truncate_chars_raw(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn truncate_chars_clean(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let prefix: String = s.chars().take(keep).collect();
    let trimmed = prefix.trim_end();
    format!("{trimmed}…")
}

/// Returns the cached full-scale built-in completion chime WAV buffer.
pub fn completion_chime_wav() -> &'static [u8] {
    static CHIME_WAV: OnceLock<Vec<u8>> = OnceLock::new();
    CHIME_WAV.get_or_init(build_completion_chime_wav).as_slice()
}

/// Synthesizes a clean, crisp 2-note ascending completion chime (G5 -> C6) at full scale (100% volume).
pub fn build_completion_chime_wav() -> Vec<u8> {
    let duration_secs = 0.44_f64;
    let num_samples = (SAMPLE_RATE as f64 * duration_secs) as usize;
    let data_bytes = (num_samples * 2) as u32;
    let riff_chunk_size = 36_u32 + data_bytes;

    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_chunk_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");

    // fmt subchunk (PCM, mono, 44100 Hz, 16-bit)
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());

    // data subchunk
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    // Full-scale overlapping 2-note chime: G5 (783.99 Hz) -> C6 (1046.50 Hz).
    // Scaled dynamically by `completion_sound_volume` (0..=100) before playback.
    const NOTES: &[(f64, f64, f64, f64)] = &[
        (0.00, 783.99, 12.5, 0.72),
        (0.105, 1046.50, 9.2, 0.80),
    ];

    let two_pi = std::f64::consts::TAU;
    for i in 0..num_samples {
        let t = i as f64 / SAMPLE_RATE as f64;
        let mut sample = 0.0_f64;

        for &(start, freq, decay, gain) in NOTES {
            if t < start {
                continue;
            }
            let dt = t - start;
            let attack = if dt < 0.006 {
                0.5 - 0.5 * (std::f64::consts::PI * dt / 0.006).cos()
            } else {
                1.0
            };
            let env = attack * (-decay * dt).exp();
            let fundamental = (two_pi * freq * dt).sin();
            let harmonic2 = 0.14 * (two_pi * freq * 2.0 * dt).sin() * (-decay * 1.4 * dt).exp();
            let harmonic3 = 0.04 * (two_pi * freq * 3.0 * dt).sin() * (-decay * 2.0 * dt).exp();
            sample += gain * env * (fundamental + harmonic2 + harmonic3);
        }

        let tail_start = duration_secs - 0.012;
        if t > tail_start {
            let tail_ratio = ((duration_secs - t) / 0.012).clamp(0.0, 1.0);
            sample *= tail_ratio;
        }

        let clamped = sample.clamp(-0.96, 0.96);
        let pcm = (clamped * i16::MAX as f64).round() as i16;
        wav.extend_from_slice(&pcm.to_le_bytes());
    }

    wav
}

/// Returns the cached full-scale built-in urgent alert WAV buffer.
pub fn urgent_alert_wav() -> &'static [u8] {
    static URGENT_WAV: OnceLock<Vec<u8>> = OnceLock::new();
    URGENT_WAV.get_or_init(build_urgent_alert_wav).as_slice()
}

/// Synthesizes a distinct double high-pitched urgent alert ping (A5 880 Hz -> D6 1174.66 Hz,
/// repeated twice over ~0.85s) in PCM16 44.1kHz mono format.
pub fn build_urgent_alert_wav() -> Vec<u8> {
    let duration_secs = 0.85_f64;
    let num_samples = (SAMPLE_RATE as f64 * duration_secs) as usize;
    let data_bytes = (num_samples * 2) as u32;
    let riff_chunk_size = 36_u32 + data_bytes;

    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_chunk_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");

    // fmt subchunk (PCM, mono, 44100 Hz, 16-bit)
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());

    // data subchunk
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    // Double urgent ping: 880 Hz -> 1174.66 Hz -> pause -> 880 Hz -> 1174.66 Hz.
    const NOTES: &[(f64, f64, f64, f64)] = &[
        (0.00, 880.00, 14.0, 0.78),
        (0.11, 1174.66, 11.5, 0.86),
        (0.42, 880.00, 14.0, 0.78),
        (0.53, 1174.66, 9.5, 0.88),
    ];

    let two_pi = std::f64::consts::TAU;
    for i in 0..num_samples {
        let t = i as f64 / SAMPLE_RATE as f64;
        let mut sample = 0.0_f64;

        for &(start, freq, decay, gain) in NOTES {
            if t < start {
                continue;
            }
            let dt = t - start;
            let attack = if dt < 0.004 {
                0.5 - 0.5 * (std::f64::consts::PI * dt / 0.004).cos()
            } else {
                1.0
            };
            let env = attack * (-decay * dt).exp();
            let fundamental = (two_pi * freq * dt).sin();
            let harmonic2 = 0.18 * (two_pi * freq * 2.0 * dt).sin() * (-decay * 1.3 * dt).exp();
            let harmonic3 = 0.06 * (two_pi * freq * 3.0 * dt).sin() * (-decay * 1.9 * dt).exp();
            sample += gain * env * (fundamental + harmonic2 + harmonic3);
        }

        let tail_start = duration_secs - 0.015;
        if t > tail_start {
            let tail_ratio = ((duration_secs - t) / 0.015).clamp(0.0, 1.0);
            sample *= tail_ratio;
        }

        let clamped = sample.clamp(-0.96, 0.96);
        let pcm = (clamped * i16::MAX as f64).round() as i16;
        wav.extend_from_slice(&pcm.to_le_bytes());
    }

    wav
}

/// Parses RIFF/WAVE subchunks and returns `(data_offset, data_len)` when the file is 16-bit PCM WAV.
fn find_pcm16_data_chunk(wav: &[u8]) -> Option<(usize, usize)> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }

    let mut cursor = 12;
    let mut is_pcm16 = false;
    let mut data_span: Option<(usize, usize)> = None;

    while cursor + 8 <= wav.len() {
        let chunk_id = &wav[cursor..cursor + 4];
        let chunk_size = u32::from_le_bytes([
            wav[cursor + 4],
            wav[cursor + 5],
            wav[cursor + 6],
            wav[cursor + 7],
        ]) as usize;
        let payload_start = cursor + 8;
        let payload_end = payload_start.saturating_add(chunk_size).min(wav.len());
        let actual_len = payload_end.saturating_sub(payload_start);

        if chunk_id == b"fmt " && actual_len >= 16 {
            let audio_format = u16::from_le_bytes([wav[payload_start], wav[payload_start + 1]]);
            let bits_per_sample =
                u16::from_le_bytes([wav[payload_start + 14], wav[payload_start + 15]]);
            is_pcm16 = audio_format == 1 && bits_per_sample == 16;
        } else if chunk_id == b"data" {
            data_span = Some((payload_start, actual_len));
        }

        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        cursor = payload_start.saturating_add(padded_size);
    }

    if is_pcm16 {
        data_span
    } else {
        None
    }
}

pub fn is_valid_pcm16_wav(wav: &[u8]) -> bool {
    find_pcm16_data_chunk(wav).is_some()
}

fn wav_has_audio_data(wav: &[u8]) -> bool {
    find_pcm16_data_chunk(wav).is_some_and(|(_, len)| len >= 2)
}

/// Scales a 16-bit PCM WAV buffer according to perceptual volume `0..=100`.
pub fn scale_pcm16_wav_volume(wav: &[u8], volume: u8) -> Option<Vec<u8>> {
    let (data_start, data_len) = find_pcm16_data_chunk(wav)?;
    if volume == 0 {
        return None;
    }
    let mut out = wav.to_vec();
    if volume >= 100 {
        return Some(out);
    }
    let gain = (f64::from(volume) / 100.0).powf(1.35);
    let end = (data_start + data_len).min(out.len());
    let sample_slice = &mut out[data_start..end];
    for pair in sample_slice.chunks_exact_mut(2) {
        let sample = i16::from_le_bytes([pair[0], pair[1]]) as f64;
        let scaled = (sample * gain).round().clamp(-32767.0, 32767.0) as i16;
        pair.copy_from_slice(&scaled.to_le_bytes());
    }
    Some(out)
}

#[cfg(windows)]
mod win_bridge {
    use std::ffi::{c_char, CStr, CString};

    use super::{ToastClickEvent, CLICK_HANDLER};

    type HarnessToastClickCallback = unsafe extern "C" fn(
        chat_id: *const c_char,
        root_chat_id: *const c_char,
        is_side_chat: i32,
        chat_title: *const c_char,
        urgent_alert_id: *const c_char,
    );

    extern "C" {
        fn harness_notify_set_click_callback(cb: HarnessToastClickCallback);

        fn harness_notify_show_toast(
            app_id: *const u16,
            display_name: *const u16,
            tag: *const u16,
            title: *const u16,
            body: *const u16,
            chat_id: *const c_char,
            root_chat_id: *const c_char,
            is_side_chat: i32,
            urgent_alert_id: *const c_char,
            is_urgent: i32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;

        fn harness_notify_focus_browser_tab(
            preferred_title_substr: *const u16,
            fallback_title_substr: *const u16,
        ) -> i32;

        fn harness_notify_open_url(url: *const u16) -> i32;
        fn harness_notify_stop_sound();
        fn harness_notify_play_wav_async(wav_bytes: *const u8, wav_len: usize) -> i32;
    }

    unsafe extern "C" fn toast_click_trampoline(
        chat_id: *const c_char,
        root_chat_id: *const c_char,
        is_side_chat: i32,
        chat_title: *const c_char,
        urgent_alert_id: *const c_char,
    ) {
        let _ = std::panic::catch_unwind(|| {
            let cid = if chat_id.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(chat_id) }
                    .to_string_lossy()
                    .into_owned()
            };
            let rcid = if root_chat_id.is_null() {
                None
            } else {
                let s = unsafe { CStr::from_ptr(root_chat_id) }
                    .to_string_lossy()
                    .into_owned();
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            };
            let title = if chat_title.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(chat_title) }
                    .to_string_lossy()
                    .into_owned()
            };
            let uid = if urgent_alert_id.is_null() {
                None
            } else {
                let s = unsafe { CStr::from_ptr(urgent_alert_id) }
                    .to_string_lossy()
                    .into_owned();
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            };
            if let Some(cell) = CLICK_HANDLER.get() {
                let handler = cell
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                if let Some(cb) = handler {
                    cb(ToastClickEvent {
                        chat_id: cid,
                        root_chat_id: rcid,
                        is_side_chat: is_side_chat != 0,
                        chat_title: title,
                        urgent_alert_id: uid,
                    });
                }
            }
        });
    }

    pub fn register_click_callback() {
        unsafe {
            harness_notify_set_click_callback(toast_click_trampoline);
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_toast(
        app_id: &str,
        display_name: &str,
        tag: &str,
        title: &str,
        body: &str,
        chat_id: &str,
        root_chat_id: Option<&str>,
        is_side_chat: bool,
        urgent_alert_id: Option<&str>,
        is_urgent: bool,
    ) -> Result<(), String> {
        let app_id_w = to_wide_null(app_id);
        let display_w = to_wide_null(display_name);
        let tag_w = to_wide_null(tag);
        let title_w = to_wide_null(title);
        let body_w = to_wide_null(body);
        let cid_c = CString::new(chat_id).unwrap_or_default();
        let rcid_c = root_chat_id.and_then(|s| CString::new(s).ok());
        let uid_c = urgent_alert_id.and_then(|s| CString::new(s).ok());
        let mut err_buf = [0_i8; 512];

        let rc = unsafe {
            harness_notify_show_toast(
                app_id_w.as_ptr(),
                display_w.as_ptr(),
                tag_w.as_ptr(),
                title_w.as_ptr(),
                body_w.as_ptr(),
                cid_c.as_ptr(),
                rcid_c
                    .as_ref()
                    .map_or(std::ptr::null(), |s| s.as_ptr()),
                i32::from(is_side_chat),
                uid_c
                    .as_ref()
                    .map_or(std::ptr::null(), |s| s.as_ptr()),
                i32::from(is_urgent),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if msg.is_empty() {
            format!("toast bridge returned error code {rc}")
        } else {
            msg
        })
    }

    pub fn focus_browser_tab(preferred_title: &str, fallback_title: &str) -> bool {
        let pref_w = to_wide_null(preferred_title);
        let fb_w = to_wide_null(fallback_title);
        unsafe { harness_notify_focus_browser_tab(pref_w.as_ptr(), fb_w.as_ptr()) != 0 }
    }

    pub fn open_url(url: &str) -> bool {
        let url_w = to_wide_null(url);
        unsafe { harness_notify_open_url(url_w.as_ptr()) != 0 }
    }

    pub fn stop_sound() {
        unsafe {
            harness_notify_stop_sound();
        }
    }

    pub fn play_wav_async(wav: &[u8]) -> bool {
        unsafe { harness_notify_play_wav_async(wav.as_ptr(), wav.len()) != 0 }
    }
}

fn execute_notification_job(job: &NotificationJob, active_sound_buf: &mut Option<Vec<u8>>) {
    #[cfg(windows)]
    {
        if job.play_sound && job.sound_volume > 0 {
            let scaled = if job.is_urgent {
                scale_pcm16_wav_volume(urgent_alert_wav(), job.sound_volume)
            } else {
                let base_wav = load_notification_sound_wav(&job.config_dir);
                scale_pcm16_wav_volume(&base_wav, job.sound_volume)
            };
            if let Some(scaled) = scaled {
                // Stop previous async playback synchronously before dropping/replacing the buffer.
                win_bridge::stop_sound();
                *active_sound_buf = Some(scaled);
                if let Some(buf) = active_sound_buf.as_deref() {
                    if !win_bridge::play_wav_async(buf) {
                        tracing::warn!("Failed to play completion notification sound via PlaySoundW");
                    }
                }
            }
        }
        if job.show_toast {
            if let Err(err) = win_bridge::show_toast(
                APP_USER_MODEL_ID,
                APP_DISPLAY_NAME,
                &job.tag,
                &job.title,
                &job.body,
                &job.chat_id,
                job.root_chat_id.as_deref(),
                job.is_side_chat,
                job.urgent_alert_id.as_deref(),
                job.is_urgent,
            ) {
                tracing::warn!(
                    title = %job.title,
                    error = %err,
                    "Failed to display Windows completion toast"
                );
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (job, active_sound_buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_chat(title: &str, is_side_chat: bool, agent_name: Option<&str>) -> ChatSummary {
        ChatSummary {
            id: "6930f50b-b852-4b3a-85b1-46ec7e81a1f1".to_string(),
            title: title.to_string(),
            project_id: None,
            provider_id: None,
            model: "test-model".to_string(),
            reasoning: crate::models::ReasoningLevel::Off,
            access_mode: crate::models::AccessMode::default(),
            status: "idle".to_string(),
            root_chat_id: None,
            parent_chat_id: None,
            agent_name: agent_name.map(ToString::to_string),
            agent_role: String::new(),
            read_only: false,
            can_spawn: true,
            can_create_chat: true,
            include_rules: true,
            rule_profile: None,
            rule_overrides: None,
            allowed_tools: None,
            denied_tools: None,
            enabled_mcp_servers: Vec::new(),
            spawned_on_root_seq: None,
            spawned_on_tool_call_id: None,
            is_side_chat,
            auto_delete_on_finish: false,
            no_tools: false,
            context_tokens: 0,
            pinned_at: None,
            created_at: "2026-11-22T00:00:00Z".to_string(),
            updated_at: "2026-11-22T00:00:00Z".to_string(),
        }
    }

    fn max_pcm_abs(wav: &[u8]) -> i32 {
        let (start, len) = find_pcm16_data_chunk(wav).expect("valid pcm16 wav");
        let mut max_abs = 0_i32;
        for chunk in wav[start..start + len].chunks_exact(2) {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]) as i32;
            max_abs = max_abs.max(s.abs());
        }
        max_abs
    }

    #[test]
    fn format_title_uses_chat_title_and_clean_fallbacks() {
        assert_eq!(
            format_notification_title(&sample_chat("  Оповещение о завершении  ", false, None)),
            "Оповещение о завершении"
        );
        assert_eq!(
            format_notification_title(&sample_chat("", false, None)),
            "New Chat"
        );
        assert_eq!(
            format_notification_title(&sample_chat("", true, Some("btw-7"))),
            "@btw-7"
        );
        assert_eq!(
            format_notification_title(&sample_chat("", true, None)),
            "Side Chat"
        );
    }

    #[test]
    fn format_preview_extracts_first_words_and_strips_markdown() {
        let raw = "## Done\n\nUpdated [SettingsModal.tsx](file:///C:/repo/SettingsModal.tsx) and **added** `notifications` for every chat in the workspace.";
        let preview = format_response_preview(raw, false);
        assert_eq!(
            preview,
            "Done Updated SettingsModal.tsx and added notifications for every…"
        );

        let cyrillic = "[P] Готово, добавил оповещения в Windows со звуком и переключателями в настройках проекта.";
        let cyr_preview = format_response_preview(cyrillic, false);
        assert_eq!(
            cyr_preview,
            "[P] Готово, добавил оповещения в Windows со звуком…"
        );

        assert_eq!(
            format_response_preview("All tests passed.", false),
            "All tests passed."
        );
        assert_eq!(format_response_preview("   \n```\n```  ", false), "Finished");
        assert_eq!(
            format_response_preview("429 Too Many Requests", true),
            "Error: 429 Too Many Requests"
        );
        assert_eq!(
            format_response_preview("Error: upstream disconnected", true),
            "Error: upstream disconnected"
        );
    }

    #[test]
    fn chime_wav_and_volume_scaling_work_including_list_chunks() {
        let wav = build_completion_chime_wav();
        assert!(is_valid_pcm16_wav(&wav));
        let full_peak = max_pcm_abs(&wav);
        assert!(full_peak > 20_000, "100% chime should be strong and clear");
        assert!(full_peak < i16::MAX as i32, "chime must not clip");

        assert!(scale_pcm16_wav_volume(&wav, 0).is_none());
        let half = scale_pcm16_wav_volume(&wav, 50).expect("50% wav");
        let half_peak = max_pcm_abs(&half);
        assert!(half_peak > 2000 && half_peak < full_peak);

        let quiet = scale_pcm16_wav_volume(&wav, 20).expect("20% wav");
        assert!(max_pcm_abs(&quiet) < half_peak);

        // Simulate ffmpeg-style WAV with an extra LIST chunk before data.
        let mut with_list = Vec::new();
        let list_payload = b"INFOISFT\x04\x00\x00\x00test";
        let data_bytes = &wav[44..];
        let total_riff = (4 + 24 + 8 + list_payload.len() + 8 + data_bytes.len()) as u32;
        with_list.extend_from_slice(b"RIFF");
        with_list.extend_from_slice(&total_riff.to_le_bytes());
        with_list.extend_from_slice(b"WAVE");
        with_list.extend_from_slice(&wav[12..36]);
        with_list.extend_from_slice(b"LIST");
        with_list.extend_from_slice(&(list_payload.len() as u32).to_le_bytes());
        with_list.extend_from_slice(list_payload);
        with_list.extend_from_slice(b"data");
        with_list.extend_from_slice(&(data_bytes.len() as u32).to_le_bytes());
        with_list.extend_from_slice(data_bytes);

        let scaled_list = scale_pcm16_wav_volume(&with_list, 50).expect("LIST chunk WAV scaled");
        assert_eq!(max_pcm_abs(&scaled_list), half_peak);
    }

    #[test]
    fn build_toast_tag_is_short_and_alphanumeric() {
        let tag = build_toast_tag("6930f50b-b852-4b3a-85b1-46ec7e81a1f1");
        assert!(tag.len() <= 16);
        assert_eq!(tag, "c-6930f50bb852");
    }

    #[test]
    fn urgent_alert_wav_has_valid_pcm_header() {
        let wav = urgent_alert_wav();
        assert!(wav.len() > 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert!(is_valid_pcm16_wav(wav));
        let peak = max_pcm_abs(wav);
        assert!(peak > 20_000, "urgent alert sound should be strong and distinct");
        assert!(peak < i16::MAX as i32, "urgent alert sound must not clip");
    }
}
