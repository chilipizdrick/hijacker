use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ebur128::{EbuR128, Mode};
use log::warn;
use serde::{Deserialize, Serialize};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSource;

use super::audio_file_stream::{
    AudioFileStream, AudioSourceError, ProbedAudioTrack, probe_audio_track,
};
use super::{AudioSource, AudioSpec, ReadStatus};

/// Default EBU R128 integrated loudness target in LUFS (matches Spotify/YouTube/Discord voice levels).
pub const DEFAULT_TARGET_LUFS: f32 = -14.0;
/// Default soft-knee limiter threshold in dBFS (samples below this stay strictly linear).
pub const DEFAULT_LIMITER_THRESHOLD_DBFS: f32 = -1.0;
/// Default maximum linear gain boost in dB to avoid amplifying near-silent noise floors.
pub const DEFAULT_MAX_GAIN_DB: f32 = 36.0;

const CACHE_FILE_NAME: &str = "loudness_v1.json";
const DEFAULT_APP_CACHE_DIR: &str = "pw-client";

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum NormalizationError {
    #[error(transparent)]
    Source(#[from] AudioSourceError),
    #[error("I/O error during loudness normalization: {0}")]
    Io(#[from] io::Error),
    #[error("EBU R128 loudness meter error: {0}")]
    Meter(#[from] ebur128::Error),
    #[error("could not determine default cache directory (neither XDG_CACHE_HOME nor HOME is set)")]
    CacheDirUnavailable,
    #[error("invalid normalization parameter `{name}`: {value} (must be finite)")]
    InvalidParameter { name: &'static str, value: f32 },
}

/// Validated configuration for loudness normalization and soft-knee limiting.
///
/// Guarantees all parameters are finite (`!is_nan() && !is_infinite()`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizationConfig {
    target_lufs: f32,
    limiter_threshold_dbfs: f32,
    max_gain_db: f32,
}

impl Default for NormalizationConfig {
    fn default() -> Self {
        Self {
            target_lufs: DEFAULT_TARGET_LUFS,
            limiter_threshold_dbfs: DEFAULT_LIMITER_THRESHOLD_DBFS,
            max_gain_db: DEFAULT_MAX_GAIN_DB,
        }
    }
}

fn require_finite(name: &'static str, value: f32) -> Result<f32, NormalizationError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(NormalizationError::InvalidParameter { name, value })
    }
}

impl NormalizationConfig {
    pub fn try_new(target_lufs: f32) -> Result<Self, NormalizationError> {
        Ok(Self {
            target_lufs: require_finite("target_lufs", target_lufs)?,
            ..Self::default()
        })
    }

    /// Creates a validated `NormalizationConfig`, panicking if `target_lufs` is not finite.
    pub fn new(target_lufs: f32) -> Self {
        Self::try_new(target_lufs)
            .unwrap_or_else(|err| panic!("invalid NormalizationConfig: {err}"))
    }

    pub fn try_with_target_lufs(mut self, target_lufs: f32) -> Result<Self, NormalizationError> {
        self.target_lufs = require_finite("target_lufs", target_lufs)?;
        Ok(self)
    }

    pub fn with_target_lufs(self, target_lufs: f32) -> Self {
        self.try_with_target_lufs(target_lufs)
            .unwrap_or_else(|err| panic!("invalid NormalizationConfig: {err}"))
    }

    pub fn try_with_limiter_threshold_dbfs(
        mut self,
        threshold_dbfs: f32,
    ) -> Result<Self, NormalizationError> {
        self.limiter_threshold_dbfs = require_finite("limiter_threshold_dbfs", threshold_dbfs)?;
        Ok(self)
    }

    pub fn with_limiter_threshold_dbfs(self, threshold_dbfs: f32) -> Self {
        self.try_with_limiter_threshold_dbfs(threshold_dbfs)
            .unwrap_or_else(|err| panic!("invalid NormalizationConfig: {err}"))
    }

    pub fn try_with_max_gain_db(mut self, max_gain_db: f32) -> Result<Self, NormalizationError> {
        self.max_gain_db = require_finite("max_gain_db", max_gain_db)?;
        Ok(self)
    }

    pub fn with_max_gain_db(self, max_gain_db: f32) -> Self {
        self.try_with_max_gain_db(max_gain_db)
            .unwrap_or_else(|err| panic!("invalid NormalizationConfig: {err}"))
    }

    pub fn target_lufs(self) -> f32 {
        self.target_lufs
    }

    pub fn limiter_threshold_dbfs(self) -> f32 {
        self.limiter_threshold_dbfs
    }

    pub fn max_gain_db(self) -> f32 {
        self.max_gain_db
    }

    fn limiter_threshold_linear(self) -> f32 {
        db_to_linear(self.limiter_threshold_dbfs).clamp(0.0, 1.0)
    }
}

/// Measured loudness statistics for an audio stream, suitable for caching across
/// playback sessions and target LUFS settings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoudnessMeasurement {
    /// EBU R128 integrated loudness in LUFS, or `None` if the clip was too short
    /// (< ~400 ms) or too quiet for EBU R128 gating.
    pub integrated_lufs: Option<f64>,
    /// Unweighted RMS level in dBFS across all samples, or `None` for pure silence.
    pub rms_dbfs: Option<f64>,
    /// Maximum linear sample peak amplitude across all channels.
    pub sample_peak: f64,
}

impl LoudnessMeasurement {
    /// Returns the effective loudness in LUFS/dBFS, preferring EBU R128 integrated
    /// loudness and falling back to RMS for very short clips. Returns `None` for
    /// pure digital silence.
    pub fn effective_loudness(&self) -> Option<f64> {
        self.integrated_lufs
            .filter(|v| v.is_finite())
            .or_else(|| self.rms_dbfs.filter(|v| v.is_finite()))
    }

    /// Computes the constant linear gain multiplier needed to reach `config.target_lufs`.
    /// Returns `1.0` for pure digital silence.
    pub fn compute_gain(&self, config: NormalizationConfig) -> f32 {
        let Some(loudness) = self.effective_loudness() else {
            return 1.0;
        };

        let gain_db = (f64::from(config.target_lufs) - loudness).min(f64::from(config.max_gain_db));
        db_to_linear(gain_db as f32)
    }
}

/// Persistent or in-memory lookup table for [`LoudnessMeasurement`]s keyed by
/// content hash.
pub trait LoudnessCache {
    fn get(&self, key: &str) -> Option<LoudnessMeasurement>;
    fn insert(&mut self, key: String, measurement: LoudnessMeasurement) -> io::Result<()>;
}

/// JSON-backed loudness cache persisted on disk with atomic temp-file renames.
#[derive(Debug)]
pub struct FileLoudnessCache {
    path: PathBuf,
    entries: HashMap<String, LoudnessMeasurement>,
}

impl FileLoudnessCache {
    /// Opens (or initializes) the cache at the default XDG path:
    /// `$XDG_CACHE_HOME/pw-client/loudness_v1.json` (or `~/.cache/pw-client/loudness_v1.json`).
    pub fn with_default_path() -> Result<Self, NormalizationError> {
        Self::for_app(DEFAULT_APP_CACHE_DIR)
    }

    /// Opens (or initializes) the cache under `$XDG_CACHE_HOME/<app_name>/loudness_v1.json`
    /// (falling back to `$HOME/.cache/<app_name>/loudness_v1.json`).
    pub fn for_app(app_name: &str) -> Result<Self, NormalizationError> {
        let path = default_cache_path(app_name)?;
        Ok(Self::open(path))
    }

    /// Opens (or initializes) the cache at an explicit file path on disk.
    ///
    /// Missing or unreadable/corrupted cache files are handled gracefully by
    /// starting with an empty cache rather than failing playback.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(map) => map,
                Err(err) => {
                    warn!(
                        "ignoring corrupted loudness cache at {}: {err}",
                        path.display()
                    );
                    HashMap::new()
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => {
                warn!("failed to read loudness cache at {}: {err}", path.display());
                HashMap::new()
            }
        };

        Self { path, entries }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn persist(&mut self) -> io::Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        // Acquire an OS-level exclusive lock on a sibling `.lock` file so concurrent
        // threads and processes serialize read-merge-write without lost updates.
        let mut lock_name = OsString::from(self.path.as_os_str());
        lock_name.push(".lock");
        let lock_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_name)?;
        lock_file.lock()?;

        if let Ok(bytes) = fs::read(&self.path)
            && let Ok(mut on_disk) =
                serde_json::from_slice::<HashMap<String, LoudnessMeasurement>>(&bytes)
        {
            on_disk.extend(self.entries.iter().map(|(k, v)| (k.clone(), *v)));
            self.entries = on_disk;
        }

        let payload = serde_json::to_vec_pretty(&self.entries).map_err(|err| {
            io::Error::other(format!("failed to serialize loudness cache: {err}"))
        })?;

        let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = OsString::from(self.path.as_os_str());
        tmp_name.push(format!(".tmp.{}.{seq}", std::process::id()));
        let tmp_path = PathBuf::from(tmp_name);

        fs::write(&tmp_path, payload)?;
        if let Err(err) = fs::rename(&tmp_path, &self.path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }
}

