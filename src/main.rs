mod audio;
mod config;

use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant},
};

use clap::Parser;
use config::Config;
use cpal::traits::{DeviceTrait, StreamTrait};
use log::{debug, error, info, warn};
use ringbuf::{traits::Split, HeapRb};

#[derive(Debug, Parser)]
#[command(name = "voice2sound", version, about)]
struct Cli {
    /// Caminho alternativo para o arquivo de configuração TOML.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Lista dispositivos de entrada e saída de áudio disponíveis.
    #[arg(long)]
    list_devices: bool,

    /// Dispositivo de entrada (id, nome ou trecho; padrão: sistema ou config.toml).
    #[arg(short, long)]
    input: Option<String>,

    /// Dispositivo de saída (id, nome ou trecho; padrão: sistema ou config.toml).
    #[arg(short, long)]
    output: Option<String>,

    /// Ganho de entrada linear (0.0 a 4.0; padrão: config.toml ou 1.0).
    #[arg(long)]
    input_gain: Option<f32>,

    /// Volume de saída linear (0.0 a 4.0; padrão: config.toml ou 1.0).
    #[arg(long)]
    output_volume: Option<f32>,

    /// Encerra automaticamente após N segundos (útil para testes).
    #[arg(long)]
    duration: Option<u64>,
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cli = Cli::parse();

    if cli.list_devices {
        match audio::devices::list_devices() {
            Ok(list) => audio::devices::print_devices(&list),
            Err(err) => {
                error!("Falha ao listar dispositivos de áudio: {}", err);
                std::process::exit(1);
            }
        }
        return;
    }

    let cfg_path = cli.config.or_else(Config::default_path);
    let cfg = match cfg_path.as_deref() {
        Some(path) => match Config::load(path) {
            Ok(cfg) => {
                info!("Configuração carregada de {}", path.display());
                cfg
            }
            Err(err) => {
                warn!("Falha ao ler {}: {}. Usando padrões.", path.display(), err);
                Config::default()
            }
        },
        None => {
            warn!("Diretório de configuração indisponível. Usando padrões.");
            Config::default()
        }
    };
    debug!("Configuração efetiva: {:?}", cfg);

    let in_sel = cli.input.as_deref().or(cfg.devices.input.as_deref());
    let out_sel = cli.output.as_deref().or(cfg.devices.output.as_deref());
    let input_gain = cli.input_gain.unwrap_or(cfg.audio.input_gain);
    let output_volume = cli.output_volume.unwrap_or(cfg.audio.output_volume);

    if let Err(err) = run_local_duplex(in_sel, out_sel, input_gain, output_volume, cli.duration) {
        error!("Falha no modo full-duplex local: {}", err);
        std::process::exit(1);
    }
}

