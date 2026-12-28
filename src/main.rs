mod audio;
mod config;

use std::path::PathBuf;

use clap::Parser;
use config::Config;
use log::{debug, info};

#[derive(Debug, Parser)]
#[command(name = "voice2sound", version, about)]
struct Cli {
    /// Caminho alternativo para o arquivo de configuração TOML.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Lista dispositivos de entrada e saída de áudio disponíveis.
    #[arg(long)]
    list_devices: bool,
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cli = Cli::parse();

    if cli.list_devices {
        match audio::devices::list_devices() {
            Ok(list) => audio::devices::print_devices(&list),
            Err(err) => {
                log::error!("Falha ao listar dispositivos de áudio: {}", err);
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
                log::warn!("Falha ao ler {}: {}. Usando padrões.", path.display(), err);
                Config::default()
            }
        },
        None => {
            log::warn!("Diretório de configuração indisponível. Usando padrões.");
            Config::default()
        }
    };

    debug!("Configuração efetiva: {:?}", cfg);
    info!("Voice2Sound inicializado (use --list-devices para listar dispositivos).");
}
