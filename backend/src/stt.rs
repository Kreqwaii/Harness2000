use std::{
    ffi::CStr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
pub const MIN_VALID_AUDIO_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize) / 5;
pub const MIN_SPEECH_RMS_THRESHOLD: f32 = 0.0045;

const TEXT_BUFFER_CAP: usize = 64 * 1024;
const ERROR_BUFFER_CAP: usize = 2048;
const WHISPER_DLL_FILENAME: &str = "whisper.dll";
const RESUME_STATE_FILENAME: &str = "stt_resume_state.json";
const RESUME_AUDIO_FILENAME: &str = "stt_resume_audio.f32";
const LAST_RECORDING_WAV_FILENAME: &str = "LastRecording.wav";
const RESUME_STATE_MAX_AGE_MS: u64 = 60_000;
const MAX_RESUME_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize) * 900;

const WAV_FORMAT_PCM: u16 = 1;
const WAV_FORMAT_IEEE_FLOAT: u16 = 3;
const WAV_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct SttStatusInfo {
    available: bool,
    model_loaded: bool,
    recording: bool,
    recording_ms: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct SttTranscribeOutput {
    duration_ms: u64,
    rms: f32,
}

extern "C" {
    fn SttInitialize(
        whisper_dll_path: *const u16,
        model_path: *const u16,
        wav_dump_dir: *const u16,
        use_gpu: bool,
        err_buf: *mut u8,
        err_cap: usize,
    ) -> bool;

    #[allow(dead_code)]
    fn SttShutdown();

    fn SttGetStatus(out_status: *mut SttStatusInfo, err_buf: *mut u8, err_cap: usize);

    fn SttStartRecording(err_buf: *mut u8, err_cap: usize) -> bool;

    #[allow(dead_code)]
    fn SttStopAndTranscribe(
        out_text: *mut u8,
        out_text_cap: usize,
        out_metrics: *mut SttTranscribeOutput,
        err_buf: *mut u8,
        err_cap: usize,
    ) -> bool;

    fn SttStopAndTakeSamples(
        out_samples: *mut *mut f32,
        out_count: *mut usize,
        err_buf: *mut u8,
        err_cap: usize,
    ) -> bool;

    fn SttFreeSamples(samples: *mut f32);

    fn SttCancelRecording(err_buf: *mut u8, err_cap: usize) -> bool;

    fn SttTranscribeSamples(
        samples: *const f32,
        sample_count: usize,
        out_text: *mut u8,
        out_text_cap: usize,
        out_metrics: *mut SttTranscribeOutput,
        err_buf: *mut u8,
        err_cap: usize,
    ) -> bool;

    fn SttComputeRms(samples: *const f32, sample_count: usize) -> f32;

    fn SttCleanAndFilterTranscript(raw_utf8: *const u8, out_text: *mut u8, out_text_cap: usize);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttStatusResponse {
    pub available: bool,
    pub model_loaded: bool,
    pub recording: bool,
    pub recording_ms: u64,
    #[serde(default)]
    pub owner_key: Option<String>,
    #[serde(default)]
    pub transcribing: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttTranscriptionResult {
    pub text: String,
    pub duration_ms: u64,
    pub rms: f32,
}

#[derive(Debug, Default)]
struct SttRecordingSession {
    owner_key: Option<String>,
    carried_samples: Vec<f32>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SttResumeMetadata {
    owner_key: Option<String>,
    sample_count: usize,
    saved_at_unix_ms: u64,
}

#[derive(Debug)]
struct SttPaths {
    whisper_bin_dir: PathBuf,
    whisper_model_path: PathBuf,
    wav_dump_dir: PathBuf,
}

#[derive(Clone)]
pub struct SttService {
    paths: Arc<Mutex<SttPaths>>,
    init_mutex: Arc<Mutex<()>>,
    model_loaded: Arc<AtomicBool>,
    active_recording: Arc<AtomicBool>,
    transcribing: Arc<AtomicBool>,
    session: Arc<Mutex<SttRecordingSession>>,
    last_error: Arc<Mutex<Option<String>>>,
}

struct AtomicFlagResetGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for AtomicFlagResetGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

impl SttService {
    pub fn new(
        whisper_bin_dir: PathBuf,
        whisper_model_path: PathBuf,
        wav_dump_dir: PathBuf,
    ) -> Self {
        Self {
            paths: Arc::new(Mutex::new(SttPaths {
                whisper_bin_dir,
                whisper_model_path,
                wav_dump_dir,
            })),
            init_mutex: Arc::new(Mutex::new(())),
            model_loaded: Arc::new(AtomicBool::new(false)),
            active_recording: Arc::new(AtomicBool::new(false)),
            transcribing: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(SttRecordingSession::default())),
            last_error: Arc::new(Mutex::new(None)),
        }
    }

    /// Lock-free check used by idle restart gating so backend never auto-restarts mid-speech.
    pub fn is_recording_or_transcribing(&self) -> bool {
        self.active_recording.load(Ordering::Acquire) || self.transcribing.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_test_recording_active(&self, active: bool) {
        self.active_recording.store(active, Ordering::Release);
    }

    pub fn spawn_preload(&self) {
        let svc = self.clone();
        tokio::task::spawn_blocking(move || {
            let start = Instant::now();
            match svc.ensure_initialized_blocking() {
                Ok(()) => {
                    tracing::info!(
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "Preloaded Whisper STT engine on GPU"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        error = %err,
                        "Whisper STT preload did not complete at startup"
                    );
                }
            }
        });
    }

    pub fn status(&self) -> SttStatusResponse {
        let mut raw_status = SttStatusInfo::default();
        let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];
        unsafe {
            SttGetStatus(&mut raw_status, err_buf.as_mut_ptr(), err_buf.len());
        }
        let native_err = c_buf_to_string(&err_buf);
        self.active_recording
            .store(raw_status.recording, Ordering::Release);

        let model_loaded = self.model_loaded.load(Ordering::Acquire);
        let transcribing = self.transcribing.load(Ordering::Acquire);
        let files_exist = self.validate_whisper_files().is_ok();

        let (owner_key, carried_ms) = {
            let guard = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prior_ms =
                ((guard.carried_samples.len() as u64) * 1000) / (TARGET_SAMPLE_RATE as u64);
            (
                if raw_status.recording || transcribing {
                    guard.owner_key.clone()
                } else {
                    None
                },
                if raw_status.recording { prior_ms } else { 0 },
            )
        };

        let stored_err = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        let error = stored_err.or_else(|| {
            if !native_err.is_empty() {
                Some(native_err)
            } else if !model_loaded && !files_exist {
                self.validate_whisper_files().err()
            } else {
                None
            }
        });

        SttStatusResponse {
            available: model_loaded || (files_exist && error.is_none()),
            model_loaded,
            recording: raw_status.recording,
            recording_ms: carried_ms.saturating_add(raw_status.recording_ms),
            owner_key,
            transcribing,
            error,
        }
    }

    pub async fn start_recording(&self, owner_key: Option<String>) -> Result<(), AppError> {
        let svc = self.clone();
        let normalized_owner = normalize_owner_key(owner_key);
        tokio::task::spawn_blocking(move || {
            if !svc.model_loaded.load(Ordering::Acquire) {
                svc.validate_whisper_files().map_err(|msg| {
                    svc.set_last_error(Some(msg.clone()));
                    AppError::Internal(msg)
                })?;
                if tokio::runtime::Handle::try_current().is_ok() {
                    svc.spawn_preload();
                }
            }

            let mut raw_status = SttStatusInfo::default();
            let mut status_err = vec![0u8; ERROR_BUFFER_CAP];
            unsafe {
                SttGetStatus(&mut raw_status, status_err.as_mut_ptr(), status_err.len());
            }
            if raw_status.recording {
                svc.active_recording.store(true, Ordering::Release);
                if normalized_owner.is_some() {
                    let mut guard = svc
                        .session
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.owner_key = normalized_owner;
                }
                return Ok(());
            }

            let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];
            let ok = unsafe { SttStartRecording(err_buf.as_mut_ptr(), err_buf.len()) };
            if !ok {
                let msg = non_empty_or(
                    c_buf_to_string(&err_buf),
                    "Failed to start microphone recording",
                );
                svc.set_last_error(Some(msg.clone()));
                return Err(AppError::Internal(msg));
            }

            {
                let mut guard = svc
                    .session
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.owner_key = normalized_owner;
                guard.carried_samples.clear();
            }
            svc.active_recording.store(true, Ordering::Release);
            svc.set_last_error(None);
            Ok(())
        })
        .await
        .map_err(|err| AppError::Internal(format!("STT start task failed: {err}")))?
    }

    pub async fn stop_and_transcribe(&self) -> Result<SttTranscriptionResult, AppError> {
        let svc = self.clone();
        tokio::task::spawn_blocking(move || {
            svc.transcribing.store(true, Ordering::Release);
            let _transcribing_guard = AtomicFlagResetGuard {
                flag: Arc::clone(&svc.transcribing),
            };

            let live_samples = match stop_and_take_native_samples() {
                Ok(samples) => {
                    svc.active_recording.store(false, Ordering::Release);
                    samples
                }
                Err(msg) => {
                    // Sync active_recording with native capture state so an error never leaves idle restart permanently blocked.
                    let mut raw_status = SttStatusInfo::default();
                    let mut status_err = vec![0u8; ERROR_BUFFER_CAP];
                    unsafe {
                        SttGetStatus(&mut raw_status, status_err.as_mut_ptr(), status_err.len());
                    }
                    svc.active_recording
                        .store(raw_status.recording, Ordering::Release);
                    svc.set_last_error(Some(msg.clone()));
                    return Err(AppError::Internal(msg));
                }
            };

            let carried_samples = {
                let mut guard = svc
                    .session
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.owner_key = None;
                std::mem::take(&mut guard.carried_samples)
            };

            let mut combined = carried_samples;
            combined.extend_from_slice(&live_samples);
            if combined.len() > MAX_RESUME_SAMPLES {
                combined.truncate(MAX_RESUME_SAMPLES);
            }

            if !combined.is_empty() {
                let dump_dir = {
                    let guard = svc
                        .paths
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.wav_dump_dir.clone()
                };
                if std::fs::create_dir_all(&dump_dir).is_ok() {
                    let wav_bytes = encode_wav_16k_mono_pcm16(&combined);
                    let _ = std::fs::write(dump_dir.join(LAST_RECORDING_WAV_FILENAME), wav_bytes);
                }
            }

            svc.ensure_initialized_blocking()
                .map_err(AppError::Internal)?;

            let mut text_buf = vec![0u8; TEXT_BUFFER_CAP];
            let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];
            let mut metrics = SttTranscribeOutput::default();
            let start = Instant::now();

            let sample_ptr = if combined.is_empty() {
                std::ptr::null()
            } else {
                combined.as_ptr()
            };

            let ok = unsafe {
                SttTranscribeSamples(
                    sample_ptr,
                    combined.len(),
                    text_buf.as_mut_ptr(),
                    text_buf.len(),
                    &mut metrics,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };

            if !ok {
                let msg = non_empty_or(
                    c_buf_to_string(&err_buf),
                    "Failed to stop recording and transcribe audio",
                );
                svc.set_last_error(Some(msg.clone()));
                return Err(AppError::Internal(msg));
            }

            let text = c_buf_to_string(&text_buf);
            tracing::info!(
                infer_ms = start.elapsed().as_millis() as u64,
                duration_ms = metrics.duration_ms,
                rms = metrics.rms,
                chars = text.chars().count(),
                "Completed microphone STT transcription"
            );

            Ok(SttTranscriptionResult {
                text,
                duration_ms: metrics.duration_ms,
                rms: metrics.rms,
            })
        })
        .await
        .map_err(|err| AppError::Internal(format!("STT stop task failed: {err}")))?
    }

    pub async fn cancel_recording(&self) -> Result<(), AppError> {
        let svc = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];
            let ok = unsafe { SttCancelRecording(err_buf.as_mut_ptr(), err_buf.len()) };
            svc.active_recording.store(false, Ordering::Release);
            {
                let mut guard = svc
                    .session
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.owner_key = None;
                guard.carried_samples.clear();
            }
            svc.cleanup_resume_files();
            if !ok {
                let msg = non_empty_or(c_buf_to_string(&err_buf), "Failed to cancel recording");
                return Err(AppError::Internal(msg));
            }
            Ok(())
        })
        .await
        .map_err(|err| AppError::Internal(format!("STT cancel task failed: {err}")))?
    }

    /// Saves an active native microphone recording to disk right before a graceful backend restart
    /// so the newly spawned process can seamlessly resume capturing and merge both segments.
    pub fn suspend_recording_to_disk(&self) -> Result<bool, AppError> {
        let mut raw_status = SttStatusInfo::default();
        let mut status_err = vec![0u8; ERROR_BUFFER_CAP];
        unsafe {
            SttGetStatus(&mut raw_status, status_err.as_mut_ptr(), status_err.len());
        }
        if !raw_status.recording {
            return Ok(false);
        }

        let live_samples = stop_and_take_native_samples().map_err(AppError::Internal)?;
        self.active_recording.store(false, Ordering::Release);

        let (owner_key, mut merged_samples) = {
            let mut guard = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.owner_key.clone(),
                std::mem::take(&mut guard.carried_samples),
            )
        };
        merged_samples.extend_from_slice(&live_samples);
        if merged_samples.len() > MAX_RESUME_SAMPLES {
            merged_samples.truncate(MAX_RESUME_SAMPLES);
        }

        let dump_dir = self.wav_dump_dir();
        write_resume_snapshot(&dump_dir, owner_key.as_deref(), &merged_samples)
            .map_err(AppError::Internal)?;

        tracing::info!(
            samples = merged_samples.len(),
            duration_ms = ((merged_samples.len() as u64) * 1000) / (TARGET_SAMPLE_RATE as u64),
            owner_key = ?owner_key,
            "[STT] Suspended active microphone recording to disk for graceful restart"
        );
        Ok(true)
    }

    /// Restores a recently suspended recording after a graceful backend restart and immediately
    /// resumes WASAPI capture (without waiting for Whisper GPU preload).
    pub fn restore_interrupted_recording(&self) -> bool {
        let dump_dir = self.wav_dump_dir();
        let Some((owner_key, carried_samples)) = take_fresh_resume_snapshot(&dump_dir) else {
            return false;
        };

        let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];
        let ok = unsafe { SttStartRecording(err_buf.as_mut_ptr(), err_buf.len()) };
        if !ok {
            let msg = non_empty_or(
                c_buf_to_string(&err_buf),
                "Failed to resume microphone recording after restart",
            );
            tracing::warn!(error = %msg, "[STT] Could not resume microphone after restart");
            self.set_last_error(Some(msg));
            return false;
        }

        let carried_ms = ((carried_samples.len() as u64) * 1000) / (TARGET_SAMPLE_RATE as u64);
        {
            let mut guard = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.owner_key = owner_key.clone();
            guard.carried_samples = carried_samples;
        }
        self.active_recording.store(true, Ordering::Release);
        self.set_last_error(None);
        tracing::info!(
            carried_ms,
            owner_key = ?owner_key,
            "[STT] Resumed microphone recording seamlessly after backend restart"
        );
        true
    }

    fn wav_dump_dir(&self) -> PathBuf {
        self.paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .wav_dump_dir
            .clone()
    }

    fn cleanup_resume_files(&self) {
        let dir = self.wav_dump_dir();
        let _ = std::fs::remove_file(dir.join(RESUME_STATE_FILENAME));
        let _ = std::fs::remove_file(dir.join(RESUME_AUDIO_FILENAME));
    }

    fn validate_whisper_files(&self) -> Result<(), String> {
        let guard = self
            .paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dll_path = guard.whisper_bin_dir.join(WHISPER_DLL_FILENAME);
        if !dll_path.is_file() {
            return Err(format!("Whisper DLL not found at {}", dll_path.display()));
        }
        if !guard.whisper_model_path.is_file() {
            return Err(format!(
                "Whisper model not found at {}",
                guard.whisper_model_path.display()
            ));
        }
        Ok(())
    }

    pub async fn transcribe_samples(
        &self,
        samples: Vec<f32>,
    ) -> Result<SttTranscriptionResult, AppError> {
        let svc = self.clone();
        tokio::task::spawn_blocking(move || {
            svc.ensure_initialized_blocking()
                .map_err(AppError::Internal)?;

            let mut text_buf = vec![0u8; TEXT_BUFFER_CAP];
            let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];
            let mut metrics = SttTranscribeOutput::default();
            let start = Instant::now();

            let sample_ptr = if samples.is_empty() {
                std::ptr::null()
            } else {
                samples.as_ptr()
            };

            let ok = unsafe {
                SttTranscribeSamples(
                    sample_ptr,
                    samples.len(),
                    text_buf.as_mut_ptr(),
                    text_buf.len(),
                    &mut metrics,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };

            if !ok {
                let msg = non_empty_or(c_buf_to_string(&err_buf), "Failed to transcribe samples");
                svc.set_last_error(Some(msg.clone()));
                return Err(AppError::Internal(msg));
            }

            let text = c_buf_to_string(&text_buf);
            tracing::info!(
                infer_ms = start.elapsed().as_millis() as u64,
                duration_ms = metrics.duration_ms,
                rms = metrics.rms,
                chars = text.chars().count(),
                "Completed direct buffer STT transcription"
            );

            Ok(SttTranscriptionResult {
                text,
                duration_ms: metrics.duration_ms,
                rms: metrics.rms,
            })
        })
        .await
        .map_err(|err| AppError::Internal(format!("STT transcribe task failed: {err}")))?
    }

    fn ensure_initialized_blocking(&self) -> Result<(), String> {
        if self.model_loaded.load(Ordering::Acquire) {
            return Ok(());
        }

        let _init_guard = self
            .init_mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if self.model_loaded.load(Ordering::Acquire) {
            return Ok(());
        }

        let (dll_path, model_path, wav_dump_dir) = {
            let guard = self
                .paths
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.whisper_bin_dir.join(WHISPER_DLL_FILENAME),
                guard.whisper_model_path.clone(),
                guard.wav_dump_dir.clone(),
            )
        };

        let _ = std::fs::create_dir_all(&wav_dump_dir);

        let dll_wide = path_to_wide_null(&dll_path);
        let model_wide = path_to_wide_null(&model_path);
        let dump_wide = path_to_wide_null(&wav_dump_dir);
        let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];

        let ok = unsafe {
            SttInitialize(
                dll_wide.as_ptr(),
                model_wide.as_ptr(),
                dump_wide.as_ptr(),
                true,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if !ok {
            let msg = non_empty_or(
                c_buf_to_string(&err_buf),
                "Failed to initialize Whisper STT engine",
            );
            self.set_last_error(Some(msg.clone()));
            return Err(msg);
        }

        self.model_loaded.store(true, Ordering::Release);
        self.set_last_error(None);
        Ok(())
    }

    fn set_last_error(&self, err: Option<String>) {
        let mut guard = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = err;
    }
}

