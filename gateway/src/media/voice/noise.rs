//! Spectral subtraction with 50% overlap-add. The sine windows are power
//! complementary. Noise estimates are frozen during active speech.
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use std::sync::Arc;
struct Lane {
    last: Vec<f32>,
    tail: Vec<f32>,
    floor: Vec<f32>,
}
pub(super) struct Denoiser {
    analysis: Arc<dyn Fft<f32>>,
    synthesis: Arc<dyn Fft<f32>>,
    buffer: Vec<Complex32>,
    scratch: Vec<Complex32>,
    lanes: Vec<Lane>,
    window: Vec<f32>,
}
impl Denoiser {
    pub fn new(n: usize, channels: usize) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let analysis = planner.plan_fft_forward(n);
        let synthesis = planner.plan_fft_inverse(n);
        let scratch = vec![
            Complex32::default();
            analysis
                .get_inplace_scratch_len()
                .max(synthesis.get_inplace_scratch_len())
        ];
        Self {
            analysis,
            synthesis,
            scratch,
            buffer: vec![Complex32::default(); n],
            lanes: (0..channels)
                .map(|_| Lane {
                    last: vec![0.; n / 2],
                    tail: vec![0.; n / 2],
                    floor: vec![0.; n],
                })
                .collect(),
            window: (0..n)
                .map(|i| (std::f32::consts::PI * (i as f32 + 0.5) / n as f32).sin())
                .collect(),
        }
    }
    pub fn filter(&mut self, pcm: &mut [i16], channels: usize, voiced: bool) {
        let n = self.buffer.len();
        let half = n / 2;
        for chunk in pcm.chunks_exact_mut(half * channels) {
            for (side, lane) in self.lanes.iter_mut().enumerate() {
                for i in 0..half {
                    self.buffer[i] = Complex32::new(lane.last[i] * self.window[i], 0.);
                    lane.last[i] = f32::from(chunk[i * channels + side]);
                    self.buffer[i + half] =
                        Complex32::new(lane.last[i] * self.window[i + half], 0.);
                }
                self.analysis
                    .process_with_scratch(&mut self.buffer, &mut self.scratch);
                for (bin, noise) in self.buffer.iter_mut().zip(&mut lane.floor) {
                    let power = bin.norm_sqr();
                    if !voiced {
                        *noise += 0.08 * (power - *noise);
                    }
                    let gain = (1. - 2.0 * *noise / (power + 1.)).clamp(0.08, 1.);
                    *bin *= gain;
                }
                self.synthesis
                    .process_with_scratch(&mut self.buffer, &mut self.scratch);
                for i in 0..half {
                    let sample = lane.tail[i] + self.buffer[i].re * self.window[i] / n as f32;
                    chunk[i * channels + side] = sample.round() as i16;
                    lane.tail[i] = self.buffer[i + half].re * self.window[i + half] / n as f32;
                }
            }
        }
    }
}