impl LoudnessCache for FileLoudnessCache {
    fn get(&self, key: &str) -> Option<LoudnessMeasurement> {
        self.entries.get(key).copied()
    }

    fn insert(&mut self, key: String, measurement: LoudnessMeasurement) -> io::Result<()> {
        self.entries.insert(key, measurement);
        self.persist()
    }
}

/// Simple non-persistent in-memory [`LoudnessCache`] backed by a [`HashMap`].
#[derive(Debug, Default)]
pub struct MemoryLoudnessCache {
    entries: HashMap<String, LoudnessMeasurement>,
}

impl MemoryLoudnessCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl LoudnessCache for MemoryLoudnessCache {
    fn get(&self, key: &str) -> Option<LoudnessMeasurement> {
        self.entries.get(key).copied()
    }

    fn insert(&mut self, key: String, measurement: LoudnessMeasurement) -> io::Result<()> {
        self.entries.insert(key, measurement);
        Ok(())
    }
}

/// Real-time [`AudioSource`] wrapper applying a fixed linear gain multiplier and
/// a C¹-continuous soft-knee limiter above `limiter_threshold_dbfs`.
///
/// Performs all processing in place with zero heap allocations.
#[derive(Debug)]
pub struct GainAudioSource<S> {
    inner: S,
    gain: f32,
    limiter_threshold: f32,
}