pub fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    unsafe { SttComputeRms(samples.as_ptr(), samples.len()) }
}

pub fn clean_and_filter_transcript(raw_text: &str) -> String {
    let mut raw_bytes = raw_text.as_bytes().to_vec();
    raw_bytes.push(0);
    let mut out_buf = vec![0u8; TEXT_BUFFER_CAP];
    unsafe {
        SttCleanAndFilterTranscript(raw_bytes.as_ptr(), out_buf.as_mut_ptr(), out_buf.len());
    }
    c_buf_to_string(&out_buf)
}

pub fn decode_wav_base64_to_16k_mono_f32(encoded: &str) -> Result<Vec<f32>, String> {
    let trimmed = encoded.trim();
    let payload = match trimmed.find(";base64,") {
        Some(idx) if trimmed.starts_with("data:") => &trimmed[idx + 8..],
        _ => trimmed,
    };

    let bytes = BASE64_STANDARD
        .decode(payload)
        .map_err(|err| format!("Invalid base64 WAV payload: {err}"))?;
    decode_wav_to_16k_mono_f32(&bytes)
}

pub fn decode_wav_to_16k_mono_f32(bytes: &[u8]) -> Result<Vec<f32>, String> {
    if bytes.len() < 44 {
        return Err("WAV buffer is shorter than 44-byte RIFF header".to_string());
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("Invalid WAV header: missing RIFF/WAVE signature".to_string());
    }

    let mut pos = 12usize;
    let mut format_tag = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;

        let available = bytes.len().saturating_sub(pos);
        let actual_size = chunk_size.min(available);
        let chunk_data = &bytes[pos..pos + actual_size];

        if chunk_id == b"fmt " {
            if chunk_data.len() < 16 {
                return Err("WAV fmt chunk is shorter than 16 bytes".to_string());
            }
            format_tag = u16::from_le_bytes([chunk_data[0], chunk_data[1]]);
            channels = u16::from_le_bytes([chunk_data[2], chunk_data[3]]);
            sample_rate = u32::from_le_bytes([
                chunk_data[4],
                chunk_data[5],
                chunk_data[6],
                chunk_data[7],
            ]);
            bits_per_sample = u16::from_le_bytes([chunk_data[14], chunk_data[15]]);

            if format_tag == WAV_FORMAT_EXTENSIBLE && chunk_data.len() >= 26 {
                format_tag = u16::from_le_bytes([chunk_data[24], chunk_data[25]]);
            }
        } else if chunk_id == b"data" {
            data_slice = Some(chunk_data);
            break;
        }

        let padded = chunk_size + (chunk_size & 1);
        pos = pos.saturating_add(padded);
    }

    let raw_data = data_slice.ok_or_else(|| "WAV buffer is missing data chunk".to_string())?;
    if channels == 0 || sample_rate == 0 {
        return Err("WAV fmt chunk specifies invalid channel count or sample rate".to_string());
    }

    let ch_count = channels as usize;
    let mono_samples: Vec<f32> = match (format_tag, bits_per_sample) {
        (WAV_FORMAT_PCM, 16) => {
            let bytes_per_frame = ch_count * 2;
            let num_frames = raw_data.len() / bytes_per_frame;
            let mut out = Vec::with_capacity(num_frames);
            for frame_idx in 0..num_frames {
                let mut sum = 0.0f32;
                for ch in 0..ch_count {
                    let offset = (frame_idx * ch_count + ch) * 2;
                    let sample = i16::from_le_bytes([raw_data[offset], raw_data[offset + 1]]);
                    sum += (sample as f32) / 32768.0;
                }
                out.push((sum / (ch_count as f32)).clamp(-1.0, 1.0));
            }
            out
        }
        (WAV_FORMAT_IEEE_FLOAT, 32) => {
            let bytes_per_frame = ch_count * 4;
            let num_frames = raw_data.len() / bytes_per_frame;
            let mut out = Vec::with_capacity(num_frames);
            for frame_idx in 0..num_frames {
                let mut sum = 0.0f32;
                for ch in 0..ch_count {
                    let offset = (frame_idx * ch_count + ch) * 4;
                    let sample = f32::from_le_bytes([
                        raw_data[offset],
                        raw_data[offset + 1],
                        raw_data[offset + 2],
                        raw_data[offset + 3],
                    ]);
                    sum += sample;
                }
                out.push((sum / (ch_count as f32)).clamp(-1.0, 1.0));
            }
            out
        }
        (WAV_FORMAT_PCM, 8) => {
            let bytes_per_frame = ch_count;
            let num_frames = raw_data.len() / bytes_per_frame;
            let mut out = Vec::with_capacity(num_frames);
            for frame_idx in 0..num_frames {
                let mut sum = 0.0f32;
                for ch in 0..ch_count {
                    let offset = frame_idx * ch_count + ch;
                    let sample = (raw_data[offset] as f32 - 128.0) / 128.0;
                    sum += sample;
                }
                out.push((sum / (ch_count as f32)).clamp(-1.0, 1.0));
            }
            out
        }
        (WAV_FORMAT_PCM, 24) => {
            let bytes_per_frame = ch_count * 3;
            let num_frames = raw_data.len() / bytes_per_frame;
            let mut out = Vec::with_capacity(num_frames);
            for frame_idx in 0..num_frames {
                let mut sum = 0.0f32;
                for ch in 0..ch_count {
                    let offset = (frame_idx * ch_count + ch) * 3;
                    let raw = ((raw_data[offset + 2] as i32) << 24)
                        | ((raw_data[offset + 1] as i32) << 16)
                        | ((raw_data[offset] as i32) << 8);
                    let sample = (raw >> 8) as f32 / 8_388_608.0;
                    sum += sample;
                }
                out.push((sum / (ch_count as f32)).clamp(-1.0, 1.0));
            }
            out
        }
        (WAV_FORMAT_PCM, 32) => {
            let bytes_per_frame = ch_count * 4;
            let num_frames = raw_data.len() / bytes_per_frame;
            let mut out = Vec::with_capacity(num_frames);
            for frame_idx in 0..num_frames {
                let mut sum = 0.0f32;
                for ch in 0..ch_count {
                    let offset = (frame_idx * ch_count + ch) * 4;
                    let sample = i32::from_le_bytes([
                        raw_data[offset],
                        raw_data[offset + 1],
                        raw_data[offset + 2],
                        raw_data[offset + 3],
                    ]);
                    sum += (sample as f64 / 2_147_483_648.0) as f32;
                }
                out.push((sum / (ch_count as f32)).clamp(-1.0, 1.0));
            }
            out
        }
        _ => {
            return Err(format!(
                "Unsupported WAV format (tag={format_tag}, bits_per_sample={bits_per_sample})"
            ));
        }
    };

    if sample_rate == TARGET_SAMPLE_RATE || mono_samples.is_empty() {
        return Ok(mono_samples);
    }

    let ratio = (sample_rate as f64) / (TARGET_SAMPLE_RATE as f64);
    let out_frames = ((mono_samples.len() as f64) / ratio) as usize;
    if out_frames == 0 {
        return Ok(Vec::new());
    }

    let mut resampled = Vec::with_capacity(out_frames);
    let last_idx = mono_samples.len() - 1;
    for i in 0..out_frames {
        let src_pos = (i as f64) * ratio;
        let idx0 = src_pos as usize;
        let idx1 = (idx0 + 1).min(last_idx);
        let frac = (src_pos - (idx0 as f64)) as f32;
        resampled.push(mono_samples[idx0] * (1.0 - frac) + mono_samples[idx1] * frac);
    }

    Ok(resampled)
}

