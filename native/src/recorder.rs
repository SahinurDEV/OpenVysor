//! Writes the phone's own H.264 video and AAC sound to MP4 without re-encoding, so recording
//! costs almost no CPU.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use mp4::{
    AacConfig, AudioObjectType, AvcConfig, Bytes, ChannelConfig, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, SampleFreqIndex,
    TrackConfig, TrackType,
};

const VIDEO_TRACK: u32 = 1;
const AUDIO_TRACK: u32 = 2;
/// Every AAC-LC frame holds this many samples per channel.
const AAC_FRAME_SAMPLES: u32 = 1024;
/// What the phone encodes sound at, as scrcpy-server does by default.
const AUDIO_BIT_RATE: u32 = 128_000;
const MICROSECONDS: u32 = 1_000_000;
const LAST_FRAME_MICROSECONDS: u32 = 16_667;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// Splits Annex B data into NAL units, without their start codes.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        if data[index..index + 3] == [0, 0, 1] {
            starts.push((index, index + 3));
            index += 3;
        } else {
            index += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(position, &(_, begin))| {
            let mut end = starts.get(position + 1).map_or(data.len(), |&(next, _)| next);
            // A four-byte start code leaves one zero behind.
            if position + 1 < starts.len() && end > begin && data[end - 1] == 0 {
                end -= 1;
            }
            &data[begin..end]
        })
        .filter(|unit| !unit.is_empty())
        .collect()
}

fn nal_type(unit: &[u8]) -> u8 {
    unit[0] & 0x1f
}

/// Length-prefixed frame data for MP4. Parameter sets live in the file header instead.
pub fn to_length_prefixed(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for unit in nal_units(data) {
        if !matches!(nal_type(unit), NAL_SPS | NAL_PPS) {
            out.extend_from_slice(&(unit.len() as u32).to_be_bytes());
            out.extend_from_slice(unit);
        }
    }
    out
}

fn parameter_set(config: &[u8], kind: u8) -> Option<Vec<u8>> {
    nal_units(config).into_iter().find(|unit| nal_type(unit) == kind).map(<[u8]>::to_vec)
}

/// Reads the AudioSpecificConfig the phone sends before its first AAC frame.
pub fn aac_config(config: &[u8]) -> Result<AacConfig, String> {
    let [first, second, ..] = *config else { return Err("the sound setup is too short".to_string()) };
    let profile = AudioObjectType::try_from(first >> 3).map_err(|_| "unknown AAC profile".to_string())?;
    let freq_index = SampleFreqIndex::try_from(((first & 0x07) << 1) | (second >> 7)).map_err(|_| "unknown sample rate".to_string())?;
    let chan_conf = ChannelConfig::try_from((second >> 3) & 0x0f).map_err(|_| "unknown channel layout".to_string())?;
    Ok(AacConfig { bitrate: AUDIO_BIT_RATE, profile, freq_index, chan_conf })
}

struct PendingFrame {
    pts: u64,
    is_sync: bool,
    bytes: Vec<u8>,
}

pub struct Recorder {
    writer: Mp4Writer<BufWriter<File>>,
    path: PathBuf,
    first_pts: u64,
    pending: Option<PendingFrame>,
    /// The sound track's sample rate, when the recording has sound.
    audio_rate: Option<u32>,
}

impl Recorder {
    /// `audio` is the phone's AAC setup, when sound is on; without it the file has video only.
    pub fn create(path: &Path, width: u32, height: u32, config: &[u8], first_pts: u64, audio: Option<&[u8]>) -> Result<Self, String> {
        let (Some(seq_param_set), Some(pic_param_set)) =
            (parameter_set(config, NAL_SPS), parameter_set(config, NAL_PPS))
        else {
            return Err("the stream has no H.264 parameter sets".to_string());
        };
        let brand = |name: &str| name.parse().map_err(|_| "invalid MP4 brand".to_string());
        let file = File::create(path).map_err(|error| error.to_string())?;
        let header = Mp4Config {
            major_brand: brand("isom")?,
            minor_version: 512,
            compatible_brands: vec![brand("isom")?, brand("iso2")?, brand("avc1")?, brand("mp41")?],
            timescale: 1000,
        };
        let mut writer = Mp4Writer::write_start(BufWriter::new(file), &header).map_err(|error| error.to_string())?;
        writer
            .add_track(&TrackConfig {
                track_type: TrackType::Video,
                timescale: MICROSECONDS,
                language: "und".to_string(),
                media_conf: MediaConfig::AvcConfig(AvcConfig {
                    width: width as u16,
                    height: height as u16,
                    seq_param_set,
                    pic_param_set,
                }),
            })
            .map_err(|error| error.to_string())?;
        let audio_rate = match audio.map(aac_config) {
            Some(Ok(aac)) => {
                let rate = aac.freq_index.freq();
                writer
                    .add_track(&TrackConfig {
                        track_type: TrackType::Audio,
                        timescale: rate,
                        language: "und".to_string(),
                        media_conf: MediaConfig::AacConfig(aac),
                    })
                    .map_err(|error| error.to_string())?;
                Some(rate)
            }
            Some(Err(error)) => {
                log::warn!("recording without sound: {error}");
                None
            }
            None => None,
        };
        Ok(Self { writer, path: path.to_path_buf(), first_pts, pending: None, audio_rate })
    }