impl<S: AudioSource> GainAudioSource<S> {
    pub fn new(inner: S, gain: f32, limiter_threshold_dbfs: f32) -> Self {
        let gain = if gain.is_finite() && gain >= 0.0 {
            gain
        } else {
            1.0
        };
        let limiter_threshold = if limiter_threshold_dbfs.is_nan() {
            1.0
        } else {
            db_to_linear(limiter_threshold_dbfs).clamp(0.0, 1.0)
        };
        Self {
            inner,
            gain,
            limiter_threshold,
        }
    }

    pub fn gain(&self) -> f32 {
        self.gain
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: AudioSource> AudioSource for GainAudioSource<S> {
    fn audio_spec(&self) -> &AudioSpec {
        self.inner.audio_spec()
    }

    fn read_samples(&mut self, buf: &mut [f32]) -> ReadStatus {
        let status = self.inner.read_samples(buf);
        if let ReadStatus::Samples(n) = status {
            for sample in &mut buf[..n] {
                *sample = soft_limit(*sample * self.gain, self.limiter_threshold);
            }
        }
        status
    }
}

/// Superset of [`AudioFileStream`] that normalizes playback loudness using EBU R128
/// (with short-clip RMS fallback), a soft-knee limiter, and a configurable
/// content-hashed [`LoudnessCache`].
#[derive(Debug)]
pub struct NormalizedAudioFileStream {
    inner: GainAudioSource<AudioFileStream>,
    measurement: LoudnessMeasurement,
    cache_hit: bool,
}

impl NormalizedAudioFileStream {
    /// Opens an audio file on disk, normalizing it with `config` and the default
    /// persistent [`FileLoudnessCache`].
    pub fn from_file(
        file_path: impl AsRef<Path>,
        ring_buffer_length: Duration,
        config: NormalizationConfig,
    ) -> Result<Self, NormalizationError> {
        let mut cache = FileLoudnessCache::with_default_path()?;
        Self::from_file_with_cache(file_path, ring_buffer_length, config, Some(&mut cache))
    }

    /// Opens an audio file on disk, normalizing it with `config` and an optional
    /// caller-provided [`LoudnessCache`] (pass `None` to disable caching).
    pub fn from_file_with_cache(
        file_path: impl AsRef<Path>,
        ring_buffer_length: Duration,
        config: NormalizationConfig,
        cache: Option<&mut dyn LoudnessCache>,
    ) -> Result<Self, NormalizationError> {
        let path = file_path.as_ref();
        let (measurement, cache_hit) = match cache {
            Some(cache) => {
                let key = hash_file(path)?;
                if let Some(cached) = cache.get(&key) {
                    (cached, true)
                } else {
                    let measured = analyze_file(path)?;
                    if let Err(err) = cache.insert(key, measured) {
                        warn!("failed to persist loudness cache entry: {err}");
                    }
                    (measured, false)
                }
            }
            None => (analyze_file(path)?, false),
        };

        let stream = AudioFileStream::from_file(path, ring_buffer_length)?;
        Ok(Self::wrap(stream, measurement, config, cache_hit))
    }

    /// Creates a normalized stream from an in-memory [`io::Cursor`] without caching.
    pub fn from_cursor<T>(
        cursor: io::Cursor<T>,
        extension_hint: Option<&str>,
        ring_buffer_length: Duration,
        config: NormalizationConfig,
    ) -> Result<Self, NormalizationError>
    where
        T: AsRef<[u8]> + Send + Sync + 'static,
    {
        Self::from_cursor_with_cache(cursor, extension_hint, ring_buffer_length, config, None)
    }

    /// Creates a normalized stream from an in-memory [`io::Cursor`], optionally
    /// caching loudness measurements by the `blake3` hash of the cursor's bytes.
    pub fn from_cursor_with_cache<T>(
        cursor: io::Cursor<T>,
        extension_hint: Option<&str>,
        ring_buffer_length: Duration,
        config: NormalizationConfig,
        cache: Option<&mut dyn LoudnessCache>,
    ) -> Result<Self, NormalizationError>
    where
        T: AsRef<[u8]> + Send + Sync + 'static,
    {
        let mut hint = Hint::new();
        if let Some(ext) = extension_hint {
            hint.with_extension(ext);
        }

        let (measurement, cache_hit) = match cache {
            Some(cache) => {
                let key = hash_bytes(cursor.get_ref().as_ref());
                if let Some(cached) = cache.get(&key) {
                    (cached, true)
                } else {
                    let owned_copy = cursor.get_ref().as_ref().to_vec();
                    let measured =
                        analyze_media_source(Box::new(io::Cursor::new(owned_copy)), hint)?;
                    if let Err(err) = cache.insert(key, measured) {
                        warn!("failed to persist loudness cache entry: {err}");
                    }
                    (measured, false)
                }
            }
            None => {
                let owned_copy = cursor.get_ref().as_ref().to_vec();
                let measured = analyze_media_source(Box::new(io::Cursor::new(owned_copy)), hint)?;
                (measured, false)
            }
        };

        let stream = AudioFileStream::from_cursor(cursor, extension_hint, ring_buffer_length)?;
        Ok(Self::wrap(stream, measurement, config, cache_hit))
    }

    fn wrap(
        stream: AudioFileStream,
        measurement: LoudnessMeasurement,
        config: NormalizationConfig,
        cache_hit: bool,
    ) -> Self {
        let gain = measurement.compute_gain(config);
        let inner = GainAudioSource {
            inner: stream,
            gain,
            limiter_threshold: config.limiter_threshold_linear(),
        };
        Self {
            inner,
            measurement,
            cache_hit,
        }
    }

    pub fn measurement(&self) -> LoudnessMeasurement {
        self.measurement
    }

    pub fn gain(&self) -> f32 {
        self.inner.gain()
    }

    pub fn gain_db(&self) -> f32 {
        20.0 * self.inner.gain().log10()
    }

    pub fn cache_hit(&self) -> bool {
        self.cache_hit
    }
}

impl AudioSource for NormalizedAudioFileStream {
    fn audio_spec(&self) -> &AudioSpec {
        self.inner.audio_spec()
    }

    fn read_samples(&mut self, buf: &mut [f32]) -> ReadStatus {
        self.inner.read_samples(buf)
    }
}

/// Computes the hex-encoded `blake3` content hash of a file on disk.
pub fn hash_file(path: impl AsRef<Path>) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Computes the hex-encoded `blake3` content hash of an in-memory byte slice.
pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Decodes an audio file on disk and measures its EBU R128 integrated loudness,
/// unweighted RMS level, and sample peak.
pub fn analyze_file(path: impl AsRef<Path>) -> Result<LoudnessMeasurement, NormalizationError> {
    let path = path.as_ref();
    let file = File::open(path).map_err(AudioSourceError::Io)?;

    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        hint.with_extension(&ext.to_string_lossy());
    }

    analyze_media_source(Box::new(file), hint)
}

/// Decodes any Symphonia [`MediaSource`] and measures its EBU R128 integrated
/// loudness, unweighted RMS level, and sample peak.
pub fn analyze_media_source(
    source: Box<dyn MediaSource>,
    hint: Hint,
) -> Result<LoudnessMeasurement, NormalizationError> {
    let ProbedAudioTrack {
        mut format_reader,
        mut decoder,
        audio_spec,
        track_id,
    } = probe_audio_track(source, hint)?;

    let channels = audio_spec.channels();
    let expected_channels = channels as usize;
    let mut meter = EbuR128::new(
        channels,
        audio_spec.sample_rate(),
        Mode::I | Mode::SAMPLE_PEAK,
    )?;

    let mut sample_buf: Vec<f32> = Vec::new();
    let mut sum_sq = 0.0f64;
    let mut total_samples = 0u64;

    loop {
        let packet = match format_reader.next_packet() {
            Ok(Some(packet)) => packet,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Ok(None) | Err(_) => break,
        };

        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(v) => v,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::DecodeError(_) | SymphoniaError::IoError(_)) => continue,
            Err(_) => break,
        };

