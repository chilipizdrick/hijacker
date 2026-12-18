use pipewire::spa::param::audio::AudioInfoRaw;

pub mod audio_file_stream;

/// A generic audio source, may be a handle to an audio file with set up decoder, can be a real time
/// audio stream coming from pysical device.
pub trait AudioSource: Send {
    fn audio_info(&self) -> &AudioInfoRaw;
    fn consumer(&mut self) -> &mut rtrb::Consumer<f32>;
}
