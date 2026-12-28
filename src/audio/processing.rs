use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

use ringbuf::{
    traits::{Consumer, Observer, Producer, Split},
    HeapCons, HeapProd, HeapRb,
};

pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
pub const DEFAULT_BUFFER_MS: usize = 80;

#[derive(Debug, Default)]
pub struct BridgeStats {
    pub overruns: AtomicU64,
    pub underruns: AtomicU64,
    pub stream_error: AtomicBool,
    input_error_logged: AtomicBool,
    output_error_logged: AtomicBool,
}

impl BridgeStats {
    pub fn record_input_error(&self, err: &dyn std::fmt::Display) {
        self.stream_error.store(true, Ordering::Release);
        if !self.input_error_logged.swap(true, Ordering::Relaxed) {
            log::error!("Erro no stream de entrada: {}", err);
        }
    }

    pub fn record_output_error(&self, err: &dyn std::fmt::Display) {
        self.stream_error.store(true, Ordering::Release);
        if !self.output_error_logged.swap(true, Ordering::Relaxed) {
            log::error!("Erro no stream de saída: {}", err);
        }
    }
}

pub fn create_bridge(
    sample_rate: u32,
    out_channels: u16,
    buffer_ms: usize,
) -> (HeapProd<f32>, HeapCons<f32>, Arc<BridgeStats>) {
    let ch = out_channels.max(1) as usize;
    let frames = (sample_rate as usize * buffer_ms / 1000).max(240);
    let capacity = frames * ch;
    let (prod, cons) = HeapRb::<f32>::new(capacity).split();
    (prod, cons, Arc::new(BridgeStats::default()))
}

/// Envia um quadro inteiro mapeado para `out_channels`.
/// Retorna `false` se o buffer não tiver espaço para o quadro completo (evita troca L/R).
#[inline]
pub fn push_frame_mapped(
    prod: &mut HeapProd<f32>,
    in_channels: usize,
    out_channels: usize,
    frame: &[f32],
) -> bool {
    if in_channels == 0 || out_channels == 0 || prod.vacant_len() < out_channels {
        return false;
    }

    if in_channels == out_channels {
        for &s in &frame[..out_channels] {
            let _ = prod.try_push(s);
        }
    } else if in_channels == 1 {
        let mono = frame[0];
        for _ in 0..out_channels {
            let _ = prod.try_push(mono);
        }
    } else if out_channels == 1 {
        let mut sum = 0.0f32;
        for &s in &frame[..in_channels] {
            sum += s;
        }
        let _ = prod.try_push(sum / in_channels as f32);
    } else {
        for ch in 0..out_channels {
            let sample = if ch < in_channels { frame[ch] } else { 0.0 };
            let _ = prod.try_push(sample);
        }
    }

    true
}

/// Lê um quadro inteiro de `out_channels` amostras.
/// Retorna `false` em underrun (caller deve emitir silêncio sem desalinhar canais).
#[inline]
pub fn pop_frame(cons: &mut HeapCons<f32>, out_channels: usize, out_frame: &mut [f32]) -> bool {
    if out_channels == 0 || cons.occupied_len() < out_channels {
        return false;
    }
    for slot in out_frame.iter_mut().take(out_channels) {
        *slot = cons.try_pop().unwrap_or(0.0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_to_stereo_duplicates_channel() {
        let (mut prod, mut cons, _) = create_bridge(48_000, 2, 10);
        assert!(push_frame_mapped(&mut prod, 1, 2, &[0.5]));
        let mut out = [0.0f32; 2];
        assert!(pop_frame(&mut cons, 2, &mut out));
        assert_eq!(out, [0.5, 0.5]);
    }

    #[test]
    fn stereo_to_mono_averages_channels() {
        let (mut prod, mut cons, _) = create_bridge(48_000, 1, 10);
        assert!(push_frame_mapped(&mut prod, 2, 1, &[0.2, 0.6]));
        let mut out = [0.0f32; 1];
        assert!(pop_frame(&mut cons, 1, &mut out));
        assert!((out[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn overrun_drops_whole_frame_without_swapping_channels() {
        let (mut prod, mut cons, _) = HeapRb::<f32>::new(3).split_pair();
        assert!(push_frame_mapped(&mut prod, 2, 2, &[1.0, -1.0]));
        assert!(!push_frame_mapped(&mut prod, 2, 2, &[0.5, -0.5]));
        let mut out = [0.0f32; 2];
        assert!(pop_frame(&mut cons, 2, &mut out));
        assert_eq!(out, [1.0, -1.0]);
        assert!(!pop_frame(&mut cons, 2, &mut out));
    }

    trait SplitPair {
        fn split_pair(self) -> (HeapProd<f32>, HeapCons<f32>, Arc<BridgeStats>);
    }

    impl SplitPair for HeapRb<f32> {
        fn split_pair(self) -> (HeapProd<f32>, HeapCons<f32>, Arc<BridgeStats>) {
            let (p, c) = self.split();
            (p, c, Arc::new(BridgeStats::default()))
        }
    }
}