pub fn encode_wav_16k_mono_pcm16(samples: &[f32]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = TARGET_SAMPLE_RATE * 2;
    let block_align = 2u16;
    let bits_per_sample = 16u16;
    let num_channels = 1u16;

    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&WAV_FORMAT_PCM.to_le_bytes());
    out.extend_from_slice(&num_channels.to_le_bytes());
    out.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for &sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        let pcm = (clamped * 32767.0) as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }

    out
}

fn normalize_owner_key(owner_key: Option<String>) -> Option<String> {
    owner_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn stop_and_take_native_samples() -> Result<Vec<f32>, String> {
    let mut ptr: *mut f32 = std::ptr::null_mut();
    let mut count: usize = 0;
    let mut err_buf = vec![0u8; ERROR_BUFFER_CAP];

    let ok = unsafe {
        SttStopAndTakeSamples(&mut ptr, &mut count, err_buf.as_mut_ptr(), err_buf.len())
    };
    if !ok {
        if !ptr.is_null() {
            unsafe {
                SttFreeSamples(ptr);
            }
        }
        return Err(non_empty_or(
            c_buf_to_string(&err_buf),
            "Failed to stop recording and capture samples",
        ));
    }

    if ptr.is_null() || count == 0 {
        if !ptr.is_null() {
            unsafe {
                SttFreeSamples(ptr);
            }
        }
        return Ok(Vec::new());
    }

    let samples = unsafe { std::slice::from_raw_parts(ptr, count).to_vec() };
    unsafe {
        SttFreeSamples(ptr);
    }
    Ok(samples)
}

fn write_resume_snapshot(
    dir: &Path,
    owner_key: Option<&str>,
    samples: &[f32],
) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create STT resume dir {}: {e}", dir.display()))?;

    let audio_path = dir.join(RESUME_AUDIO_FILENAME);
    let audio_tmp = dir.join(format!("{RESUME_AUDIO_FILENAME}.tmp"));
    let mut raw_bytes = Vec::with_capacity(samples.len() * 4);
    for &sample in samples {
        raw_bytes.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(&audio_tmp, &raw_bytes)
        .map_err(|e| format!("Failed to write STT resume audio: {e}"))?;
    let _ = std::fs::remove_file(&audio_path);
    std::fs::rename(&audio_tmp, &audio_path)
        .map_err(|e| format!("Failed to finalize STT resume audio: {e}"))?;

    let meta = SttResumeMetadata {
        owner_key: owner_key.map(ToOwned::to_owned),
        sample_count: samples.len(),
        saved_at_unix_ms: current_unix_ms(),
    };
    let meta_json = serde_json::to_vec(&meta)
        .map_err(|e| format!("Failed to serialize STT resume metadata: {e}"))?;
    let meta_path = dir.join(RESUME_STATE_FILENAME);
    let meta_tmp = dir.join(format!("{RESUME_STATE_FILENAME}.tmp"));
    std::fs::write(&meta_tmp, &meta_json)
        .map_err(|e| format!("Failed to write STT resume metadata: {e}"))?;
    let _ = std::fs::remove_file(&meta_path);
    std::fs::rename(&meta_tmp, &meta_path)
        .map_err(|e| format!("Failed to finalize STT resume metadata: {e}"))?;

    Ok(())
}

fn take_fresh_resume_snapshot(dir: &Path) -> Option<(Option<String>, Vec<f32>)> {
    let meta_path = dir.join(RESUME_STATE_FILENAME);
    let audio_path = dir.join(RESUME_AUDIO_FILENAME);
    if !meta_path.is_file() {
        return None;
    }

    let meta_bytes = std::fs::read(&meta_path).ok();
    let audio_bytes = std::fs::read(&audio_path).ok();
    // Always remove files once read so crashes can never loop on stale state.
    let _ = std::fs::remove_file(&meta_path);
    let _ = std::fs::remove_file(&audio_path);

    let meta: SttResumeMetadata = serde_json::from_slice(&meta_bytes?).ok()?;
    let now_ms = current_unix_ms();
    if now_ms.saturating_sub(meta.saved_at_unix_ms) > RESUME_STATE_MAX_AGE_MS {
        tracing::info!(
            age_ms = now_ms.saturating_sub(meta.saved_at_unix_ms),
            "[STT] Ignoring stale STT resume snapshot"
        );
        return None;
    }

    let raw = audio_bytes.unwrap_or_default();
    if !raw.len().is_multiple_of(4) {
        return None;
    }
    let count = (raw.len() / 4).min(MAX_RESUME_SAMPLES);
    let mut samples = Vec::with_capacity(count);
    for chunk in raw.chunks_exact(4).take(count) {
        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }

    Some((normalize_owner_key(meta.owner_key), samples))
}

fn path_to_wide_null(path: &Path) -> Vec<u16> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    wide
}