fn run_local_duplex(
    input_sel: Option<&str>,
    output_sel: Option<&str>,
    input_gain: f32,
    output_volume: f32,
    duration_secs: Option<u64>,
) -> Result<(), String> {
    let in_dev = audio::devices::find_input_device(input_sel)?;
    let out_dev = audio::devices::find_output_device(output_sel)?;

    let in_label = in_dev
        .id()
        .map(|i| i.to_string())
        .unwrap_or_else(|_| "<entrada>".to_string());
    let out_label = out_dev
        .id()
        .map(|i| i.to_string())
        .unwrap_or_else(|_| "<saída>".to_string());

    let (in_cfg, in_fmt) =
        audio::input::select_input_config(&in_dev, audio::processing::DEFAULT_SAMPLE_RATE)?;
    let (out_cfg, out_fmt) =
        audio::output::select_output_config(&out_dev, audio::processing::DEFAULT_SAMPLE_RATE)?;

    let params = Arc::new(audio::processing::AudioParams::new(input_gain, output_volume));
    let out_cap = audio::processing::bridge_capacity_samples(
        out_cfg.sample_rate,
        out_cfg.channels,
        audio::processing::DEFAULT_BUFFER_MS,
    );
    let stats = Arc::new(audio::processing::BridgeStats::default());
    let needs_resample = in_cfg.sample_rate != out_cfg.sample_rate;

    let (input_handle, output_handle, mut resampler_worker) = if needs_resample {
        let in_cap = audio::processing::bridge_capacity_samples(
            in_cfg.sample_rate,
            out_cfg.channels,
            audio::processing::DEFAULT_BUFFER_MS,
        );
        let (prod_in, cons_in) = HeapRb::<f32>::new(in_cap).split();
        let (prod_out, cons_out) = HeapRb::<f32>::new(out_cap).split();

        let worker = audio::processing::ResamplerWorker::spawn(
            in_cfg.sample_rate,
            out_cfg.sample_rate,
            out_cfg.channels,
            cons_in,
            prod_out,
            out_cap,
            stats.clone(),
        )?;
        let inp = audio::input::start_input(
            &in_dev,
            in_cfg,
            in_fmt,
            out_cfg.channels,
            prod_in,
            params.clone(),
            stats.clone(),
        )?;
        let out = audio::output::start_output(
            &out_dev,
            out_cfg,
            out_fmt,
            cons_out,
            out_cap,
            false,
            params.clone(),
            stats.clone(),
        )?;
        (inp, out, Some(worker))
    } else {
        let (prod, cons) = HeapRb::<f32>::new(out_cap).split();
        let inp = audio::input::start_input(
            &in_dev,
            in_cfg,
            in_fmt,
            out_cfg.channels,
            prod,
            params.clone(),
            stats.clone(),
        )?;
        let out = audio::output::start_output(
            &out_dev,
            out_cfg,
            out_fmt,
            cons,
            out_cap,
            true,
            params.clone(),
            stats.clone(),
        )?;
        (inp, out, None)
    };

    info!(
        "Entrada ativa: {} ({} Hz, {} ch, {}, ganho {:.2}x)",
        in_label,
        input_handle.config.sample_rate,
        input_handle.config.channels,
        input_handle.sample_format,
        params.input_gain.get()
    );
    info!(
        "Saída ativa:   {} ({} Hz, {} ch, {}, volume {:.2}x)",
        out_label,
        output_handle.config.sample_rate,
        output_handle.config.channels,
        output_handle.sample_format,
        params.output_volume.get()
    );
    if needs_resample {
        info!(
            "Resampler rubato ativo: {} Hz -> {} Hz (cubic, drift adaptativo)",
            in_cfg.sample_rate, out_cfg.sample_rate
        );
    } else {
        info!(
            "Mesma taxa ({} Hz): bypass direto com compensação suave de drift",
            out_cfg.sample_rate
        );
    }
    info!(
        "Full-duplex local iniciado (buffer {} ms). Pressione Ctrl+C para parar.",
        audio::processing::DEFAULT_BUFFER_MS
    );

    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut last_over = 0u64;
    let mut last_under = 0u64;

    loop {
        if stats.stream_error.load(Ordering::Acquire) {
            warn!("Encerrando após erro em stream de áudio (sem reconexão na Parte 4).");
            break;
        }
        if let Some(secs) = duration_secs {
            if start.elapsed() >= Duration::from_secs(secs) {
                info!("Tempo limite de {}s atingido. Encerrando.", secs);
                break;
            }
        }
        if last_report.elapsed() >= Duration::from_secs(2) {
            let (in_peak, in_rms) = stats.input_meter.take_snapshot();
            let (out_peak, out_rms) = stats.output_meter.take_snapshot();
            let fill = stats.buffer_fill_permille.load(Ordering::Relaxed) as f32 / 10.0;
            let drift_ppm = stats.drift_ppm.load(Ordering::Relaxed);
            let over = stats.overruns.load(Ordering::Relaxed);
            let under = stats.underruns.load(Ordering::Relaxed);
            info!(
                "VU in={:+.1}/{:+.1} dBFS out={:+.1}/{:+.1} dBFS | buf={:.1}% drift={:+} ppm | xrun=+{}o/+{}u",
                audio::processing::linear_to_dbfs(in_peak),
                audio::processing::linear_to_dbfs(in_rms),
                audio::processing::linear_to_dbfs(out_peak),
                audio::processing::linear_to_dbfs(out_rms),
                fill,
                drift_ppm,
                over - last_over,
                under - last_under
            );
            last_over = over;
            last_under = under;
            last_report = Instant::now();
        }
        thread::sleep(Duration::from_millis(200));
    }

    let _ = input_handle.stream.pause();
    let _ = output_handle.stream.pause();
    if let Some(worker) = resampler_worker.as_mut() {
        worker.stop();
    }
    drop(input_handle);
    drop(output_handle);

    if stats.stream_error.load(Ordering::Acquire) {
        return Err("stream de áudio encerrado por erro".to_string());
    }
    Ok(())
}
