use std::fmt::Debug;
use std::fs::File;
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{array, io};

use anyhow::{anyhow, Context};
use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw, AudioInfoRawFlags, MAX_CHANNELS};
use pipewire::spa::sys::spa_audio_channel;
use rtrb::{Producer, RingBuffer};
use symphonia::core::audio::{Channels, Position};
use symphonia::core::codecs::audio::AudioDecoder;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;

use super::AudioSource;

#[derive(Debug)]
pub struct AudioFileStream {
    audio_info: AudioInfoRaw,
    consumer: rtrb::Consumer<f32>,
    _producer_thread_join_handle: JoinHandle<()>,
}

impl AudioFileStream {
    pub fn new(file_path: impl AsRef<Path>, ring_buffer_length: Duration) -> anyhow::Result<Self> {
        let format_reader = construct_format_reader_for_file(file_path)
            .context("could not construct format reader for provided audio file")?;

        let default_track = format_reader
            .default_track(TrackType::Audio)
            .context("file does not have a default audio track")?;
        let codec_params = default_track
            .codec_params
            .as_ref()
            .context("could not read codec parameters from audio track")?;
        let audio_codec_params = codec_params.audio().expect(
            "the track is audio so contained codec parameters should also be audio codec parameters",
        );

        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(audio_codec_params, &Default::default())
            .context("could not make format reader")?;

        let sample_rate = audio_codec_params
            .sample_rate
            .context("missing sample rate in audio codec parameters")?;

        let channels = audio_codec_params
            .channels
            .as_ref()
            .context("missing number of channels in audio codec parameters")?;

        let channel_count = channels.count() as u32;
        if channel_count as usize > MAX_CHANNELS {
            return Err(anyhow!(
                "provided has {} channels, while the maximum number of channels is {}",
                channel_count,
                MAX_CHANNELS
            ));
        }

        let audio_info = construct_audio_info(sample_rate, channels);

        let ring_buffer_capacity =
            calculate_ring_buffer_size(ring_buffer_length, sample_rate, channel_count);
        let (producer, consumer) = RingBuffer::new(ring_buffer_capacity);

        let track_id = default_track.id;
        let samples_per_second = sample_rate as u64 * channel_count as u64;
        let join_handle = spawn_decoder_thread(
            format_reader,
            decoder,
            producer,
            track_id,
            samples_per_second,
        )
        .context("could not spawn audio decoder thread")?;

        Ok(Self {
            audio_info,
            consumer,
            _producer_thread_join_handle: join_handle,
        })
    }
}

impl AudioSource for AudioFileStream {
    fn audio_info(&self) -> &AudioInfoRaw {
        &self.audio_info
    }
    fn consumer(&mut self) -> &mut rtrb::Consumer<f32> {
        &mut self.consumer
    }
}

fn construct_format_reader_for_file(
    file_path: impl AsRef<Path>,
) -> anyhow::Result<Box<dyn FormatReader>> {
    let audio_source_file = File::open(&file_path)?;
    let mss = MediaSourceStream::new(Box::new(audio_source_file), Default::default());

    let mut hint = Hint::new();
    if let Some(file_extension) = file_path.as_ref().extension() {
        hint.with_extension(&file_extension.to_string_lossy());
    }
    let format_ops = Default::default();
    let metadata_ops = Default::default();

    symphonia::default::get_probe()
        .probe(&hint, mss, format_ops, metadata_ops)
        .map_err(Into::into)
}

fn calculate_ring_buffer_size(
    ring_buffer_length: Duration,
    sample_rate: u32,
    channel_count: u32,
) -> usize {
    ((ring_buffer_length.as_secs_f64() * sample_rate as f64 * channel_count as f64) as usize).max(1)
}

fn construct_audio_info(sample_rate: u32, channels: &Channels) -> AudioInfoRaw {
    let mut audio_info = AudioInfoRaw::new();

    #[cfg(target_endian = "little")]
    audio_info.set_format(AudioFormat::F32LE);
    #[cfg(target_endian = "big")]
    audio_info.set_format(AudioFormat::F32BE);

    audio_info.set_rate(sample_rate);
    audio_info.set_channels(channels.count() as u32);

    if let Channels::Positioned(position) = channels {
        let position_map = position_to_spa_audio_channel_map(position);
        audio_info.set_position(position_map);
    } else {
        audio_info.set_flags(AudioInfoRawFlags::UNPOSITIONED);
    }

    audio_info
}