fn c_buf_to_string(buf: &[u8]) -> String {
    match CStr::from_bytes_until_nul(buf) {
        Ok(cstr) => cstr.to_string_lossy().into_owned(),
        Err(_) => String::from_utf8_lossy(buf).into_owned(),
    }
}

fn non_empty_or(text: String, fallback: &str) -> String {
    if text.trim().is_empty() {
        fallback.to_string()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_16khz_pcm16_wav_roundtrip() {
        let input: Vec<f32> = (0..3200)
            .map(|i| ((i as f32) * 0.05).sin() * 0.5)
            .collect();
        let wav_bytes = encode_wav_16k_mono_pcm16(&input);
        let decoded = decode_wav_to_16k_mono_f32(&wav_bytes).expect("decode wav");

        assert_eq!(decoded.len(), input.len());
        for (a, b) in input.iter().zip(decoded.iter()) {
            assert!((a - b).abs() < 0.001, "expected {a} ~= {b}");
        }
    }

    #[test]
    fn decodes_48khz_stereo_float32_wav_and_resamples_to_16khz_mono() {
        let src_rate = 48_000u32;
        let channels = 2u16;
        let frames = 4800usize;
        let data_bytes = (frames * (channels as usize) * 4) as u32;
        let riff_size = 36 + data_bytes;

        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&WAV_FORMAT_IEEE_FLOAT.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&src_rate.to_le_bytes());
        wav.extend_from_slice(&(src_rate * 8).to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());

        for _ in 0..frames {
            wav.extend_from_slice(&0.2f32.to_le_bytes());
            wav.extend_from_slice(&0.6f32.to_le_bytes());
        }

        let decoded = decode_wav_to_16k_mono_f32(&wav).expect("decode 48k stereo float wav");
        assert_eq!(decoded.len(), 1600);
        for sample in decoded {
            assert!((sample - 0.4).abs() < 1e-4);
        }
    }

    #[test]
    fn decodes_base64_wav_with_data_url_prefix() {
        let samples = vec![0.25f32; 800];
        let wav = encode_wav_16k_mono_pcm16(&samples);
        let b64 = format!("data:audio/wav;base64,{}", BASE64_STANDARD.encode(&wav));

        let decoded = decode_wav_base64_to_16k_mono_f32(&b64).expect("decode data url wav");
        assert_eq!(decoded.len(), 800);
        assert!((decoded[0] - 0.25).abs() < 0.001);
    }

    #[test]
    fn native_post_processing_trims_and_filters_hallucinations() {
        assert_eq!(clean_and_filter_transcript("  [музыка]  "), "");
        assert_eq!(clean_and_filter_transcript("(смех)"), "");
        assert_eq!(clean_and_filter_transcript("*вздох*"), "");
        assert_eq!(
            clean_and_filter_transcript("Субтитры сделал DimaTorzok"),
            ""
        );
        assert_eq!(clean_and_filter_transcript("Thank you for watching!"), "");
        assert_eq!(clean_and_filter_transcript("Продолжение следует..."), "");
        assert_eq!(
            clean_and_filter_transcript("Привет\nмир\tиз   GPU! Продолжение следует..."),
            "Привет мир из GPU!"
        );
    }

    #[test]
    fn native_rms_computation_is_accurate() {
        assert_eq!(compute_rms(&[]), 0.0);
        let silence = vec![0.0f32; 3200];
        assert_eq!(compute_rms(&silence), 0.0);

        let constant = vec![0.5f32; 3200];
        assert!((compute_rms(&constant) - 0.5).abs() < 1e-5);
    }

    #[tokio::test]
    async fn stt_service_reports_unavailable_when_paths_missing() {
        let missing_dir = std::env::temp_dir().join(format!("h2k_stt_missing_{}", uuid::Uuid::new_v4()));
        let svc = SttService::new(
            missing_dir.clone(),
            missing_dir.join("models").join("ggml-large-v3-turbo-q8_0.bin"),
            missing_dir.join("dump"),
        );

        let status = svc.status();
        assert!(!status.available);
        assert!(!status.model_loaded);
        assert!(!status.recording);
        assert!(status.error.is_some());

        let err = svc
            .start_recording(None)
            .await
            .expect_err("should fail when dll missing");
        assert!(err.to_string().contains("Whisper DLL not found"));
    }

    #[test]
    fn resume_snapshot_roundtrips_and_clears_files_and_rejects_stale() {
        let dir = std::env::temp_dir().join(format!("h2k_stt_resume_{}", uuid::Uuid::new_v4()));
        let samples = vec![0.125f32, -0.25f32, 0.5f32, 0.0f32];
        write_resume_snapshot(&dir, Some("chat-42"), &samples).expect("write resume snapshot");

        assert!(dir.join(RESUME_STATE_FILENAME).is_file());
        assert!(dir.join(RESUME_AUDIO_FILENAME).is_file());

        let (owner, restored) =
            take_fresh_resume_snapshot(&dir).expect("fresh snapshot should restore");
        assert_eq!(owner.as_deref(), Some("chat-42"));
        assert_eq!(restored, samples);
        assert!(!dir.join(RESUME_STATE_FILENAME).exists());
        assert!(!dir.join(RESUME_AUDIO_FILENAME).exists());

        // Stale snapshot older than TTL must be rejected and cleaned up.
        let stale_meta = SttResumeMetadata {
            owner_key: Some("chat-old".to_string()),
            sample_count: 2,
            saved_at_unix_ms: current_unix_ms().saturating_sub(RESUME_STATE_MAX_AGE_MS + 5_000),
        };
        std::fs::write(
            dir.join(RESUME_STATE_FILENAME),
            serde_json::to_vec(&stale_meta).expect("serialize stale"),
        )
        .expect("write stale meta");
        std::fs::write(dir.join(RESUME_AUDIO_FILENAME), vec![0u8; 8]).expect("write stale audio");

        assert!(take_fresh_resume_snapshot(&dir).is_none());
        assert!(!dir.join(RESUME_STATE_FILENAME).exists());
        assert!(!dir.join(RESUME_AUDIO_FILENAME).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
