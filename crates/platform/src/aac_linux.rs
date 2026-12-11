//! AAC-LC para Linux con el codificador Rust de SoundKit.
//!
//! AudioToolbox devuelve un access unit AAC crudo por bloque; SoundKit publica
//! ADTS, así que esta fachada retira las cabeceras ADTS para conservar el mismo
//! contrato sin exponer FFI al crate principal.

use soundkit_aac::{AacLcEncoder, AacLcEncoderConfig};

pub struct AacEncoder {
    encoder: AacLcEncoder,
    sample_rate: u32,
    output_rate: u32,
    channels: u32,
    frames_per_packet: u32,
    /// Posición racional del siguiente sample de salida en unidades de entrada:
    /// `pos_num / output_rate` muestras de entrada respecto al bloque actual.
    pos_num: i64,
    prev: Vec<f32>,
    pending: Vec<f32>,
    resampled: Vec<f32>,
    out: Vec<u8>,
    raw: Vec<u8>,
}

impl AacEncoder {
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if sample_rate == 0 || output_rate == 0 || !(1..=2).contains(&channels) || frames_per_packet != 1024 {
            return Err(-50);
        }
        let config = AacLcEncoderConfig::new(output_rate, channels as u8, bitrate_bps).map_err(|_| -50)?;
        let encoder = AacLcEncoder::new(config).map_err(|_| -50)?;
        Ok(Self {
            encoder,
            sample_rate,
            output_rate,
            channels,
            frames_per_packet,
            pos_num: 0,
            prev: vec![0.0; channels as usize],
            pending: Vec::with_capacity(4096),
            resampled: Vec::with_capacity(4096),
            out: Vec::with_capacity(8192),
            raw: Vec::with_capacity(8192),
        })
    }

    pub fn leading_frames(&self) -> u32 {
        // Retardo de análisis habitual de AAC-LC. AudioToolbox lo reporta con
        // `kAudioConverterPrimeInfo`; SoundKit no lo expone aún.
        1024
    }

    pub fn reset(&mut self) {
        self.encoder.reset();
        self.pos_num = 0;
        self.prev.fill(0.0);
        self.pending.clear();
        self.resampled.clear();
        self.out.clear();
        self.raw.clear();
    }

    /// Remuestrea linealmente un bloque de entrada y alimenta el AAC cuando hay
    /// 1024 frames a la frecuencia de salida. Es una aproximación CPU sencilla
    /// para las dos frecuencias que usa la app (48/44,1 kHz), no un resampler
    /// de máxima calidad; ese trabajo pertenece a una futura capa de audio Linux.
    fn resample(&mut self, pcm: &[f32]) {
        if self.sample_rate == self.output_rate {
            self.pending.extend_from_slice(pcm);
            return;
        }
        let channels = self.channels as usize;
        let frames = pcm.len() / channels;
        let out_rate = i64::from(self.output_rate);
        self.resampled.clear();
        loop {
            let index = self.pos_num.div_euclid(out_rate);
            if index + 1 >= frames as i64 {
                break;
            }
            let frac = self.pos_num.rem_euclid(out_rate) as f32 / out_rate as f32;
            for ch in 0..channels {
                let first = if index < 0 { self.prev[ch] } else { pcm[index as usize * channels + ch] };
                let next_index = index + 1;
                let second = if next_index < 0 { self.prev[ch] } else { pcm[next_index as usize * channels + ch] };
                self.resampled.push(first + (second - first) * frac);
            }
            self.pos_num += i64::from(self.sample_rate);
        }
        if frames > 0 {
            for ch in 0..channels {
                self.prev[ch] = pcm[(frames - 1) * channels + ch];
            }
        }
        self.pos_num -= frames as i64 * out_rate;
        self.pending.extend_from_slice(&self.resampled);
    }

    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let samples = (self.frames_per_packet as usize).saturating_mul(self.channels as usize);
        if pcm.len() != samples {
            return Err(-50);
        }
        self.resample(pcm);
        if self.pending.len() < samples {
            return Ok(None);
        }
        let block: Vec<f32> = self.pending.drain(..samples).collect();
        self.out.clear();
        self.encoder.push_f32_adts(&block, &mut self.out).map_err(|_| -1)?;
        if self.out.is_empty() {
            return Ok(None);
        }
        self.raw.clear();
        let mut pos = 0usize;
        while pos + 7 <= self.out.len() {
            if self.out[pos] != 0xFF || self.out[pos + 1] & 0xF0 != 0xF0 {
                return Err(-1);
            }
            let protection_absent = self.out[pos + 1] & 1;
            let header = if protection_absent == 1 { 7 } else { 9 };
            let frame_len = ((usize::from(self.out[pos + 3] & 3)) << 11)
                | (usize::from(self.out[pos + 4]) << 3)
                | (usize::from(self.out[pos + 5]) >> 5);
            if frame_len < header || pos + frame_len > self.out.len() {
                return Err(-1);
            }
            self.raw.extend_from_slice(&self.out[pos + header..pos + frame_len]);
            pos += frame_len;
        }
        if pos != self.out.len() || self.raw.is_empty() {
            return Err(-1);
        }
        Ok(Some(&self.raw))
    }
}
