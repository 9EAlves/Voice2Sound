use std::{
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use ringbuf::{
    traits::{Consumer, Observer, Producer},
    HeapCons, HeapProd,
};
#[cfg(test)]
use ringbuf::{traits::Split, HeapRb};
use rubato::{
    audioadapter_buffers::direct::InterleavedSlice, Adjustable, Async, FixedAsync, PolynomialDegree,
    Resampler,
};

pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
pub const DEFAULT_BUFFER_MS: usize = 80;
pub const MAX_GAIN: f32 = 4.0;
pub const MAX_STACK_CHANNELS: usize = 16;

const DRIFT_TARGET_FILL: f64 = 0.40;
const DRIFT_DEADBAND: f64 = 0.10;
const DRIFT_EMA_ALPHA: f64 = 0.05;
const DRIFT_KP: f64 = 0.005;
const DRIFT_MAX_CORR: f64 = 0.002;

#[derive(Debug)]
pub struct AtomicGain {
    bits: AtomicU32,
}

impl AtomicGain {
    pub fn new(value: f32) -> Self {
        Self {
            bits: AtomicU32::new(clamp_gain(value).to_bits()),
        }
    }

    #[inline]
    pub fn get(&self) -> f32 {
        f32::from_bits(self.bits.load(Ordering::Relaxed))
    }

    #[allow(dead_code)]
    pub fn set(&self, value: f32) {
        self.bits.store(clamp_gain(value).to_bits(), Ordering::Relaxed);
    }
}

#[inline]
pub fn clamp_gain(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, MAX_GAIN)
    } else {
        1.0
    }
}

#[derive(Debug)]
pub struct AudioParams {
    pub input_gain: AtomicGain,
    pub output_volume: AtomicGain,
}

impl AudioParams {
    pub fn new(input_gain: f32, output_volume: f32) -> Self {
        Self {
            input_gain: AtomicGain::new(input_gain),
            output_volume: AtomicGain::new(output_volume),
        }
    }
}

#[derive(Debug, Default)]
pub struct LevelMeter {
    peak_bits: AtomicU32,
    rms_bits: AtomicU32,
}

impl LevelMeter {
    #[inline]
    pub fn update(&self, peak: f32, rms: f32) {
        let p = if peak.is_finite() { peak.max(0.0) } else { 0.0 };
        let r = if rms.is_finite() { rms.max(0.0) } else { 0.0 };
        let mut cur = self.peak_bits.load(Ordering::Relaxed);
        while p > f32::from_bits(cur) {
            match self.peak_bits.compare_exchange_weak(
                cur,
                p.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
        self.rms_bits.store(r.to_bits(), Ordering::Relaxed);
    }

    pub fn take_snapshot(&self) -> (f32, f32) {
        let peak = f32::from_bits(self.peak_bits.swap(0.0f32.to_bits(), Ordering::Relaxed));
        let rms = f32::from_bits(self.rms_bits.load(Ordering::Relaxed));
        (peak, rms)
    }
}

pub fn linear_to_dbfs(val: f32) -> f32 {
    if val <= 1e-6 {
        -96.0
    } else {
        20.0 * val.log10()
    }
}

/// Devolve `T` (ex.: `HeapProd`/`HeapCons`) a um slot compartilhado ao cair fora de escopo,
/// permitindo reiniciar apenas o stream afetado sem lock no callback de áudio.
pub struct ReturnOnDrop<T> {
    item: Option<T>,
    slot: Arc<Mutex<Option<T>>>,
}

impl<T> ReturnOnDrop<T> {
    pub fn new(item: T, slot: Arc<Mutex<Option<T>>>) -> Self {
        Self {
            item: Some(item),
            slot,
        }
    }

    #[inline]
    pub fn get_mut(&mut self) -> Option<&mut T> {
        self.item.as_mut()
    }
}

impl<T> Drop for ReturnOnDrop<T> {
    fn drop(&mut self) {
        if let Some(item) = self.item.take() {
            if let Ok(mut guard) = self.slot.lock() {
                *guard = Some(item);
            }
        }
    }
}

/// Backoff exponencial simples para reconexão de streams (200 ms até 3 s).
#[derive(Debug, Clone)]
pub struct Backoff {
    current_ms: u64,
    min_ms: u64,
    max_ms: u64,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            current_ms: 200,
            min_ms: 200,
            max_ms: 3_000,
        }
    }
}

