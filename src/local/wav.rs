use crate::audio::{dsp, recorder::parse_wav};
/// WAV PCM 16 бит → 16 кГц моно `f32` для `transcribe_run`.
pub fn wav_to_pcm16k_f32(wav: &[u8]) -> Result<Vec<f32>, String> {
    if wav.len() < 44 || u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize + 8 != wav.len() {
        return Err("нужен целый WAV".into());
    }
    let (rate, channels, data) = parse_wav(wav).ok_or_else(|| "некорректный WAV (нужен PCM 16 бит)".to_string())?;
    if !(8000..=384000).contains(&rate)
        || !(1..=32).contains(&channels)
        || data.is_empty()
        || !data.len().is_multiple_of(2 * usize::from(channels))
    {
        return Err("проверь частоту и число каналов WAV".into());
    }
    let ch = usize::from(channels);
    let mut mono = Vec::with_capacity(data.len() / (2 * ch));
    let samples: Vec<f32> =
        data.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0).collect();
    if ch == 1 {
        mono = samples;
    } else {
        for frame in samples.chunks(ch) {
            mono.push(frame.iter().sum::<f32>() / frame.len() as f32);
        }
    }
    if rate == dsp::TARGET_RATE {
        Ok(mono)
    } else {
        Ok(dsp::resample(&mono, rate, dsp::TARGET_RATE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_truncated_audio_and_zero_rate() {
        let w = dsp::wav(&[1; 16], 16000);
        assert!(wav_to_pcm16k_f32(&w[..w.len() - 2]).is_err());
        assert!(wav_to_pcm16k_f32(&dsp::wav(&[1; 16], 0)).is_err());
    }
    #[test]
    fn wav_roundtrip_to_f32() {
        let w = dsp::wav(&[0, 16384, -16384, 32767], 16_000);
        let pcm = wav_to_pcm16k_f32(&w).unwrap();
        assert_eq!(pcm.len(), 4);
        assert!((pcm[0] - 0.0).abs() < 1e-6);
        assert!((pcm[1] - 0.5).abs() < 1e-4);
        assert!((pcm[2] + 0.5).abs() < 1e-4);
        assert!((pcm[3] - 1.0).abs() < 1e-3);
    }
}