        let decoded_channels = decoded.spec().channels().count();
        if decoded_channels != expected_channels {
            warn!(
                "skipping audio packet with {decoded_channels} channels during analysis (expected {expected_channels})"
            );
            continue;
        }

        let num_samples = decoded.frames() * decoded_channels;
        if num_samples == 0 {
            continue;
        }

        sample_buf.resize(num_samples, 0.0);
        decoded.copy_to_slice_interleaved(&mut sample_buf);
        for s in &mut sample_buf {
            if !s.is_finite() {
                *s = 0.0;
            }
        }

        meter.add_frames_f32(&sample_buf)?;
        for &s in &sample_buf {
            let v = f64::from(s);
            sum_sq += v * v;
        }
        total_samples += sample_buf.len() as u64;
    }

    let integrated_lufs = meter.loudness_global().ok().filter(|v| v.is_finite());

    let rms_dbfs = if total_samples > 0 && sum_sq > 0.0 {
        let rms = (sum_sq / total_samples as f64).sqrt();
        let db = 20.0 * rms.log10();
        db.is_finite().then_some(db)
    } else {
        None
    };

    let mut sample_peak = 0.0f64;
    for ch in 0..channels {
        if let Ok(peak) = meter.sample_peak(ch)
            && peak.is_finite()
            && peak > sample_peak
        {
            sample_peak = peak;
        }
    }

    Ok(LoudnessMeasurement {
        integrated_lufs,
        rms_dbfs,
        sample_peak,
    })
}