impl Backoff {
    pub fn next_delay(&mut self) -> Duration {
        let d = Duration::from_millis(self.current_ms);
        self.current_ms = (self.current_ms.saturating_mul(2)).min(self.max_ms);
        d
    }

    pub fn reset(&mut self) {
        self.current_ms = self.min_ms;
    }
}

#[derive(Debug, Default)]
pub struct BridgeStats {
    pub overruns: AtomicU64,
    pub underruns: AtomicU64,
    pub input_error: AtomicBool,
    pub output_error: AtomicBool,
    pub resampler_error: AtomicBool,
    pub input_meter: LevelMeter,
    pub output_meter: LevelMeter,
    pub buffer_fill_permille: AtomicU32,
    pub drift_ppm: AtomicI32,
    input_error_logged: AtomicBool,
    output_error_logged: AtomicBool,
}

impl BridgeStats {
    pub fn record_input_error(&self, err: &dyn std::fmt::Display) {
        self.input_error.store(true, Ordering::Release);
        if !self.input_error_logged.swap(true, Ordering::Relaxed) {
            log::error!("Erro no stream de entrada: {}", err);
        }
    }

    pub fn record_output_error(&self, err: &dyn std::fmt::Display) {
        self.output_error.store(true, Ordering::Release);
        if !self.output_error_logged.swap(true, Ordering::Relaxed) {
            log::error!("Erro no stream de saída: {}", err);
        }
    }

    pub fn clear_input_error(&self) {
        self.input_error.store(false, Ordering::Release);
        self.input_error_logged.store(false, Ordering::Relaxed);
    }