fn position_to_spa_audio_channel_map(position: &Position) -> [spa_audio_channel; MAX_CHANNELS] {
    use pipewire::spa::sys::*;

    const CHANNEL_MAP: [spa_audio_channel; 26] = [
        SPA_AUDIO_CHANNEL_FL,
        SPA_AUDIO_CHANNEL_FR,
        SPA_AUDIO_CHANNEL_FC,
        SPA_AUDIO_CHANNEL_LFE,
        SPA_AUDIO_CHANNEL_RL,
        SPA_AUDIO_CHANNEL_RR,
        SPA_AUDIO_CHANNEL_FLC,
        SPA_AUDIO_CHANNEL_FRC,
        SPA_AUDIO_CHANNEL_RC,
        SPA_AUDIO_CHANNEL_SL,
        SPA_AUDIO_CHANNEL_SR,
        SPA_AUDIO_CHANNEL_TC,
        SPA_AUDIO_CHANNEL_TFL,
        SPA_AUDIO_CHANNEL_TFC,
        SPA_AUDIO_CHANNEL_TFR,
        SPA_AUDIO_CHANNEL_TRL,
        SPA_AUDIO_CHANNEL_TRC,
        SPA_AUDIO_CHANNEL_TRR,
        SPA_AUDIO_CHANNEL_LFE2,
        SPA_AUDIO_CHANNEL_TSL,
        SPA_AUDIO_CHANNEL_TSR,
        SPA_AUDIO_CHANNEL_BC,
        SPA_AUDIO_CHANNEL_BLC,
        SPA_AUDIO_CHANNEL_BRC,
        SPA_AUDIO_CHANNEL_FLW,
        SPA_AUDIO_CHANNEL_FRW,
    ];

    let mut iter = position.into_iter().filter_map(|pos| {
        let idx = pos.bits().trailing_zeros() as usize;
        CHANNEL_MAP.get(idx).copied()
    });

    array::from_fn(|_| iter.next().unwrap_or(SPA_AUDIO_CHANNEL_UNKNOWN))
}

fn spawn_decoder_thread(
    mut format_reader: Box<dyn FormatReader>,
    mut decoder: Box<dyn AudioDecoder>,
    mut producer: Producer<f32>,
    track_id: u32,
    samples_per_second: u64,
) -> io::Result<JoinHandle<()>> {
    let ring_buffer_capacity = producer.buffer().capacity();

    let decoder_loop_fn = move || {
        let mut sample_buf: Vec<f32> = Vec::new();

        loop {
            if producer.is_abandoned() {
                return;
            }

            let packet = match format_reader.next_packet() {
                Ok(Some(packet)) => packet,
                Err(Error::DecodeError(_)) => continue,
                Ok(None) | Err(_) => return,
            };

            if packet.track_id != track_id {
                continue;
            }

            let decoded = match decoder.decode(&packet) {
                Ok(v) => v,
                Err(Error::ResetRequired) => {
                    decoder.reset();
                    continue;
                }
                Err(Error::DecodeError(_) | Error::IoError(_)) => continue,
                Err(_) => return,
            };

            let num_samples = decoded.frames() * decoded.spec().channels().count();
            sample_buf.resize(num_samples, 0.0);
            decoded.copy_to_slice_interleaved(&mut sample_buf);

            let mut current_sample_idx = 0;
            let samples_len = sample_buf.len();

            while current_sample_idx < samples_len {
                if producer.is_abandoned() {
                    return;
                }

                let available = producer.slots();
                if available > 0 {
                    let new_sample_idx = (current_sample_idx + available).min(samples_len);
                    producer
                        .push_entire_slice(&sample_buf[current_sample_idx..new_sample_idx])
                        .expect("should be enough space in the ring buffer");
                    current_sample_idx = new_sample_idx;
                }

                if current_sample_idx < samples_len {
                    let remaining_needed = (samples_len - current_sample_idx) as u64;
                    let target_free_slots = (ring_buffer_capacity as u64 / 2)
                        .min(remaining_needed)
                        .max(1);

                    let sleep_micros = (target_free_slots * 1_000_000) / samples_per_second.max(1);

                    thread::sleep(Duration::from_micros(sleep_micros));
                }
            }
        }
    };

    thread::Builder::new()
        .name("AudioFileDecoder".into())
        .spawn(decoder_loop_fn)
}
