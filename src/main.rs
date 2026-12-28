mod audio;
mod config;

use std::{
    path::PathBuf,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

use clap::Parser;
use config::Config;
use cpal::traits::{DeviceTrait, StreamTrait};
use log::{debug, error, info, warn};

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

    if let Err(err) = run_local_duplex(in_sel, out_sel, cli.duration) {
        error!("Falha no modo full-duplex local: {}", err);
        std::process::exit(1);
    }
}

fn run_local_duplex(
    input_sel: Option<&str>,
    output_sel: Option<&str>,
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

    let (out_cfg, out_fmt) =
        audio::output::select_output_config(&out_dev, audio::processing::DEFAULT_SAMPLE_RATE)?;

    let (prod, cons, stats) = audio::processing::create_bridge(
        out_cfg.sample_rate,
        out_cfg.channels,
        audio::processing::DEFAULT_BUFFER_MS,
    );

    let input_handle = audio::input::start_input(
        &in_dev,
        audio::processing::DEFAULT_SAMPLE_RATE,
        out_cfg.channels,
        prod,
        stats.clone(),
    )?;
    let output_handle = audio::output::start_output(&out_dev, out_cfg, out_fmt, cons, stats.clone())?;

    info!(
        "Entrada ativa: {} ({} Hz, {} ch, {})",
        in_label,
        input_handle.config.sample_rate,
        input_handle.config.channels,
        input_handle.sample_format
    );
    info!(
        "Saída ativa:   {} ({} Hz, {} ch, {})",
        out_label,
        output_handle.config.sample_rate,
        output_handle.config.channels,
        output_handle.sample_format
    );

    if input_handle.config.sample_rate != output_handle.config.sample_rate {
        warn!(
            "Taxas diferentes (entrada {} Hz != saída {} Hz); resampling ainda não implementado na Parte 3.",
            input_handle.config.sample_rate, output_handle.config.sample_rate
        );
    }

    info!("Full-duplex local iniciado (buffer {} ms). Pressione Ctrl+C para parar.", audio::processing::DEFAULT_BUFFER_MS);

    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut last_over = 0u64;
    let mut last_under = 0u64;

    loop {
        if stats.stream_error.load(Ordering::Acquire) {
            warn!("Encerrando após erro em stream de áudio (sem reconexão na Parte 3).");
            break;
        }
        if let Some(secs) = duration_secs {
            if start.elapsed() >= Duration::from_secs(secs) {
                info!("Tempo limite de {}s atingido. Encerrando.", secs);
                break;
            }
        }
        if last_report.elapsed() >= Duration::from_secs(2) {
            let over = stats.overruns.load(Ordering::Relaxed);
            let under = stats.underruns.load(Ordering::Relaxed);
            if over != last_over || under != last_under {
                info!(
                    "Buffer stats delta: overruns=+{} underruns=+{}",
                    over - last_over,
                    under - last_under
                );
                last_over = over;
                last_under = under;
            }
            last_report = Instant::now();
        }
        thread::sleep(Duration::from_millis(200));
    }

    let _ = input_handle.stream.pause();
    let _ = output_handle.stream.pause();
    drop(input_handle);
    drop(output_handle);

    if stats.stream_error.load(Ordering::Acquire) {
        return Err("stream de áudio encerrado por erro".to_string());
    }
    Ok(())
}
