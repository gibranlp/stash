use crate::equalizer::{BANDS, Gains, sanitize};
use rodio::{Source, source::SeekError};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

#[derive(Default)]
pub struct GainsControl(AtomicU64);

impl GainsControl {
    pub fn set(&self, gains: Gains) {
        let mut bytes = [0; 8];
        for (byte, gain) in bytes.iter_mut().zip(sanitize(gains)) {
            *byte = gain as u8;
        }
        self.0.store(u64::from_le_bytes(bytes), Ordering::Relaxed);
    }

    fn read(&self) -> Gains {
        let bytes = self.0.load(Ordering::Relaxed).to_le_bytes();
        std::array::from_fn(|band| bytes[band] as i8)
    }
}

#[derive(Default, Clone, Copy)]
struct FilterState {
    z1: f32,
    z2: f32,
}

#[derive(Clone, Copy)]
struct PeakingFilter {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl PeakingFilter {
    fn new(frequency: f32, gain: i8, sample_rate: u32) -> Option<Self> {
        if gain == 0 || frequency >= sample_rate as f32 * 0.49 {
            return None;
        }
        let omega = std::f32::consts::TAU * frequency / sample_rate as f32;
        let (sin, cos) = omega.sin_cos();
        let alpha = sin / (2.0 * 0.8);
        let amplitude = 10_f32.powf(f32::from(gain) / 40.0);
        let a0 = 1.0 + alpha / amplitude;
        Some(Self {
            b0: (1.0 + alpha * amplitude) / a0,
            b1: -2.0 * cos / a0,
            b2: (1.0 - alpha * amplitude) / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha / amplitude) / a0,
        })
    }

    fn process(self, state: &mut FilterState, sample: f32) -> f32 {
        let output = self.b0 * sample + state.z1;
        state.z1 = self.b1 * sample - self.a1 * output + state.z2;
        state.z2 = self.b2 * sample - self.a2 * output;
        output
    }
}

pub struct Equalized<I> {
    input: I,
    control: Arc<GainsControl>,
    gains: Gains,
    filters: [Option<PeakingFilter>; BANDS.len()],
    state: Vec<[FilterState; BANDS.len()]>,
    sample_rate: u32,
    frame_countdown: u16,
    channel: usize,
    preamp: f32,
}

impl<I: Source<Item = f32>> Equalized<I> {
    pub fn new(input: I, control: Arc<GainsControl>) -> Self {
        let channel_count = usize::from(input.channels().max(1));
        Self {
            input,
            control,
            gains: [0; BANDS.len()],
            filters: [None; BANDS.len()],
            state: vec![[FilterState::default(); BANDS.len()]; channel_count],
            sample_rate: 0,
            frame_countdown: 0,
            channel: 0,
            preamp: 1.0,
        }
    }

    fn refresh_filters(&mut self) {
        let gains = self.control.read();
        let sample_rate = self.input.sample_rate();
        self.state.resize(
            usize::from(self.input.channels().max(1)),
            [FilterState::default(); BANDS.len()],
        );
        if self.sample_rate == sample_rate && self.gains == gains {
            return;
        }
        self.filters = std::array::from_fn(|index| {
            PeakingFilter::new(BANDS[index].0, gains[index], sample_rate)
        });
        for state in &mut self.state {
            for (index, band) in state.iter_mut().enumerate() {
                if self.sample_rate != sample_rate || self.gains[index] != gains[index] {
                    *band = FilterState::default();
                }
            }
        }
        let boost = gains
            .into_iter()
            .zip(self.filters)
            .filter_map(|(gain, filter)| filter.map(|_| gain))
            .max()
            .unwrap_or(0)
            .max(0);
        self.preamp = 10_f32.powf(-f32::from(boost) / 20.0);
        self.sample_rate = sample_rate;
        self.gains = gains;
    }
}

impl<I: Source<Item = f32>> Iterator for Equalized<I> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let mut sample = self.input.next()?;
        if self.channel == 0 && self.frame_countdown == 0 {
            self.refresh_filters();
            self.frame_countdown = 128;
        }
        if self.gains != [0; BANDS.len()] {
            sample *= self.preamp;
            for (filter, state) in self.filters.iter().zip(&mut self.state[self.channel]) {
                if let Some(filter) = filter {
                    sample = filter.process(state, sample);
                }
            }
            sample = sample.clamp(-1.0, 1.0);
        }
        self.channel += 1;
        if self.channel == self.state.len() {
            self.channel = 0;
            self.frame_countdown -= 1;
        }
        Some(sample)
    }
}

impl<I: Source<Item = f32>> Source for Equalized<I> {
    fn current_frame_len(&self) -> Option<usize> {
        self.input.current_frame_len()
    }
    fn channels(&self) -> u16 {
        self.input.channels()
    }
    fn sample_rate(&self) -> u32 {
        self.input.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.input.total_duration()
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.input.try_seek(position)?;
        self.state.fill([FilterState::default(); BANDS.len()]);
        self.channel = 0;
        self.frame_countdown = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equalizer_changes_running_audio_and_keeps_stereo_channels_independent() {
        let control = Arc::new(GainsControl::default());
        let samples: Vec<_> = (0..4096)
            .flat_map(|i| {
                let sample = (std::f32::consts::TAU * i as f32 / 48.0).sin() * 0.25;
                [sample, 0.0]
            })
            .collect();
        let source = rodio::buffer::SamplesBuffer::new(2, 48_000, samples.clone());
        let mut equalized = Equalized::new(source, Arc::clone(&control));
        assert_eq!(
            equalized.by_ref().take(512).collect::<Vec<_>>(),
            samples[..512]
        );

        control.set([0, 0, -12, 0, 0]);
        let output: Vec<_> = equalized.by_ref().take(4096).collect();
        assert!(output[2048..].iter().all(|sample| sample.abs() < 0.08));
        assert!(
            output
                .iter()
                .skip(1)
                .step_by(2)
                .all(|sample| *sample == 0.0)
        );

        control.set([0; 5]);
        equalized.try_seek(Duration::ZERO).unwrap();
        assert_eq!(equalized.take(512).collect::<Vec<_>>(), samples[..512]);
    }
}