    /// A frame's duration is only known once the next one arrives, so each is held back by one.
    pub fn add_frame(&mut self, pts: u64, is_sync: bool, annex_b: &[u8]) -> Result<(), String> {
        let frame = PendingFrame { pts, is_sync, bytes: to_length_prefixed(annex_b) };
        if let Some(previous) = self.pending.replace(frame) {
            let duration = pts.saturating_sub(previous.pts).clamp(1, u64::from(u32::MAX)) as u32;
            self.write(previous, duration)?;
        }
        Ok(())
    }

    fn write(&mut self, frame: PendingFrame, duration: u32) -> Result<(), String> {
        let sample = Mp4Sample {
            start_time: frame.pts.saturating_sub(self.first_pts),
            duration,
            rendering_offset: 0,
            is_sync: frame.is_sync,
            bytes: Bytes::from(frame.bytes),
        };
        self.writer.write_sample(VIDEO_TRACK, &sample).map_err(|error| error.to_string())
    }

    /// Adds one AAC frame. Sound from before the first video frame is left out.
    pub fn add_audio(&mut self, pts: u64, frame: &[u8]) -> Result<(), String> {
        let Some(rate) = self.audio_rate else { return Ok(()) };
        if pts < self.first_pts {
            return Ok(());
        }
        let sample = Mp4Sample {
            start_time: (pts - self.first_pts) * u64::from(rate) / u64::from(MICROSECONDS),
            duration: AAC_FRAME_SAMPLES,
            rendering_offset: 0,
            is_sync: true,
            bytes: Bytes::copy_from_slice(frame),
        };
        self.writer.write_sample(AUDIO_TRACK, &sample).map_err(|error| error.to_string())
    }

    pub fn finish(mut self) -> Result<PathBuf, String> {
        if let Some(frame) = self.pending.take() {
            self.write(frame, LAST_FRAME_MICROSECONDS)?;
        }
        self.writer.write_end().map_err(|error| error.to_string())?;
        Ok(self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 8, 0, 0, 0, 1, 0x65, 7];
        let units = nal_units(&data);
        assert_eq!(units, vec![&[0x67, 9][..], &[0x68, 8][..], &[0x65, 7][..]]);
    }

    #[test]
    fn frames_drop_parameter_sets_and_gain_lengths() {
        let data = [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x65, 7, 6];
        assert_eq!(to_length_prefixed(&data), vec![0, 0, 0, 3, 0x65, 7, 6]);
    }

    #[test]
    fn writes_a_playable_header_and_rejects_missing_config() {
        let folder = std::env::temp_dir().join(format!("openvysor-rec-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("test.mp4");
        assert!(Recorder::create(&path, 2, 2, &[0, 0, 1, 0x65], 0, None).is_err());

        let config = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1f, 0, 0, 0, 1, 0x68, 0xce];
        let mut recorder = Recorder::create(&path, 2, 2, &config, 100, None).unwrap();
        recorder.add_frame(100, true, &[0, 0, 0, 1, 0x65, 1]).unwrap();
        recorder.add_frame(200, false, &[0, 0, 0, 1, 0x41, 2]).unwrap();
        let written = recorder.finish().unwrap();

        let bytes = std::fs::read(written).unwrap();
        assert_eq!(&bytes[4..8], b"ftyp");
        assert!(bytes.windows(4).any(|window| window == b"moov"));
        assert!(!bytes.windows(4).any(|window| window == b"mp4a"));
    }

    #[test]
    fn reads_the_phones_sound_setup() {
        // AAC-LC, 48 kHz, stereo: what Android's encoder sends.
        let aac = aac_config(&[0x11, 0x90]).unwrap();
        assert_eq!(aac.profile, AudioObjectType::AacLowComplexity);
        assert_eq!(aac.freq_index.freq(), 48_000);
        assert_eq!(aac.chan_conf, ChannelConfig::Stereo);
        assert!(aac_config(&[0x11]).is_err());
    }

    #[test]
    fn records_sound_beside_the_video() {
        let folder = std::env::temp_dir().join(format!("openvysor-rec-sound-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let config = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1f, 0, 0, 0, 1, 0x68, 0xce];
        let mut recorder = Recorder::create(&folder.join("sound.mp4"), 2, 2, &config, 100, Some(&[0x11, 0x90])).unwrap();
        recorder.add_audio(50, &[9, 9]).unwrap();
        recorder.add_frame(100, true, &[0, 0, 0, 1, 0x65, 1]).unwrap();
        recorder.add_audio(120, &[1, 2, 3]).unwrap();
        recorder.add_frame(200, false, &[0, 0, 0, 1, 0x41, 2]).unwrap();
        let bytes = std::fs::read(recorder.finish().unwrap()).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(bytes.windows(4).any(|window| window == b"mp4a"));
        assert!(bytes.windows(4).any(|window| window == b"esds"));
    }

    #[test]
    fn a_recording_stopped_before_any_sound_still_saves() {
        let folder = std::env::temp_dir().join(format!("openvysor-rec-quiet-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let config = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1f, 0, 0, 0, 1, 0x68, 0xce];
        let mut recorder = Recorder::create(&folder.join("quiet.mp4"), 2, 2, &config, 100, Some(&[0x11, 0x90])).unwrap();
        recorder.add_frame(100, true, &[0, 0, 0, 1, 0x65, 1]).unwrap();
        let saved = recorder.finish();
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(saved.is_ok(), "{saved:?}");
    }
}
