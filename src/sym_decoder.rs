use std::io::Cursor;
use std::sync::{Arc, OnceLock};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CodecRegistry, Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

fn codecs() -> &'static CodecRegistry {
    static REG: OnceLock<CodecRegistry> = OnceLock::new();
    REG.get_or_init(|| {
        let mut r = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut r);
        r.register_all::<symphonia_adapter_libopus::OpusDecoder>();
        r
    })
}

pub struct SymDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    start_ts: u64,
    n_frames: Option<u64>,
    packet_ts: u64,
    buf: Option<SampleBuffer<i16>>,
    pos: usize,
    pub channels: u16,
    pub sample_rate: u32,
}

impl SymDecoder {
    pub fn new(data: Arc<[u8]>, ext: Option<&str>) -> Result<Self, Error> {
        let mss = MediaSourceStream::new(Box::new(Cursor::new(data)), Default::default());

        let mut hint = Hint::new();
        if let Some(e) = ext {
            hint.with_extension(e);
        }

        let probed = symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )?;
        let format = probed.format;

        let track = format
            .tracks()
            .iter()
            .find(|t| {
                t.codec_params.codec != CODEC_TYPE_NULL
                    && (t.codec_params.sample_rate.is_some() || t.codec_params.channels.is_some())
            })
            .ok_or(Error::Unsupported("no audio track"))?;

        let track_id = track.id;
        let time_base = track.codec_params.time_base;
        let n_frames = track.codec_params.n_frames;
        let decoder = codecs().make(&track.codec_params, &DecoderOptions::default())?;

        let mut this = Self {
            format,
            decoder,
            track_id,
            time_base,
            start_ts: 0,
            n_frames,
            packet_ts: 0,
            buf: None,
            pos: 0,
            channels: 0,
            sample_rate: 0,
        };

        if !this.fill() {
            return Err(Error::DecodeError("no decodable packets"));
        }
        this.start_ts = this.packet_ts;
        Ok(this)
    }

    pub fn duration_secs(&self) -> Option<f64> {
        let time = self.time_base().calc_time(self.n_frames?);
        let seconds = time.seconds as f64 + time.frac;
        (seconds > 0.0).then_some(seconds)
    }

    fn time_base(&self) -> TimeBase {
        self.time_base.unwrap_or_else(|| TimeBase::new(1, self.sample_rate))
    }

    // Call on a fresh decoder so a failed seek cannot change the playing decoder.
    pub fn seek_to_frame(&mut self, frame: u64) -> Result<u64, Error> {
        if frame == 0 {
            return Ok(0);
        }

        let time_base = self.time_base();
        let rate = u64::from(self.sample_rate);
        let time = Time::new(frame / rate, (frame % rate) as f64 / rate as f64);
        let ts = self.start_ts.saturating_add(time_base.calc_timestamp(time));
        self.format.seek(SeekMode::Accurate, SeekTo::TimeStamp { ts, track_id: self.track_id })?;
        self.decoder.reset();
        self.buf = None;
        self.pos = 0;

        while self.fill() {
            let time = time_base.calc_time(self.packet_ts.saturating_sub(self.start_ts));
            let packet_frame = time.seconds.saturating_mul(rate)
                .saturating_add((time.frac * rate as f64).round() as u64);
            let skip_frames = frame.saturating_sub(packet_frame);
            let channels = usize::from(self.channels);
            let packet_frames = self.buf.as_ref().map_or(0, |buf| buf.samples().len() / channels);
            if skip_frames < packet_frames as u64 {
                self.pos = skip_frames as usize * channels;
                return Ok(packet_frame.max(frame));
            }
        }

        Err(Error::DecodeError("no audio at the requested position"))
    }

    fn fill(&mut self) -> bool {
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(_) => return false, 
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let need = decoded.capacity() * spec.channels.count();
                    if self.buf.as_ref().map_or(true, |b| b.capacity() < need) {
                        self.buf = Some(SampleBuffer::<i16>::new(decoded.capacity() as u64, spec));
                    }
                    if let Some(b) = self.buf.as_mut() {
                        b.copy_interleaved_ref(decoded);
                    }
                    self.pos = 0;
                    if self.channels == 0 {
                        self.channels = spec.channels.count() as u16;
                        self.sample_rate = spec.rate;
                    }
                    if self.buf.as_ref().map_or(0, |b| b.samples().len()) == 0 {
                        continue;
                    }
                    self.packet_ts = packet.ts();
                    return true;
                }
                Err(Error::DecodeError(_)) | Err(Error::IoError(_)) => continue,
                Err(_) => return false,
            }
        }
    }
}

impl Iterator for SymDecoder {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        loop {
            if let Some(b) = &self.buf {
                if let Some(s) = b.samples().get(self.pos) {
                    self.pos += 1;
                    return Some(*s);
                }
            }
            if !self.fill() {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_preserves_stereo_frame_alignment_in_a_subsecond_clip() {
        let frame_count = 4_000_i16;
        let data_size = u32::from(frame_count as u16) * 4;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + data_size).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes()); // PCM
        wav.extend(2_u16.to_le_bytes()); // stereo
        wav.extend(8_000_u32.to_le_bytes());
        wav.extend(32_000_u32.to_le_bytes());
        wav.extend(4_u16.to_le_bytes()); // bytes per frame
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data_size.to_le_bytes());
        for frame in 0..frame_count {
            wav.extend(frame.to_le_bytes());
            wav.extend((-frame).to_le_bytes());
        }

        let wav: Arc<[u8]> = wav.into();
        for frame in [0, 317, 2_411, frame_count - 1] {
            let mut decoder = SymDecoder::new(wav.clone(), Some("wav")).unwrap();
            assert_eq!(decoder.duration_secs(), Some(0.5));
            assert_eq!(decoder.seek_to_frame(frame as u64).unwrap(), frame as u64);
            assert_eq!(decoder.next(), Some(frame));
            assert_eq!(decoder.next(), Some(-frame));
            if frame == frame_count - 1 {
                assert_eq!(decoder.next(), None);
            }
        }
    }
}
