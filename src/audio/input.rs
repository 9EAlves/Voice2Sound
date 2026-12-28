use std::sync::{atomic::Ordering, Arc};

use cpal::{
    traits::{DeviceTrait, StreamTrait},
    BufferSize, Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use ringbuf::HeapProd;

use super::processing::{
    push_frame_mapped, AudioParams, BridgeStats, ReturnOnDrop, MAX_STACK_CHANNELS,
};

pub struct InputHandle {
    pub stream: Stream,
    pub config: StreamConfig,
    pub sample_format: SampleFormat,
}

pub fn select_input_config(
    device: &Device,
    preferred_rate: u32,
) -> Result<(StreamConfig, SampleFormat), String> {
    if let Ok(ranges) = device.supported_input_configs() {
        let mut best: Option<(u8, u16, u32, SampleFormat)> = None;
        for range in ranges {
            if range.min_sample_rate() <= preferred_rate && preferred_rate <= range.max_sample_rate()
            {
                let fmt_rank = format_rank(range.sample_format());
                if fmt_rank == 0 {
                    continue;
                }
                let ch = range.channels();
                let ch_pref = if ch == 1 || ch == 2 { 1u16 } else { 0u16 };
                let candidate = (fmt_rank, ch_pref, preferred_rate, range.sample_format());
                let replace = match best {
                    None => true,
                    Some((br, bcp, _, _)) => (fmt_rank, ch_pref) > (br, bcp),
                };
                if replace {
                    best = Some(candidate);
                }
            }
        }
        if let Some((_, _, rate, fmt)) = best {
            // Re-lê para manter o número real de canais daquela faixa escolhida.
            if let Ok(ranges) = device.supported_input_configs() {
                if let Some(chosen) = ranges.into_iter().find(|r| {
                    r.sample_format() == fmt
                        && r.min_sample_rate() <= rate
                        && rate <= r.max_sample_rate()
                }) {
                    return Ok((
                        StreamConfig {
                            channels: chosen.channels(),
                            sample_rate: rate,
                            buffer_size: BufferSize::Default,
                        },
                        fmt,
                    ));
                }
            }
        }
    }

    let def = device
        .default_input_config()
        .map_err(|e| format!("falha ao obter config padrão de entrada: {e}"))?;
    Ok((
        StreamConfig {
            channels: def.channels(),
            sample_rate: def.sample_rate(),
            buffer_size: BufferSize::Default,
        },
        def.sample_format(),
    ))
}

pub fn start_input(
    device: &Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    out_channels: u16,
    prod: ReturnOnDrop<HeapProd<f32>>,
    params: Arc<AudioParams>,
    stats: Arc<BridgeStats>,
) -> Result<InputHandle, String> {
    let stream = match sample_format {
        SampleFormat::F32 => build_input::<f32>(device, config, out_channels, prod, params, stats),
        SampleFormat::I16 => build_input::<i16>(device, config, out_channels, prod, params, stats),
        SampleFormat::I32 => build_input::<i32>(device, config, out_channels, prod, params, stats),
        SampleFormat::U16 => build_input::<u16>(device, config, out_channels, prod, params, stats),
        other => return Err(format!("formato de entrada não suportado: {other}")),
    }?;
    stream
        .play()
        .map_err(|e| format!("falha ao iniciar captura: {e}"))?;
    Ok(InputHandle {
        stream,
        config,
        sample_format,
    })
}

fn build_input<T>(
    device: &Device,
    config: StreamConfig,
    out_channels: u16,
    mut prod: ReturnOnDrop<HeapProd<f32>>,
    params: Arc<AudioParams>,
    stats: Arc<BridgeStats>,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let in_ch = config.channels as usize;
    let out_ch = out_channels as usize;
    let err_stats = Arc::clone(&stats);

    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                if in_ch == 0 {
                    return;
                }
                let Some(rb_prod) = prod.get_mut() else {
                    return;
                };
                let gain = params.input_gain.get();
                let mut frame_buf = [0.0f32; MAX_STACK_CHANNELS];
                let copy_ch = in_ch.min(MAX_STACK_CHANNELS);
                let mut dropped = false;
                let mut peak = 0.0f32;
                let mut sum_sq = 0.0f32;
                let mut count = 0usize;

                for chunk in data.chunks_exact(in_ch) {
                    for (slot, &sample) in frame_buf[..copy_ch].iter_mut().zip(chunk.iter()) {
                        let s = (f32::from_sample(sample) * gain).clamp(-1.0, 1.0);
                        *slot = s;
                        let a = s.abs();
                        if a > peak {
                            peak = a;
                        }
                        sum_sq += s * s;
                        count += 1;
                    }
                    if !push_frame_mapped(rb_prod, copy_ch, out_ch, &frame_buf[..copy_ch]) {
                        dropped = true;
                    }
                }

                if count > 0 {
                    stats.input_meter.update(peak, (sum_sq / count as f32).sqrt());
                }
                if dropped {
                    stats.overruns.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |err| err_stats.record_input_error(&err),
            None,
        )
        .map_err(|e| format!("falha ao abrir stream de entrada: {e}"))
}

fn format_rank(fmt: SampleFormat) -> u8 {
    match fmt {
        SampleFormat::F32 => 4,
        SampleFormat::I16 => 3,
        SampleFormat::I32 => 2,
        SampleFormat::U16 => 1,
        _ => 0,
    }
}
