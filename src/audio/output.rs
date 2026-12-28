use std::sync::{atomic::Ordering, Arc};

use cpal::{
    traits::{DeviceTrait, StreamTrait},
    BufferSize, Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use ringbuf::HeapCons;

use super::processing::{pop_frame, BridgeStats};

const MAX_STACK_CHANNELS: usize = 16;

pub struct OutputHandle {
    pub stream: Stream,
    pub config: StreamConfig,
    pub sample_format: SampleFormat,
}

pub fn select_output_config(
    device: &Device,
    preferred_rate: u32,
) -> Result<(StreamConfig, SampleFormat), String> {
    if let Ok(ranges) = device.supported_output_configs() {
        let mut best: Option<(u8, u16, u32, SampleFormat)> = None;
        for range in ranges {
            if range.min_sample_rate() <= preferred_rate && preferred_rate <= range.max_sample_rate()
            {
                let fmt_rank = format_rank(range.sample_format());
                if fmt_rank == 0 {
                    continue;
                }
                let ch = range.channels();
                let ch_pref = if ch == 2 {
                    2u16
                } else if ch == 1 {
                    1u16
                } else {
                    0u16
                };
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
        if let Some((_, ch_pref, rate, fmt)) = best {
            let wanted_ch = match ch_pref {
                2 => 2,
                1 => 1,
                _ => 0,
            };
            if let Ok(ranges) = device.supported_output_configs() {
                if let Some(chosen) = ranges.into_iter().find(|r| {
                    r.sample_format() == fmt
                        && r.min_sample_rate() <= rate
                        && rate <= r.max_sample_rate()
                        && (wanted_ch == 0 || r.channels() == wanted_ch)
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
        .default_output_config()
        .map_err(|e| format!("falha ao obter config padrão de saída: {e}"))?;
    Ok((
        StreamConfig {
            channels: def.channels(),
            sample_rate: def.sample_rate(),
            buffer_size: BufferSize::Default,
        },
        def.sample_format(),
    ))
}

pub fn start_output(
    device: &Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    cons: HeapCons<f32>,
    stats: Arc<BridgeStats>,
) -> Result<OutputHandle, String> {
    let stream = match sample_format {
        SampleFormat::F32 => build_output::<f32>(device, config, cons, stats),
        SampleFormat::I16 => build_output::<i16>(device, config, cons, stats),
        SampleFormat::I32 => build_output::<i32>(device, config, cons, stats),
        SampleFormat::U16 => build_output::<u16>(device, config, cons, stats),
        other => return Err(format!("formato de saída não suportado: {other}")),
    }?;
    stream
        .play()
        .map_err(|e| format!("falha ao iniciar reprodução: {e}"))?;
    Ok(OutputHandle {
        stream,
        config,
        sample_format,
    })
}

fn build_output<T>(
    device: &Device,
    config: StreamConfig,
    mut cons: HeapCons<f32>,
    stats: Arc<BridgeStats>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let out_ch = config.channels as usize;
    let err_stats = Arc::clone(&stats);

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                if out_ch == 0 {
                    for s in data.iter_mut() {
                        *s = T::EQUILIBRIUM;
                    }
                    return;
                }
                let mut frame_buf = [0.0f32; MAX_STACK_CHANNELS];
                let pop_ch = out_ch.min(MAX_STACK_CHANNELS);
                let mut had_underrun = false;

                for chunk in data.chunks_exact_mut(out_ch) {
                    if pop_frame(&mut cons, pop_ch, &mut frame_buf[..pop_ch]) {
                        for (slot, &val) in chunk.iter_mut().zip(frame_buf[..pop_ch].iter()) {
                            *slot = T::from_sample(val);
                        }
                        for slot in chunk.iter_mut().skip(pop_ch) {
                            *slot = T::EQUILIBRIUM;
                        }
                    } else {
                        for slot in chunk.iter_mut() {
                            *slot = T::EQUILIBRIUM;
                        }
                        had_underrun = true;
                    }
                }

                if had_underrun {
                    stats.underruns.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |err| err_stats.record_output_error(&err),
            None,
        )
        .map_err(|e| format!("falha ao abrir stream de saída: {e}"))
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