fn default_cache_path(app_name: &str) -> Result<PathBuf, NormalizationError> {
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join(app_name).join(CACHE_FILE_NAME));
    }

    if let Some(home) = env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home)
            .join(".cache")
            .join(app_name)
            .join(CACHE_FILE_NAME));
    }

    Err(NormalizationError::CacheDirUnavailable)
}

#[inline]
fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

/// C¹-continuous soft-knee limiter: strictly linear for `|x| <= threshold`, and
/// smoothly bounded within `[-1.0, 1.0]` above `threshold`.
#[inline]
fn soft_limit(x: f32, threshold: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }

    let abs_x = x.abs();
    if abs_x <= threshold {
        return x;
    }

    let headroom = 1.0 - threshold;
    if headroom <= f32::EPSILON {
        return x.clamp(-1.0, 1.0);
    }

    let excess = abs_x - threshold;
    x.signum() * (threshold + headroom * (excess / headroom).tanh())
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    use super::*;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "pw-client-norm-test-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Generates an in-memory 32-bit float IEEE WAV file (format tag 3).
    fn synth_wav_f32(
        sample_rate: u32,
        channels: u16,
        frames: usize,
        freq_hz: f32,
        amp: f32,
    ) -> Vec<u8> {
        let data_bytes = (frames * usize::from(channels) * 4) as u32;
        let riff_size = 36 + data_bytes;
        let byte_rate = sample_rate * u32::from(channels) * 4;
        let block_align = channels * 4;

        let mut wav = Vec::with_capacity((riff_size + 8) as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&block_align.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());

        for f in 0..frames {
            let t = f as f32 / sample_rate as f32;
            let sample = amp * (TAU * freq_hz * t).sin();
            for _ in 0..channels {
                wav.extend_from_slice(&sample.to_le_bytes());
            }
        }
        wav
    }

    fn drain_source(source: &mut dyn AudioSource) -> Vec<f32> {
        let mut out = Vec::new();
        let mut chunk = vec![0.0f32; 1024];
        loop {
            match source.read_samples(&mut chunk) {
                ReadStatus::Samples(n) => out.extend_from_slice(&chunk[..n]),
                ReadStatus::Underrun => thread::sleep(Duration::from_millis(2)),
                ReadStatus::Finished => break,
            }
        }
        out
    }

    #[test]
    fn soft_limiter_is_linear_below_threshold_and_bounded_above() {
        let t = db_to_linear(DEFAULT_LIMITER_THRESHOLD_DBFS);
        for &v in &[-0.8, -0.5, 0.0, 0.25, 0.89] {
            assert_eq!(soft_limit(v, t), v);
        }

        // Continuity and symmetry across threshold.
        let just_above = soft_limit(t + 1e-4, t);
        assert!((just_above - (t + 1e-4)).abs() < 1e-5);
        assert_eq!(soft_limit(-2.5, t), -soft_limit(2.5, t));

        // Monotonic and bounded within [-1.0, 1.0] even at extreme gain (+40 dB).
        let mut prev = 0.0f32;
        for step in 1..=200 {
            let x = step as f32 * 0.5;
            let y = soft_limit(x, t);
            assert!(y >= prev, "limiter must be monotonic");
            assert!(
                y <= 1.0,
                "limiter must stay within [-1.0, 1.0] (got {y} for {x})"
            );
            prev = y;
        }
    }

    #[test]
    fn analyzes_sine_wave_and_normalizes_to_target_lufs() {
        // 1 kHz stereo sine at -20 dBFS peak (amp = 0.1).
        // For stereo 1 kHz sine: RMS per channel = amp/sqrt(2) = -23.01 dBFS;
        // EBU R128 sums both channels (+3.01 dB) + ~0.0 dB K-weighting at 1 kHz ≈ -20.0 LUFS.
        let wav = synth_wav_f32(48_000, 2, 48_000, 1_000.0, 0.1);
        let mut hint = Hint::new();
        hint.with_extension("wav");

        let m = analyze_media_source(Box::new(io::Cursor::new(wav.clone())), hint).unwrap();
        let lufs = m
            .integrated_lufs
            .expect("1s sine must have integrated LUFS");
        assert!((lufs - (-20.0)).abs() < 1.0, "unexpected LUFS: {lufs}");
        assert!((m.sample_peak - 0.1).abs() < 0.01);

        let config = NormalizationConfig::new(-14.0);
        let mut mem_cache = MemoryLoudnessCache::new();
        let mut stream = NormalizedAudioFileStream::from_cursor_with_cache(
            io::Cursor::new(wav.clone()),
            Some("wav"),
            Duration::from_millis(200),
            config,
            Some(&mut mem_cache),
        )
        .unwrap();
        assert!(!stream.cache_hit());
        // ~+6 dB boost (~2.0x linear).
        assert!(
            (stream.gain() - 2.0).abs() < 0.25,
            "unexpected gain: {}",
            stream.gain()
        );

        let samples = drain_source(&mut stream);
        let peak = samples.iter().copied().map(f32::abs).fold(0.0f32, f32::max);
        assert!(
            (peak - 0.2).abs() < 0.03,
            "unexpected normalized peak: {peak}"
        );

        // Second open with same bytes hits the cache.
        let stream2 = NormalizedAudioFileStream::from_cursor_with_cache(
            io::Cursor::new(wav),
            Some("wav"),
            Duration::from_millis(200),
            NormalizationConfig::new(-20.0),
            Some(&mut mem_cache),
        )
        .unwrap();
        assert!(stream2.cache_hit());
        assert!((stream2.gain() - 1.0).abs() < 0.12);
    }

    #[test]
    fn short_clip_falls_back_to_rms_and_silence_stays_unity_gain() {
        // 100 ms clip (too short for EBU R128 400 ms gating block).
        let short_wav = synth_wav_f32(48_000, 1, 4_800, 1_000.0, 0.1);
        let mut hint = Hint::new();
        hint.with_extension("wav");
        let short_m = analyze_media_source(Box::new(io::Cursor::new(short_wav)), hint).unwrap();
        assert!(short_m.integrated_lufs.is_none());
        assert!(short_m.rms_dbfs.is_some());
        let short_gain = short_m.compute_gain(NormalizationConfig::default());
        assert!(short_gain.is_finite() && short_gain > 1.0);

        // Pure digital silence.
        let silent_wav = synth_wav_f32(48_000, 2, 48_000, 1_000.0, 0.0);
        let mut hint = Hint::new();
        hint.with_extension("wav");
        let silent_m = analyze_media_source(Box::new(io::Cursor::new(silent_wav)), hint).unwrap();
        assert!(silent_m.integrated_lufs.is_none());
        assert!(silent_m.rms_dbfs.is_none());
        assert_eq!(silent_m.compute_gain(NormalizationConfig::default()), 1.0);
        // Must serialize/deserialize cleanly even for pure silence.
        let json = serde_json::to_string(&silent_m).unwrap();
        let roundtrip: LoudnessMeasurement = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, silent_m);
    }

    #[test]
    fn file_cache_survives_renames_detects_edits_and_recovers_from_corruption() {
        let dir = unique_temp_dir("file-cache");
        let cache_path = dir.join("nested").join("loudness.json");
        let audio_a = dir.join("clip_a.wav");
        let audio_b = dir.join("clip_b_renamed.wav");

        let wav1 = synth_wav_f32(48_000, 2, 24_000, 1_000.0, 0.1);
        fs::write(&audio_a, &wav1).unwrap();

        // First open: cache miss, writes cache file to disk.
        let mut cache = FileLoudnessCache::open(&cache_path);
        let s1 = NormalizedAudioFileStream::from_file_with_cache(
            &audio_a,
            Duration::from_millis(100),
            NormalizationConfig::default(),
            Some(&mut cache),
        )
        .unwrap();
        assert!(!s1.cache_hit());
        assert!(cache_path.exists());
        let m1 = s1.measurement();
        drop(s1);

        // Rename file and reload cache from disk -> still a cache hit via blake3 hash!
        fs::rename(&audio_a, &audio_b).unwrap();
        let mut cache2 = FileLoudnessCache::open(&cache_path);
        let s2 = NormalizedAudioFileStream::from_file_with_cache(
            &audio_b,
            Duration::from_millis(100),
            NormalizationConfig::new(-18.0),
            Some(&mut cache2),
        )
        .unwrap();
        assert!(s2.cache_hit());
        assert_eq!(s2.measurement(), m1);
        drop(s2);

        // Edit file contents -> hash changes -> cache miss & fresh measurement.
        let wav2 = synth_wav_f32(48_000, 2, 24_000, 1_000.0, 0.4);
        fs::write(&audio_b, &wav2).unwrap();
        let s3 = NormalizedAudioFileStream::from_file_with_cache(
            &audio_b,
            Duration::from_millis(100),
            NormalizationConfig::default(),
            Some(&mut cache2),
        )
        .unwrap();
        assert!(!s3.cache_hit());
        assert!(s3.measurement().sample_peak > m1.sample_peak * 2.0);
        drop(s3);

        // Corrupted JSON recovers gracefully with empty cache.
        fs::write(&cache_path, b"{not valid json!!!").unwrap();
        let corrupted = FileLoudnessCache::open(&cache_path);
        assert!(corrupted.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_non_finite_config_and_sanitizes_nan_samples() {
        assert!(NormalizationConfig::try_new(f32::NAN).is_err());
        assert!(NormalizationConfig::try_new(f32::INFINITY).is_err());
        assert!(NormalizationConfig::try_new(f32::NEG_INFINITY).is_err());
        assert!(
            NormalizationConfig::default()
                .try_with_max_gain_db(f32::NAN)
                .is_err()
        );
        assert!(
            NormalizationConfig::default()
                .try_with_limiter_threshold_dbfs(f32::NAN)
                .is_err()
        );

        assert_eq!(soft_limit(f32::NAN, 0.9), 0.0);
        assert_eq!(soft_limit(f32::INFINITY, 0.9), 0.0);

        struct OneShot(AudioSpec, bool);
        impl AudioSource for OneShot {
            fn audio_spec(&self) -> &AudioSpec {
                &self.0
            }
            fn read_samples(&mut self, buf: &mut [f32]) -> ReadStatus {
                if self.1 {
                    return ReadStatus::Finished;
                }
                self.1 = true;
                buf.fill(0.25);
                buf[0] = f32::NAN;
                ReadStatus::Samples(buf.len())
            }
        }
        let mut src =
            GainAudioSource::new(OneShot(AudioSpec::stereo(48_000), false), 1.0, f32::NAN);
        let mut out = [0.0f32; 4];
        assert_eq!(src.read_samples(&mut out), ReadStatus::Samples(4));
        assert!(out.iter().all(|s| s.is_finite()));
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.25);

        // Float WAV containing a NaN sample must not poison RMS measurement.
        let mut wav = synth_wav_f32(48_000, 1, 4_800, 1_000.0, 0.1);
        wav[44..48].copy_from_slice(&f32::NAN.to_le_bytes());
        let mut hint = Hint::new();
        hint.with_extension("wav");
        let measured = analyze_media_source(Box::new(io::Cursor::new(wav)), hint).unwrap();
        assert!(measured.rms_dbfs.is_some());
    }

    #[test]
    fn file_cache_concurrent_writes_preserve_all_entries_without_corruption() {
        use std::sync::{Arc, Barrier};

        let dir = unique_temp_dir("concurrent-cache");
        let cache_path = dir.join("loudness.json");

        let threads = 6;
        let iters = 25;
        let barrier = Arc::new(Barrier::new(threads));

        let handles: Vec<_> = (0..threads)
            .map(|tid| {
                let barrier = Arc::clone(&barrier);
                let cache_path = cache_path.clone();
                thread::spawn(move || {
                    let mut cache = FileLoudnessCache::open(&cache_path);
                    barrier.wait();
                    for i in 0..iters {
                        cache
                            .insert(
                                format!("t{tid}-k{i}"),
                                LoudnessMeasurement {
                                    integrated_lufs: Some(-14.0),
                                    rms_dbfs: Some(-17.0),
                                    sample_peak: 0.5,
                                },
                            )
                            .unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        let reloaded = FileLoudnessCache::open(&cache_path);
        assert_eq!(reloaded.len(), threads * iters);
        for tid in 0..threads {
            for i in 0..iters {
                assert!(reloaded.get(&format!("t{tid}-k{i}")).is_some());
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