    pub fn clear_output_error(&self) {
        self.output_error.store(false, Ordering::Release);
        self.output_error_logged.store(false, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
pub struct DriftController {
    smoothed_fill: f64,
    initialized: bool,
}

impl Default for DriftController {
    fn default() -> Self {
        Self {
            smoothed_fill: DRIFT_TARGET_FILL,
            initialized: false,
        }
    }
}

impl DriftController {
    /// Atualiza a ocupação suavizada e retorna o erro fora da banda morta.
    /// Valor positivo = buffer acima do alvo; negativo = abaixo do alvo.
    pub fn update_delta(&mut self, fill_ratio: f64) -> f64 {
        let clamped = fill_ratio.clamp(0.0, 1.0);
        if !self.initialized {
            self.smoothed_fill = clamped;
            self.initialized = true;
        } else {
            self.smoothed_fill += DRIFT_EMA_ALPHA * (clamped - self.smoothed_fill);
        }

        let err = self.smoothed_fill - DRIFT_TARGET_FILL;
        if err.abs() <= DRIFT_DEADBAND {
            return 0.0;
        }
        let excess = if err > 0.0 {
            err - DRIFT_DEADBAND
        } else {
            err + DRIFT_DEADBAND
        };
        (excess * DRIFT_KP).clamp(-DRIFT_MAX_CORR, DRIFT_MAX_CORR)
    }

    /// Passo de consumo na saída direta (mesma taxa): >1.0 quando cheio demais.
    pub fn output_consume_step(&mut self, fill_ratio: f64) -> f64 {
        1.0 + self.update_delta(fill_ratio)
    }

    /// Fator relativo no resampler (taxas diferentes): <1.0 quando cheio demais.
    pub fn resampler_rel_ratio(&mut self, fill_ratio: f64) -> f64 {
        1.0 - self.update_delta(fill_ratio)
    }
}

/// Leitor com interpolação fracionária suave para compensar clock drift quando in_rate == out_rate.
pub struct DriftReader {
    prev: [f32; MAX_STACK_CHANNELS],
    curr: [f32; MAX_STACK_CHANNELS],
    phase: f64,
    primed: bool,
    controller: DriftController,
}

impl Default for DriftReader {
    fn default() -> Self {
        Self {
            prev: [0.0; MAX_STACK_CHANNELS],
            curr: [0.0; MAX_STACK_CHANNELS],
            phase: 0.0,
            primed: false,
            controller: DriftController::default(),
        }
    }
}

impl DriftReader {
    /// Atualiza o passo a partir da ocupação atual e grava em `stats`.
    #[inline]
    pub fn compute_step(
        &mut self,
        occupied_samples: usize,
        capacity_samples: usize,
        stats: &BridgeStats,
    ) -> f64 {
        let fill = if capacity_samples == 0 {
            DRIFT_TARGET_FILL
        } else {
            occupied_samples as f64 / capacity_samples as f64
        };
        let step = self.controller.output_consume_step(fill);
        stats
            .buffer_fill_permille
            .store((fill * 1000.0).clamp(0.0, 1000.0) as u32, Ordering::Relaxed);
        stats
            .drift_ppm
            .store(((step - 1.0) * 1_000_000.0).round() as i32, Ordering::Relaxed);
        step
    }

    /// Lê um quadro aplicando passo fracionário suave sem descartar blocos audíveis.
    #[inline]
    pub fn pop_frame_drifted(
        &mut self,
        cons: &mut HeapCons<f32>,
        channels: usize,
        step: f64,
        out_frame: &mut [f32],
    ) -> bool {
        if channels == 0 {
            return false;
        }
        // Bypass exato quando está dentro da banda morta e fase zerada.
        if !self.primed && (step - 1.0).abs() < f64::EPSILON {
            return pop_frame(cons, channels, out_frame);
        }

        if !self.primed {
            if !pop_frame(cons, channels, &mut self.prev[..channels]) {
                return false;
            }
            if !pop_frame(cons, channels, &mut self.curr[..channels]) {
                out_frame[..channels].copy_from_slice(&self.prev[..channels]);
                self.phase = 0.0;
                return false;
            }
            self.phase = 0.0;
            self.primed = true;
        }

        let frac = self.phase as f32;
        let inv = 1.0 - frac;
        for ch in 0..channels {
            out_frame[ch] = self.prev[ch] * inv + self.curr[ch] * frac;
        }

        self.phase += step;
        while self.phase >= 1.0 {
            self.prev[..channels].copy_from_slice(&self.curr[..channels]);
            if !pop_frame(cons, channels, &mut self.curr[..channels]) {
                self.primed = false;
                self.phase = 0.0;
                return true;
            }
            self.phase -= 1.0;
        }
        true
    }
}

#[cfg(test)]
pub fn create_bridge(
    sample_rate: u32,
    out_channels: u16,
    buffer_ms: usize,
) -> (HeapProd<f32>, HeapCons<f32>, Arc<BridgeStats>) {
    let capacity = bridge_capacity_samples(sample_rate, out_channels, buffer_ms);
    let (prod, cons) = HeapRb::<f32>::new(capacity).split();
    (prod, cons, Arc::new(BridgeStats::default()))
}

pub fn bridge_capacity_samples(sample_rate: u32, out_channels: u16, buffer_ms: usize) -> usize {
    let ch = out_channels.max(1) as usize;
    let frames = (sample_rate as usize * buffer_ms / 1000).max(240);
    frames * ch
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

pub struct ResamplerWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ResamplerWorker {
    pub fn spawn(
        in_rate: u32,
        out_rate: u32,
        channels: u16,
        mut cons_in: HeapCons<f32>,
        mut prod_out: HeapProd<f32>,
        out_capacity_samples: usize,
        stats: Arc<BridgeStats>,
    ) -> Result<Self, String> {
        let ch = channels.max(1) as usize;
        let ratio = out_rate as f64 / in_rate as f64;
        let chunk_frames = (in_rate as usize * 5 / 1000).max(64);
        let mut resampler = Async::<f32>::new_poly(
            ratio,
            1.02,
            PolynomialDegree::Cubic,
            chunk_frames,
            ch,
            FixedAsync::Input,
        )
        .map_err(|e| format!("falha ao criar resampler rubato ({in_rate}->{out_rate} Hz): {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("v2s-resampler".to_string())
            .spawn(move || {
                let mut in_buf = vec![0.0f32; resampler.input_frames_max() * ch];
                let mut out_buf = vec![0.0f32; resampler.output_frames_max() * ch];
                let mut drift = DriftController::default();

                while !stop_flag.load(Ordering::Acquire)
                    && !stats.resampler_error.load(Ordering::Acquire)
                {
                    let need_frames = resampler.input_frames_next();
                    let need_samples = need_frames * ch;
                    if cons_in.occupied_len() < need_samples {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }

                    for slot in in_buf[..need_samples].iter_mut() {
                        *slot = cons_in.try_pop().unwrap_or(0.0);
                    }

                    let out_free = prod_out.vacant_len();
                    let out_occ = out_capacity_samples.saturating_sub(out_free);
                    let fill = if out_capacity_samples == 0 {
                        DRIFT_TARGET_FILL
                    } else {
                        out_occ as f64 / out_capacity_samples as f64
                    };
                    let rel_ratio = drift.resampler_rel_ratio(fill);
                    let _ = resampler.set_resample_ratio_relative(rel_ratio, true);
                    stats
                        .buffer_fill_permille
                        .store((fill * 1000.0).clamp(0.0, 1000.0) as u32, Ordering::Relaxed);
                    stats.drift_ppm.store(
                        ((rel_ratio - 1.0) * 1_000_000.0).round() as i32,
                        Ordering::Relaxed,
                    );

                    let out_frames_cap = out_buf.len() / ch;
                    let res = (|| {
                        let in_adapter = InterleavedSlice::new(&in_buf[..need_samples], ch, need_frames)
                            .map_err(|e| format!("{e}"))?;
                        let mut out_adapter =
                            InterleavedSlice::new_mut(&mut out_buf, ch, out_frames_cap)
                                .map_err(|e| format!("{e}"))?;
                        resampler
                            .process_into_buffer(&in_adapter, &mut out_adapter, None)
                            .map_err(|e| format!("{e}"))
                    })();

                    let out_frames = match res {
                        Ok((_, produced)) => produced,
                        Err(err) => {
                            log::error!("Erro no resampler rubato: {}", err);
                            stats.resampler_error.store(true, Ordering::Release);
                            break;
                        }
                    };

                    let mut dropped = false;
                    for frame in out_buf[..out_frames * ch].chunks_exact(ch) {
                        if !push_frame_mapped(&mut prod_out, ch, ch, frame) {
                            dropped = true;
                        }
                    }
                    if dropped {
                        stats.overruns.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .map_err(|e| format!("falha ao iniciar thread do resampler: {e}"))?;

        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ResamplerWorker {
    fn drop(&mut self) {
        self.stop();
    }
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
        let (mut prod, mut cons) = HeapRb::<f32>::new(3).split();
        assert!(push_frame_mapped(&mut prod, 2, 2, &[1.0, -1.0]));
        assert!(!push_frame_mapped(&mut prod, 2, 2, &[0.5, -0.5]));
        let mut out = [0.0f32; 2];
        assert!(pop_frame(&mut cons, 2, &mut out));
        assert_eq!(out, [1.0, -1.0]);
        assert!(!pop_frame(&mut cons, 2, &mut out));
    }

    #[test]
    fn atomic_gain_clamps_and_updates() {
        let g = AtomicGain::new(1.0);
        assert!((g.get() - 1.0).abs() < 1e-6);
        g.set(10.0);
        assert!((g.get() - MAX_GAIN).abs() < 1e-6);
        g.set(-2.0);
        assert!((g.get() - 0.0).abs() < 1e-6);
        g.set(f32::NAN);
        assert!((g.get() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn level_meter_reports_peak_and_rms() {
        let m = LevelMeter::default();
        m.update(0.8, 0.4);
        m.update(0.3, 0.2);
        let (peak, rms) = m.take_snapshot();
        assert!((peak - 0.8).abs() < 1e-6);
        assert!((rms - 0.2).abs() < 1e-6);
        let (peak2, _) = m.take_snapshot();
        assert!((peak2 - 0.0).abs() < 1e-6);
    }

    #[test]
    fn drift_controller_stays_in_deadband_and_clamps() {
        let mut dc = DriftController::default();
        assert!((dc.output_consume_step(0.40) - 1.0).abs() < 1e-9);
        assert!((dc.output_consume_step(0.45) - 1.0).abs() < 1e-9);
        let mut high = DriftController::default();
        let mut step = 1.0;
        for _ in 0..200 {
            step = high.output_consume_step(0.95);
        }
        assert!(step > 1.0 && step <= 1.0 + DRIFT_MAX_CORR + 1e-9);
        let mut low = DriftController::default();
        let mut ratio = 1.0;
        for _ in 0..200 {
            ratio = low.resampler_rel_ratio(0.05);
        }
        assert!(ratio > 1.0 && ratio <= 1.0 + DRIFT_MAX_CORR + 1e-9);
    }

    #[test]
    fn rubato_resamples_16k_and_44k1_to_48k() {
        for in_rate in [16_000u32, 44_100u32] {
            let out_rate = 48_000u32;
            let ch = 2u16;
            let (mut prod_in, cons_in, stats) = create_bridge(in_rate, ch, 200);
            let out_cap = bridge_capacity_samples(out_rate, ch, 200);
            let (prod_out, mut cons_out) = HeapRb::<f32>::new(out_cap).split();

            let mut worker = ResamplerWorker::spawn(
                in_rate,
                out_rate,
                ch,
                cons_in,
                prod_out,
                out_cap,
                stats.clone(),
            )
            .expect("resampler deve inicializar");

            // 50 ms de senoide de 440 Hz
            let in_frames = (in_rate as usize * 50) / 1000;
            for i in 0..in_frames {
                let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / in_rate as f32).sin() * 0.5;
                assert!(push_frame_mapped(&mut prod_in, 1, ch as usize, &[s]));
            }

            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let expected_min = (in_frames as f64 * (out_rate as f64 / in_rate as f64) * 0.7) as usize;
            let mut got = Vec::new();
            while got.len() / ch as usize <= expected_min && std::time::Instant::now() < deadline {
                while let Some(s) = cons_out.try_pop() {
                    got.push(s);
                }
                thread::sleep(Duration::from_millis(5));
            }
            worker.stop();

            assert!(!stats.resampler_error.load(Ordering::Acquire));
            let got_frames = got.len() / ch as usize;
            assert!(
                got_frames > expected_min,
                "{in_rate}->{out_rate}: esperado >{expected_min} quadros, obtido {got_frames}"
            );
            assert!(got.iter().all(|s| s.is_finite()));
        }
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let mut b = Backoff::default();
        assert_eq!(b.next_delay(), Duration::from_millis(200));
        assert_eq!(b.next_delay(), Duration::from_millis(400));
        assert_eq!(b.next_delay(), Duration::from_millis(800));
        assert_eq!(b.next_delay(), Duration::from_millis(1600));
        assert_eq!(b.next_delay(), Duration::from_millis(3000));
        assert_eq!(b.next_delay(), Duration::from_millis(3000));
        b.reset();
        assert_eq!(b.next_delay(), Duration::from_millis(200));
    }

    #[test]
    fn return_on_drop_restores_item_to_slot() {
        let slot: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
        {
            let mut guard = ReturnOnDrop::new(42u32, Arc::clone(&slot));
            if let Some(v) = guard.get_mut() {
                *v = 99;
            }
        }
        assert_eq!(*slot.lock().unwrap_or_else(|e| e.into_inner()), Some(99));
    }
}
