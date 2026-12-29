//! Decodes the phone's AAC sound and plays it through the default system output.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder, DecoderOptions};
use symphonia::core::formats::Packet;
use symphonia::default::codecs::AacDecoder;

const SOURCE_RATE: f64 = 48_000.0;
/// Beyond this much queued audio, the oldest is dropped to stay close to live.
const MAX_QUEUED_FRAMES: usize = 48_000 / 8;

type Queue = Arc<Mutex<VecDeque<[f32; 2]>>>;

/// What a session hands over: the phone's AAC setup once, then AAC frames.
pub enum Sound {
    Config(Vec<u8>),
    Frame(Vec<u8>),
}

/// Told about each piece of sound once it is decoded.
pub type Listener = Box<dyn Fn(&[[f32; 2]]) + Send>;

fn open_decoder(config: &[u8]) -> Result<AacDecoder, String> {
    let mut params = CodecParameters::new();
    params.for_codec(CODEC_TYPE_AAC).with_extra_data(config.into());
    AacDecoder::try_new(&params, &DecoderOptions::default()).map_err(|error| error.to_string())
}

/// Decodes one AAC frame to stereo; mono plays on both sides.
fn decode_frame(decoder: &mut AacDecoder, frame: &[u8]) -> Result<Vec<[f32; 2]>, String> {
    let decoded = decoder.decode(&Packet::new_from_slice(0, 0, 0, frame)).map_err(|error| error.to_string())?;
    let spec = *decoded.spec();
    let channels = spec.channels.count().max(1);
    let mut samples = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
    samples.copy_interleaved_ref(decoded);
    Ok(samples.samples().chunks_exact(channels).map(|frame| [frame[0], frame[channels.min(2) - 1]]).collect())
}

fn push_limited(queue: &mut VecDeque<[f32; 2]>, frames: impl Iterator<Item = [f32; 2]>) {
    queue.extend(frames);
    let excess = queue.len().saturating_sub(MAX_QUEUED_FRAMES);
    queue.drain(..excess);
}

/// Reads frames at `step` source frames per output frame, or silence when empty.
struct Resampler {
    step: f64,
    position: f64,
}

impl Resampler {
    fn next(&mut self, queue: &mut VecDeque<[f32; 2]>) -> [f32; 2] {
        let Some(&first) = queue.front() else { return [0.0; 2] };
        let second = queue.get(1).copied().unwrap_or(first);
        let t = self.position as f32;
        let frame = [first[0] + (second[0] - first[0]) * t, first[1] + (second[1] - first[1]) * t];
        self.position += self.step;
        while self.position >= 1.0 && !queue.is_empty() {
            queue.pop_front();
            self.position -= 1.0;
        }
        frame
    }
}

fn open_output(queue: Queue) -> Result<cpal::Stream, String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| "no audio output device".to_string())?;
    let config = device.default_output_config().map_err(|error| error.to_string())?;
    let channels = usize::from(config.channels());
    let resampler = Resampler { step: SOURCE_RATE / f64::from(config.sample_rate()), position: 0.0 };
    let output = Output { device: &device, config: config.config(), channels, queue, resampler };
    // Many Linux and some Windows devices default to integer samples, not floats.
    let stream = match config.sample_format() {
        SampleFormat::F32 => output.build::<f32>(),
        SampleFormat::I16 => output.build::<i16>(),
        SampleFormat::U16 => output.build::<u16>(),
        SampleFormat::I32 => output.build::<i32>(),
        SampleFormat::U8 => output.build::<u8>(),
        SampleFormat::F64 => output.build::<f64>(),
        other => return Err(format!("unsupported audio format {other:?}")),
    }?;
    stream.play().map_err(|error| error.to_string())?;
    Ok(stream)
}

struct Output<'a> {
    device: &'a cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    queue: Queue,
    resampler: Resampler,
}

impl Output<'_> {
    fn build<T: SizedSample + FromSample<f32>>(self) -> Result<cpal::Stream, String> {
        let Self { device, config, channels, queue, mut resampler } = self;
        device
            .build_output_stream::<T, _, _>(
                config,
                move |output, _| {
                    let mut queue = queue.lock().unwrap();
                    for frame in output.chunks_mut(channels) {
                        let [left, right] = resampler.next(&mut queue);
                        frame.fill(T::EQUILIBRIUM);
                        if let [only] = frame {
                            *only = T::from_sample((left + right) / 2.0);
                        } else {
                            frame[0] = T::from_sample(left);
                            frame[1] = T::from_sample(right);
                        }
                    }
                },
                |error| log::warn!("audio output: {error}"),
                None,
            )
            .map_err(|error| error.to_string())
    }
}

/// Returns the sender for the phone's sound. Playback stops when it is dropped.
pub fn spawn(listener: Listener) -> Result<Sender<Sound>, String> {
    let queue = Queue::default();
    let (tx, rx) = mpsc::channel::<Sound>();
    let (ready_tx, ready_rx) = mpsc::channel();
    let stream_queue = queue.clone();
    // cpal streams must stay on the thread that created them.
    thread::spawn(move || {
        let stream = match open_output(stream_queue) {
            Ok(stream) => {
                let _ = ready_tx.send(Ok(()));
                stream
            }
            Err(error) => {
                let _ = ready_tx.send(Err(error));
                return;
            }
        };
        let mut decoder = None;
        for sound in rx {
            match sound {
                Sound::Config(config) => {
                    decoder = open_decoder(&config).inspect_err(|error| log::warn!("sound decoder: {error}")).ok();
                }
                Sound::Frame(frame) => {
                    let Some(decoder) = decoder.as_mut() else { continue };
                    match decode_frame(decoder, &frame) {
                        Ok(frames) => {
                            listener(&frames);
                            push_limited(&mut queue.lock().unwrap(), frames.into_iter());
                        }
                        Err(error) => log::warn!("sound decode: {error}"),
                    }
                }
            }
        }
        drop(stream);
    });
    ready_rx.recv().map_err(|error| error.to_string())??;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_a_decoder_for_the_phones_aac_setup() {
        // AAC-LC, 48 kHz, stereo: what Android's encoder sends.
        assert!(open_decoder(&[0x11, 0x90]).is_ok());
        assert!(open_decoder(&[0x11]).is_err());
    }

    #[test]
    fn keeps_only_the_newest_audio() {
        let mut queue = VecDeque::new();
        push_limited(&mut queue, (0..MAX_QUEUED_FRAMES + 5).map(|n| [n as f32; 2]));
        assert_eq!(queue.len(), MAX_QUEUED_FRAMES);
        assert_eq!(queue[0], [5.0; 2]);
    }

    #[test]
    fn plays_silence_when_empty_and_consumes_at_the_given_rate() {
        let mut resampler = Resampler { step: 2.0, position: 0.0 };
        let mut queue = VecDeque::new();
        assert_eq!(resampler.next(&mut queue), [0.0; 2]);
        queue.extend([[1.0; 2], [2.0; 2], [3.0; 2]]);
        assert_eq!(resampler.next(&mut queue), [1.0; 2]);
        assert_eq!(queue.len(), 1);
    }
}
