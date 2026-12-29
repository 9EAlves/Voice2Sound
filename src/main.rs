mod audio;
mod config;

use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use clap::Parser;
use config::Config;
use cpal::traits::{DeviceTrait, StreamTrait};
use log::{debug, error, info, warn};
use ringbuf::{traits::{Observer, Split}, HeapCons, HeapProd, HeapRb};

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

    /// Modo de teste UDP: dois processos trocam pacotes e mostram contadores.
    #[arg(long)]
    udp_test: bool,

    /// Modo receptor do microfone do celular (Parte 7): recebe UDP do app
    /// Android e escreve o PCM no sink voice2sound-mic-sink.
    #[arg(long)]
    android_mic: bool,

    /// Modo emissor de áudio do PC (Parte 8): captura o monitor de
    /// voice2sound-speaker e envia UDP estéreo para o celular.
    #[arg(long)]
    pc_audio: bool,

    /// Modo full-duplex (Parte 9, M3): microfone do celular -> PC
    /// E áudio do PC -> celular num único processo, com medição de
    /// latência (RTT), reconexão automática e reinício de streams.
    #[arg(long)]
    full_duplex: bool,

    /// Monitoramento do microfone (correção da Parte 9, fix 5):
    /// mistura o áudio do microfone do celular no áudio do PC
    /// enviado ao celular, para ouvir a própria voz e testar a
    /// qualidade dela. Desligado por padrão: sem ele, a voz nunca
    /// aparece no áudio do celular.
    #[arg(long)]
    monitor_mic: bool,

    /// IP do par remoto no modo UDP (padrão: config.toml ou 127.0.0.1).
    #[arg(long)]
    remote_ip: Option<String>,

    /// Porta do par remoto no modo UDP (padrão: config.toml ou 4051).
    #[arg(long)]
    remote_port: Option<u16>,

    /// Porta local de escuta no modo UDP (padrão: config.toml ou 4052).
    #[arg(long)]
    listen_port: Option<u16>,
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

    if cli.udp_test {
        let remote_ip = cli
            .remote_ip
            .as_deref()
            .unwrap_or(cfg.network.remote_ip.as_str());
        let remote_port = cli.remote_port.unwrap_or(cfg.network.audio_out_port);
        let listen_port = cli.listen_port.unwrap_or(cfg.network.audio_in_port);
        let duration = cli.duration.unwrap_or(10);
        if let Err(err) = run_udp_test(remote_ip, remote_port, listen_port, duration) {
            error!("Falha no teste UDP: {}", err);
            std::process::exit(1);
        }
        return;
    }

    if cli.android_mic {
        let remote_ip = cli
            .remote_ip
            .as_deref()
            .unwrap_or(cfg.network.remote_ip.as_str());
        let remote_port = cli.remote_port.unwrap_or(cfg.network.audio_out_port);
        let listen_port = cli.listen_port.unwrap_or(cfg.network.audio_in_port);
        // Saída padrão: rota PipeWire (alsa:pipewire), que leva o PCM ao
        // sink padrão — configure-o como voice2sound-mic-sink (ver docs).
        let out_sel = cli
            .output
            .as_deref()
            .or(cfg.devices.output.as_deref())
            .unwrap_or("alsa:pipewire");
        let input_gain = cli.input_gain.unwrap_or(cfg.audio.input_gain);
        if let Err(err) = run_android_mic(
            remote_ip,
            remote_port,
            listen_port,
            out_sel,
            input_gain,
            cli.duration,
        ) {
            error!("Falha no modo microfone do celular: {}", err);
            std::process::exit(1);
        }
        return;
    }

    if cli.pc_audio {
        let remote_ip = cli
            .remote_ip
            .as_deref()
            .unwrap_or(cfg.network.remote_ip.as_str());
        // PC envia para a porta de escuta do celular (audio_out_port = 4051)
        // e escuta heartbeats na sua porta local (audio_in_port = 4052).
        let remote_port = cli.remote_port.unwrap_or(cfg.network.audio_out_port);
        let listen_port = cli.listen_port.unwrap_or(cfg.network.audio_in_port);
        // Entrada padrão: o monitor de voice2sound-speaker. Se o CPAL não
        // expuser o monitor por esse nome, use --input default depois de
        // `pactl set-default-source voice2sound-speaker.monitor`.
        let in_sel = cli
            .input
            .as_deref()
            .or(cfg.devices.input.as_deref())
            .unwrap_or("voice2sound-speaker");
        let output_volume = cli.output_volume.unwrap_or(cfg.audio.output_volume);
        if let Err(err) = run_pc_audio(
            remote_ip,
            remote_port,
            listen_port,
            in_sel,
            output_volume,
            cli.duration,
        ) {
            error!("Falha no modo áudio do PC: {}", err);
            std::process::exit(1);
        }
        return;
    }

    if cli.full_duplex {
        let remote_ip = cli
            .remote_ip
            .as_deref()
            .unwrap_or(cfg.network.remote_ip.as_str());
        let remote_port = cli.remote_port.unwrap_or(cfg.network.audio_out_port);
        let listen_port = cli.listen_port.unwrap_or(cfg.network.audio_in_port);
        let in_sel = cli
            .input
            .as_deref()
            .or(cfg.devices.input.as_deref())
            .unwrap_or("voice2sound-speaker");
        let out_sel = cli
            .output
            .as_deref()
            .or(cfg.devices.output.as_deref())
            .unwrap_or("alsa:pipewire");
        let input_gain = cli.input_gain.unwrap_or(cfg.audio.input_gain);
        let output_volume = cli.output_volume.unwrap_or(cfg.audio.output_volume);
        if let Err(err) = run_full_duplex(
            remote_ip,
            remote_port,
            listen_port,
            in_sel,
            out_sel,
            input_gain,
            output_volume,
            cli.monitor_mic,
            cli.duration,
        ) {
            error!("Falha no modo full-duplex: {}", err);
            std::process::exit(1);
        }
        return;
    }

    let in_sel = cli.input.as_deref().or(cfg.devices.input.as_deref());
    let out_sel = cli.output.as_deref().or(cfg.devices.output.as_deref());
    let input_gain = cli.input_gain.unwrap_or(cfg.audio.input_gain);
    let output_volume = cli.output_volume.unwrap_or(cfg.audio.output_volume);

    if let Err(err) = run_local_duplex(in_sel, out_sel, input_gain, output_volume, cli.duration) {
        error!("Falha no modo full-duplex local: {}", err);
        std::process::exit(1);
    }
}

struct DuplexSession {
    input_handle: Option<audio::input::InputHandle>,
    output_handle: Option<audio::output::OutputHandle>,
    resampler_worker: Option<audio::processing::ResamplerWorker>,
    prod_slot: Arc<Mutex<Option<HeapProd<f32>>>>,
    cons_slot: Arc<Mutex<Option<HeapCons<f32>>>>,
    stats: Arc<audio::processing::BridgeStats>,
    params: Arc<audio::processing::AudioParams>,
    in_rate: u32,
    out_rate: u32,
    out_channels: u16,
    out_cap: usize,
    needs_resample: bool,
    input_id: String,
    output_id: String,
}

impl DuplexSession {
    fn open(
        input_sel: Option<&str>,
        output_sel: Option<&str>,
        params: Arc<audio::processing::AudioParams>,
        stats: Arc<audio::processing::BridgeStats>,
    ) -> Result<Self, String> {
        let in_dev = audio::devices::find_input_device(input_sel)?;
        let out_dev = audio::devices::find_output_device(output_sel)?;

        let input_id = dev_label(&in_dev, "<entrada>");
        let output_id = dev_label(&out_dev, "<saída>");

        let (in_cfg, in_fmt) =
            audio::input::select_input_config(&in_dev, audio::processing::DEFAULT_SAMPLE_RATE)?;
        let (out_cfg, out_fmt) =
            audio::output::select_output_config(&out_dev, audio::processing::DEFAULT_SAMPLE_RATE)?;

        let out_cap = audio::processing::bridge_capacity_samples(
            out_cfg.sample_rate,
            out_cfg.channels,
            audio::processing::DEFAULT_BUFFER_MS,
        );
        let needs_resample = in_cfg.sample_rate != out_cfg.sample_rate;
        let prod_slot = Arc::new(Mutex::new(None));
        let cons_slot = Arc::new(Mutex::new(None));

        stats.clear_input_error();
        stats.clear_output_error();
        stats.resampler_error.store(false, Ordering::Release);

        let (prod, cons, worker) = if needs_resample {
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
            (prod_in, cons_out, Some(worker))
        } else {
            let (prod, cons) = HeapRb::<f32>::new(out_cap).split();
            (prod, cons, None)
        };

        let input_handle = audio::input::start_input(
            &in_dev,
            in_cfg,
            in_fmt,
            out_cfg.channels,
            audio::processing::ReturnOnDrop::new(prod, Arc::clone(&prod_slot)),
            params.clone(),
            stats.clone(),
        )?;
        let output_handle = audio::output::start_output(
            &out_dev,
            out_cfg,
            out_fmt,
            audio::processing::ReturnOnDrop::new(cons, Arc::clone(&cons_slot)),
            out_cap,
            !needs_resample,
            params.clone(),
            stats.clone(),
        )?;

        info!(
            "Entrada ativa: {} ({} Hz, {} ch, {}, ganho {:.2}x)",
            input_id,
            input_handle.config.sample_rate,
            input_handle.config.channels,
            input_handle.sample_format,
            params.input_gain.get()
        );
        info!(
            "Saída ativa:   {} ({} Hz, {} ch, {}, volume {:.2}x)",
            output_id,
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

        Ok(Self {
            input_handle: Some(input_handle),
            output_handle: Some(output_handle),
            resampler_worker: worker,
            prod_slot,
            cons_slot,
            stats,
            params,
            in_rate: in_cfg.sample_rate,
            out_rate: out_cfg.sample_rate,
            out_channels: out_cfg.channels,
            out_cap,
            needs_resample,
            input_id,
            output_id,
        })
    }

    fn restart_input(&mut self, input_sel: Option<&str>) -> Result<bool, String> {
        if let Some(h) = self.input_handle.take() {
            let _ = h.stream.pause();
            drop(h);
        }
        let in_dev = audio::devices::find_input_device(input_sel)?;
        let (in_cfg, in_fmt) =
            audio::input::select_input_config(&in_dev, audio::processing::DEFAULT_SAMPLE_RATE)?;
        // Se a taxa de entrada mudou (ex.: headset BT HFP), sinaliza rebuild completo.
        if in_cfg.sample_rate != self.in_rate {
            return Ok(false);
        }
        let Some(prod) = take_slot_wait(&self.prod_slot, Duration::from_millis(500)) else {
            return Ok(false);
        };
        let input_id = dev_label(&in_dev, "<entrada>");
        self.stats.clear_input_error();
        let h = audio::input::start_input(
            &in_dev,
            in_cfg,
            in_fmt,
            self.out_channels,
            audio::processing::ReturnOnDrop::new(prod, Arc::clone(&self.prod_slot)),
            self.params.clone(),
            self.stats.clone(),
        )?;
        self.input_id = input_id;
        info!(
            "Entrada reiniciada: {} ({} Hz, {} ch, {})",
            self.input_id, h.config.sample_rate, h.config.channels, h.sample_format
        );
        self.input_handle = Some(h);
        Ok(true)
    }

    fn restart_output(&mut self, output_sel: Option<&str>) -> Result<bool, String> {
        if let Some(h) = self.output_handle.take() {
            let _ = h.stream.pause();
            drop(h);
        }
        let out_dev = audio::devices::find_output_device(output_sel)?;
        let (out_cfg, out_fmt) =
            audio::output::select_output_config(&out_dev, audio::processing::DEFAULT_SAMPLE_RATE)?;
        if out_cfg.sample_rate != self.out_rate || out_cfg.channels != self.out_channels {
            return Ok(false);
        }
        let Some(cons) = take_slot_wait(&self.cons_slot, Duration::from_millis(500)) else {
            return Ok(false);
        };
        let output_id = dev_label(&out_dev, "<saída>");
        self.stats.clear_output_error();
        let h = audio::output::start_output(
            &out_dev,
            out_cfg,
            out_fmt,
            audio::processing::ReturnOnDrop::new(cons, Arc::clone(&self.cons_slot)),
            self.out_cap,
            !self.needs_resample,
            self.params.clone(),
            self.stats.clone(),
        )?;
        self.output_id = output_id;
        info!(
            "Saída reiniciada: {} ({} Hz, {} ch, {})",
            self.output_id, h.config.sample_rate, h.config.channels, h.sample_format
        );
        self.output_handle = Some(h);
        Ok(true)
    }

    fn shutdown(&mut self) {
        if let Some(h) = self.input_handle.take() {
            let _ = h.stream.pause();
            drop(h);
        }
        if let Some(h) = self.output_handle.take() {
            let _ = h.stream.pause();
            drop(h);
        }
        if let Some(worker) = self.resampler_worker.as_mut() {
            worker.stop();
        }
    }
}

impl Drop for DuplexSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn dev_label(dev: &cpal::Device, fallback: &str) -> String {
    dev.id()
        .map(|i| i.to_string())
        .unwrap_or_else(|_| fallback.to_string())
}

fn follows_default(sel: Option<&str>) -> bool {
    match sel.map(str::trim) {
        None | Some("") => true,
        Some(s) => s.eq_ignore_ascii_case("default"),
    }
}

fn take_slot_wait<T>(slot: &Arc<Mutex<Option<T>>>, timeout: Duration) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(mut guard) = slot.lock() {
            if let Some(item) = guard.take() {
                return Some(item);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn run_udp_test(
    remote_ip: &str,
    remote_port: u16,
    listen_port: u16,
    duration_secs: u64,
) -> Result<(), String> {
    use audio::udp::{
        bytes_to_i16, i16_to_bytes, JitterBuffer, SessionState, UdpStats, UdpTransport,
        FRAME_SAMPLES, PKT_AUDIO,
    };

    let remote: std::net::SocketAddr = format!("{}:{}", remote_ip, remote_port)
        .parse()
        .map_err(|e| format!("endereço remoto inválido {}:{}: {}", remote_ip, remote_port, e))?;
    let stats = Arc::new(UdpStats::default());
    let mut transport = UdpTransport::bind(listen_port, remote, Arc::clone(&stats))
        .map_err(|e| format!("falha ao abrir UDP na porta {}: {}", listen_port, e))?;

    info!(
        "Teste UDP: escutando :{}, enviando para {} ({}s). Rode o outro processo com as portas trocadas.",
        listen_port, remote, duration_secs
    );

    // Thread de envio: um quadro de 5 ms a cada 5 ms + heartbeat, usando
    // o próprio UdpTransport (exercita send_audio/send_heartbeat_if_due).
    let mut sender_transport = UdpTransport::bind(0, remote, Arc::clone(&stats))
        .map_err(|e| format!("falha ao abrir socket de envio: {}", e))?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_tx = Arc::clone(&stop);
    let sender = thread::spawn(move || {
        let mut counter: u32 = 0;
        // Falha de envio repetida (ex.: UDP bloqueado na VM) é logada 1x.
        let mut send_err_logged = false;
        while !stop_tx.load(Ordering::Relaxed) {
            let samples: Vec<i16> = (0..FRAME_SAMPLES)
                .map(|i| ((counter as i32 * 100 + i as i32) % 2000 - 1000) as i16)
                .collect();
            let pcm = i16_to_bytes(&samples);
            if let Err(err) = sender_transport.send_audio(false, &pcm) {
                if !send_err_logged {
                    warn!("Falha ao enviar quadro UDP: {}", err);
                    send_err_logged = true;
                }
            } else {
                send_err_logged = false;
            }
            if let Err(err) = sender_transport.send_heartbeat_if_due() {
                if !send_err_logged {
                    warn!("Falha ao enviar heartbeat UDP: {}", err);
                    send_err_logged = true;
                }
            }
            counter = counter.wrapping_add(1);
            thread::sleep(Duration::from_millis(5));
        }
    });

    let mut jb = JitterBuffer::new(1);
    let mut last_seq: Option<u16> = None;
    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut last_state = SessionState::Waiting;

    while start.elapsed() < Duration::from_secs(duration_secs) {
        match transport.recv_packet() {
            Ok(Some((pkt, _from))) => {
                if pkt.kind == PKT_AUDIO {
                    if let Some(prev) = last_seq {
                        let gap = audio::udp::seq_diff(pkt.seq, prev);
                        if gap > 1 {
                            stats
                                .lost
                                .fetch_add((gap - 1) as u64, Ordering::Relaxed);
                        } else if gap < 0 {
                            stats.out_of_order.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    last_seq = Some(pkt.seq);
                    match bytes_to_i16(&pkt.payload) {
                        Ok(samples) => match jb.push(pkt.seq, &samples) {
                            audio::udp::PushOutcome::Late => {
                                stats.dropped_late.fetch_add(1, Ordering::Relaxed);
                            }
                            audio::udp::PushOutcome::Duplicate => {
                                // Duplicado: descartado silenciosamente.
                            }
                            audio::udp::PushOutcome::Accepted => {}
                        },
                        Err(err) => warn!("Payload PCM inválido: {}", err),
                    }
                    while let Some(frame) = jb.pop_frame() {
                        if frame.plc {
                            stats.plc_frames.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(err) => warn!("Erro ao receber UDP: {}", err),
        }
        let state = transport.session_state();
        if state != last_state {
            info!("Sessão UDP: {:?} -> {:?}", last_state, state);
            last_state = state;
        }
        if last_report.elapsed() >= Duration::from_secs(2) {
            info!(
                "UDP {} | jitter alvo={} quadros buffer={} descartes_atraso={} | sessão={:?} ultimo_rx={:?}",
                stats.summary(),
                jb.target_frames(),
                jb.buffered_frames(),
                jb.late_drops(),
                transport.session_state(),
                transport.last_rx_ago()
            );
            last_report = Instant::now();
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = sender.join();
    info!("Teste UDP encerrado. {}", stats.summary());
    Ok(())
}

/// Parte 7 (M1): recebe o microfone do celular por UDP e escreve o PCM
/// na saída de áudio do PC, para o Discord/Meet enxergar o microfone
/// como "Voice2Sound-Mic".
///
/// Rota do áudio no Linux (correção da Parte 9, fix 5): o CPAL
/// escreve na rota PipeWire (`alsa:pipewire`), mas o app move o seu
/// próprio sink-input para o `voice2sound-mic-sink` com `pactl`
/// (ver `src/audio/routing.rs`) — não depende mais do sink padrão.
/// Se o `pactl` não estiver disponível, caia no manual:
///
/// ```text
/// pactl set-default-sink voice2sound-mic-sink
/// ```
///
/// A fonte `voice2sound-mic` (remap de `voice2sound-mic-sink.monitor`)
/// é o que os apps veem como microfone.
fn run_android_mic(
    remote_ip: &str,
    remote_port: u16,
    listen_port: u16,
    output_sel: &str,
    input_gain: f32,
    duration_secs: Option<u64>,
) -> Result<(), String> {
    use audio::processing::{
        bridge_capacity_samples, push_frame_mapped, AudioParams, BridgeStats,
        DEFAULT_BUFFER_MS, DEFAULT_SAMPLE_RATE,
    };
    use audio::udp::{
        bytes_to_i16, JitterBuffer, SessionState, UdpStats, UdpTransport, FRAME_BYTES_MONO,
        FRAME_BYTES_STEREO, PKT_AUDIO, SAMPLE_RATE,
    };

    let remote: std::net::SocketAddr = format!("{}:{}", remote_ip, remote_port)
        .parse()
        .map_err(|e| format!("endereço do celular inválido {}:{}: {}", remote_ip, remote_port, e))?;
    let stats = Arc::new(UdpStats::default());
    let mut transport = UdpTransport::bind(listen_port, remote, Arc::clone(&stats))
        .map_err(|e| format!("falha ao abrir UDP na porta {}: {}", listen_port, e))?;
    info!(
        "Microfone do celular: escutando :{}, heartbeats para {} (celular). Rode o app Android apontando para este PC.",
        listen_port, transport.remote()
    );

    // Saída CPAL para o sink virtual (via rota PipeWire).
    let out_dev = audio::devices::find_output_device(Some(output_sel))?;
    let (out_cfg, out_fmt) =
        audio::output::select_output_config(&out_dev, SAMPLE_RATE)?;
    if out_cfg.sample_rate != SAMPLE_RATE {
        return Err(format!(
            "saída '{}' não aceita {} Hz (escolhida {} Hz); o protótipo é fixo em 48 kHz",
            output_sel, SAMPLE_RATE, out_cfg.sample_rate
        ));
    }
    let out_channels = out_cfg.channels;
    let out_cap = bridge_capacity_samples(
        DEFAULT_SAMPLE_RATE,
        out_channels,
        DEFAULT_BUFFER_MS,
    );
    let params = Arc::new(AudioParams::new(input_gain, 1.0));
    let bridge_stats = Arc::new(BridgeStats::default());
    let (mut prod, cons) = HeapRb::<f32>::new(out_cap).split();
    let cons_slot = Arc::new(Mutex::new(None));
    let output_handle = audio::output::start_output(
        &out_dev,
        out_cfg,
        out_fmt,
        audio::processing::ReturnOnDrop::new(cons, Arc::clone(&cons_slot)),
        out_cap,
        true,
        params.clone(),
        bridge_stats.clone(),
    )?;
    info!(
        "Saída ativa: {} ({} Hz, {} ch, {}, ganho do mic {:.2}x). O roteamento explícito (correção da Parte 9, fix 5) move a saída deste processo para o voice2sound-mic-sink, sem depender do sink padrão.",
        dev_label(&out_dev, "<saída>"),
        output_handle.config.sample_rate,
        output_handle.config.channels,
        output_handle.sample_format,
        input_gain
    );

    // Correção da Parte 9, fix 5: garante que a saída deste
    // processo vá para o voice2sound-mic-sink (ver routing.rs).
    // Fix 9: espera o stream aparecer e ser movido antes do
    // primeiro quadro de áudio.
    let mut router = audio::routing::Router::new();
    router.ensure_before_first_frame(true, false, Duration::from_millis(2000));

    let mut jb: Option<JitterBuffer> = None;
    let mut jb_channels: u16 = 1;
    let mut last_seq: Option<u16> = None;
    let mut last_played_seq: Option<u16> = None;
    let mut last_state = SessionState::Waiting;
    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut frames_played: u64 = 0;
    let mut hb_err_logged = false;

    loop {
        if let Some(secs) = duration_secs {
            if start.elapsed() >= Duration::from_secs(secs) {
                info!("Tempo limite de {}s atingido. Encerrando.", secs);
                break;
            }
        }

        match transport.recv_packet() {
            Ok(Some((pkt, from))) => {
                // Aprende o endereço real do celular (porta de origem).
                if transport.remote() != from {
                    transport.set_remote(from);
                    info!("Celular detectado em {}", from);
                }
                if pkt.kind == PKT_AUDIO {
                    if let Some(prev) = last_seq {
                        let gap = audio::udp::seq_diff(pkt.seq, prev);
                        if gap > 1 {
                            stats
                                .lost
                                .fetch_add((gap - 1) as u64, Ordering::Relaxed);
                        } else if gap < 0 {
                            stats.out_of_order.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    last_seq = Some(pkt.seq);
                    let stereo = pkt.is_stereo();
                    let in_channels: u16 = if stereo { 2 } else { 1 };
                    let expected_len = if stereo {
                        FRAME_BYTES_STEREO
                    } else {
                        FRAME_BYTES_MONO
                    };
                    if pkt.payload.len() != expected_len {
                        warn!(
                            "Pacote de áudio seq={} com {} bytes (esperado {}); descartado.",
                            pkt.seq,
                            pkt.payload.len(),
                            expected_len
                        );
                        continue;
                    }
                    if jb.is_none() {
                        jb = Some(JitterBuffer::new(in_channels));
                        jb_channels = in_channels;
                        info!(
                            "Primeiro quadro do celular: seq={} {} ({} bytes).",
                            pkt.seq,
                            if stereo { "estéreo" } else { "mono" },
                            pkt.payload.len()
                        );
                    }
                    match bytes_to_i16(&pkt.payload) {
                        Ok(samples) => {
                            // VU do microfone (antes do ganho).
                            let mut peak = 0.0f32;
                            let mut sum_sq = 0.0f32;
                            for &s in &samples {
                                let v = (s as f32 / 32768.0).abs();
                                if v > peak {
                                    peak = v;
                                }
                                sum_sq += v * v;
                            }
                            if !samples.is_empty() {
                                bridge_stats.input_meter.update(
                                    peak,
                                    (sum_sq / samples.len() as f32).sqrt(),
                                );
                            }
                            if let Some(jb) = jb.as_mut() {
                                match jb.push(pkt.seq, &samples) {
                                    audio::udp::PushOutcome::Late => {
                                        stats.dropped_late.fetch_add(1, Ordering::Relaxed);
                                    }
                                    audio::udp::PushOutcome::Duplicate => {}
                                    audio::udp::PushOutcome::Accepted => {}
                                }
                            }
                        }
                        Err(err) => warn!("Payload PCM inválido: {}", err),
                    }
                }
            }
            Ok(None) => {}
            Err(err) => warn!("Erro ao receber UDP: {}", err),
        }

        // Esvazia o jitter buffer para a saída (lê seq e samples do quadro).
        if let Some(jb) = jb.as_mut() {
            while let Some(frame) = jb.pop_frame() {
                if let Some(prev) = last_played_seq {
                    if audio::udp::seq_diff(frame.seq, prev) != 1 {
                        debug!(
                            "Sequência de reprodução: {} após {} (PLC={})",
                            frame.seq, prev, frame.plc
                        );
                    }
                }
                last_played_seq = Some(frame.seq);
                if frame.plc {
                    stats.plc_frames.fetch_add(1, Ordering::Relaxed);
                }
                let gain = params.input_gain.get();
                let frame_f32: Vec<f32> = frame
                    .samples
                    .iter()
                    .map(|&s| (s as f32 / 32768.0 * gain).clamp(-1.0, 1.0))
                    .collect();
                let mut dropped = false;
                let in_ch = jb_channels as usize;
                for chunk in frame_f32.chunks_exact(in_ch) {
                    if !push_frame_mapped(&mut prod, in_ch, out_channels as usize, chunk) {
                        dropped = true;
                    }
                }
                if dropped {
                    bridge_stats.overruns.fetch_add(1, Ordering::Relaxed);
                }
                frames_played += 1;
            }
        }

        // Heartbeat de volta para o celular (1/s, via UdpTransport).
        // Falha repetida (ex.: UDP bloqueado) é logada 1x até recuperar.
        if let Err(err) = transport.send_heartbeat_if_due() {
            if !hb_err_logged {
                warn!("Falha ao enviar heartbeat ao celular: {}", err);
                hb_err_logged = true;
            }
        } else {
            hb_err_logged = false;
        }

        let state = transport.session_state();
        if state != last_state {
            info!("Sessão UDP: {:?} -> {:?}", last_state, state);
            last_state = state;
        }
        if last_report.elapsed() >= Duration::from_secs(2) {
            // Roteamento explícito (correção da Parte 9, fix 5).
            router.ensure(true, false);
            let (in_peak, in_rms) = bridge_stats.input_meter.take_snapshot();
            info!(
                "Mic celular {} | quadros={} jitter alvo={} quadros buffer={} | VU in={:+.1}/{:+.1} dBFS | sessão={:?} ultimo_rx={:?}",
                stats.summary(),
                frames_played,
                jb.as_ref().map(|j| j.target_frames()).unwrap_or(0),
                jb.as_ref().map(|j| j.buffered_frames()).unwrap_or(0),
                audio::processing::linear_to_dbfs(in_peak),
                audio::processing::linear_to_dbfs(in_rms),
                transport.session_state(),
                transport.last_rx_ago()
            );
            last_report = Instant::now();
        }
    }

    drop(output_handle);
    info!(
        "Microfone do celular encerrado. {} quadros reproduzidos. {}",
        frames_played,
        stats.summary()
    );
    Ok(())
}

/// Tamanho de um quadro estéreo de 5 ms em amostras f32.
const PC_AUDIO_FRAME_SAMPLES: usize = crate::audio::udp::FRAME_SAMPLES * 2;

/// Retira um quadro completo de 5 ms estéreo (480 amostras f32) do
/// ring buffer de amostras. Retorna `false` se não houver um quadro
/// inteiro — e, nesse caso, não consome nada, para não desalinhar
/// os canais L/R.
///
/// Por que existe: `pop_frame` retira só `out_channels` (2)
/// amostras por chamada. O emissor da Parte 8 o chamava uma vez
/// por "quadro" enviado e empacotava 480 amostras — ou seja,
/// consumia 2 amostras por pacote enquanto a captura produz
/// 96 mil amostras/s (48 kHz mono duplicado para estéreo). O
/// buffer enchia em ~50 ms e o laço passava a só descartar
/// (tx travava em ~100 quadros; com `alsa:null`, em 0).
fn pop_full_stereo_frame(
    cons: &mut HeapCons<f32>,
    out: &mut [f32; PC_AUDIO_FRAME_SAMPLES],
) -> bool {
    if cons.occupied_len() < PC_AUDIO_FRAME_SAMPLES {
        return false;
    }
    for chunk in out.chunks_mut(2) {
        if !audio::processing::pop_frame(cons, 2, chunk) {
            return false;
        }
    }
    true
}

/// Contador de underruns por cadência (correção da Parte 9).
///
/// O loop de envio do full-duplex gira mais rápido que a cadência
/// de 5 ms da captura (o `recv` retorna a cada pacote do microfone,
/// ~200/s, e o loop roda mais vezes que isso). Contar "iteração sem
/// quadro pronto" como underrun inflava o número: no teste do
/// s-mint os underruns cresciam ~1 por quadro enviado, sem que
/// houvesse fome real de áudio. Este contador só conta fome real:
/// no máximo 1 underrun a cada 5 ms de captura vazia.
#[derive(Default)]
/// Contador de underruns do envio (PC -> celular).
///
/// Correção da Parte 9, fix 6: a versão anterior zerava a cadência
/// a cada quadro enviado, então a primeira sondagem vazia do loop
/// (ainda dentro do intervalo do próximo quadro de 5 ms, porque o
/// loop gira mais rápido que a captura) contava como underrun —
/// ~1 por quadro enviado no s-mint, mesmo com o áudio fluindo
/// normal. Agora só conta quando passou um período inteiro de
/// quadro sem nada para enviar: um quadro estava vencido e não
/// chegou. Antes do primeiro quadro enviado, não conta (ainda está
/// esperando a captura começar).
struct UnderrunCounter {
    last_counted: Option<Instant>,
    last_sent: Option<Instant>,
}

impl UnderrunCounter {
    /// Chamado quando uma iteração não encontrou quadro para enviar.
    /// Devolve `true` se isso conta como um underrun de verdade.
    fn note_empty(&mut self, now: Instant) -> bool {
        let Some(sent) = self.last_sent else {
            return false;
        };
        if now.duration_since(sent) < Duration::from_millis(10) {
            return false;
        }
        if self
            .last_counted
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(5))
        {
            return false;
        }
        self.last_counted = Some(now);
        true
    }

    /// Chamado quando um quadro foi enviado: anota o instante, para
    /// a próxima fome só contar se um quadro inteiro vencer.
    fn note_sent(&mut self, now: Instant) {
        self.last_sent = Some(now);
    }
}

/// Empacota um quadro estéreo de 5 ms (480 amostras f32) em 960 bytes
/// PCM s16le, aplicando o volume e limitando a [-1, 1].
fn pack_stereo_frame(frame: &[f32], volume: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(audio::udp::FRAME_BYTES_STEREO);
    for &s in frame.iter().take(audio::udp::FRAME_SAMPLES * 2) {
        let v = (s * volume).clamp(-1.0, 1.0);
        out.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
    }
    // Completa com silêncio se o quadro vier curto (não deve acontecer).
    while out.len() < audio::udp::FRAME_BYTES_STEREO {
        out.extend_from_slice(&0i16.to_le_bytes());
    }
    out
}

/// Monitoramento do microfone (correção da Parte 9, fix 5):
/// mistura o último quadro do microfone (estéreo, 5 ms) no quadro
/// de áudio do PC que vai para o celular, com o ganho dado (0.5 =
/// metade do volume), limitando a [-1, 1] para não clipar. Só é
/// chamado quando o `--monitor-mic` está ligado; sem ele, o quadro
/// do PC segue puro e a voz nunca volta no áudio do celular.
/// Função pura, testável.
fn mix_monitor_frame(frame: &mut [f32], mic: &[f32], gain: f32) {
    for (out, &m) in frame.iter_mut().zip(mic.iter()) {
        *out = (*out + m * gain).clamp(-1.0, 1.0);
    }
}

/// Parte 8 (M2): captura o áudio do PC no monitor de
/// `voice2sound-speaker` e envia por UDP estéreo para o celular.
///
/// Rota do áudio no Linux: o monitor do sink virtual é uma fonte de
/// captura do PipeWire. O CPAL a enxerga como dispositivo de entrada
/// (ex.: "Monitor of Voice2Sound-Speaker"); antes de rodar, toque o
/// áudio no sink virtual:
///
/// ```text
/// pactl set-default-sink voice2sound-speaker
/// # ou, por app, escolha Voice2Sound-Speaker como saída no app
/// ```
///
/// Se o CPAL não listar o monitor por esse nome (`--list-devices`),
/// alternativa: `pactl set-default-source voice2sound-speaker.monitor`
/// e rode com `--input default`.
///
/// O celular escuta na porta 4051 (audio_out_port) e manda heartbeats
/// para a porta 4052 deste PC (audio_in_port). Sem `--duration`, roda
/// até Ctrl+C. Sem áudio tocando no PC, envia silêncio (o pipeline
/// continua válido — o telefone recebe quadros e a sessão fica Alive).
fn run_pc_audio(
    remote_ip: &str,
    remote_port: u16,
    listen_port: u16,
    input_sel: &str,
    output_volume: f32,
    duration_secs: Option<u64>,
) -> Result<(), String> {
    use audio::processing::{
        bridge_capacity_samples, AudioParams, BridgeStats, DEFAULT_BUFFER_MS,
        DEFAULT_SAMPLE_RATE,
    };
    use audio::udp::{SessionState, UdpStats, UdpTransport, PKT_AUDIO, SAMPLE_RATE};

    let remote: std::net::SocketAddr = format!("{}:{}", remote_ip, remote_port)
        .parse()
        .map_err(|e| format!("endereço do celular inválido {}:{}: {}", remote_ip, remote_port, e))?;
    let stats = Arc::new(UdpStats::default());
    let mut transport = UdpTransport::bind(listen_port, remote, Arc::clone(&stats))
        .map_err(|e| format!("falha ao abrir UDP na porta {}: {}", listen_port, e))?;
    // Timeout curto de leitura: o loop de envio não pode travar 100 ms
    // esperando heartbeat (isso atrasaria ~20 quadros de 5 ms).
    transport
        .set_read_timeout(Duration::from_millis(5))
        .map_err(|e| format!("falha ao ajustar timeout UDP: {}", e))?;
    info!(
        "Áudio do PC: capturando monitor de '{}', enviando estéreo para {} (celular escuta :{}). Rode o app Android apontando para este PC.",
        input_sel, remote, remote_port
    );

    // Captura CPAL do monitor (entrada) com saída estéreo no ring buffer.
    let in_dev = audio::devices::find_input_device(Some(input_sel)).map_err(|e| {
        format!(
            "{}. Dica: confira o monitor com `cargo run -- --list-devices` e `pactl list short sources | grep voice2sound`; alternativa: `pactl set-default-source voice2sound-speaker.monitor` e rode com `--input default`",
            e
        )
    })?;
    let (in_cfg, in_fmt) =
        audio::input::select_input_config(&in_dev, SAMPLE_RATE)?;
    if in_cfg.sample_rate != SAMPLE_RATE {
        return Err(format!(
            "entrada '{}' não aceita {} Hz (escolhida {} Hz); o protótipo é fixo em 48 kHz",
            input_sel, SAMPLE_RATE, in_cfg.sample_rate
        ));
    }
    let cap = bridge_capacity_samples(DEFAULT_SAMPLE_RATE, 2, DEFAULT_BUFFER_MS);
    let params = Arc::new(AudioParams::new(1.0, output_volume));
    let bridge_stats = Arc::new(BridgeStats::default());
    let (prod, mut cons) = HeapRb::<f32>::new(cap).split();
    let prod_slot = Arc::new(Mutex::new(None));
    let input_handle = audio::input::start_input(
        &in_dev,
        in_cfg,
        in_fmt,
        2,
        audio::processing::ReturnOnDrop::new(prod, Arc::clone(&prod_slot)),
        params.clone(),
        bridge_stats.clone(),
    )?;
    info!(
        "Captura ativa: {} ({} Hz, {} ch, {}, volume {:.2}x). Toque áudio no sink voice2sound-speaker. O roteamento explícito (correção da Parte 9, fix 5) move a captura deste processo para o monitor do voice2sound-speaker, sem depender da fonte padrão.",
        dev_label(&in_dev, "<entrada>"),
        input_handle.config.sample_rate,
        input_handle.config.channels,
        input_handle.sample_format,
        output_volume
    );

    // Correção da Parte 9, fix 5: garante que a captura deste
    // processo venha do voice2sound-speaker.monitor (ver routing.rs).
    // Fix 9: espera o stream aparecer e ser movido antes do
    // primeiro quadro de áudio.
    let mut router = audio::routing::Router::new();
    router.ensure_before_first_frame(false, true, Duration::from_millis(2000));

    let mut last_state = SessionState::Waiting;
    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut frames_sent: u64 = 0;
    let mut frames_dropped: u64 = 0;
    let mut underruns: u64 = 0;
    let mut hb_err_logged = false;
    let mut send_err_logged = false;
    let mut unexpected_audio_logged = false;
    // Porta de escuta do celular (onde o UdpAudioReceiver está
    // ligado): só pacotes vindos dela podem ensinar o endereço
    // remoto. O microfone do celular sai de uma porta efêmera
    // (ex.: 36668) e aprender a partir dela mandaria o áudio do
    // PC para uma porta onde ninguém escuta.
    let phone_listen_port = remote_port;

    loop {
        if let Some(secs) = duration_secs {
            if start.elapsed() >= Duration::from_secs(secs) {
                info!("Tempo limite de {}s atingido. Encerrando.", secs);
                break;
            }
        }
        if bridge_stats.input_error.load(Ordering::Acquire) {
            return Err(
                "stream de captura falhou (dispositivo desconectado ou erro de callback); rode novamente para reconectar"
                    .to_string(),
            );
        }

        // Recebe heartbeats do celular (timeout de 5 ms, não trava o envio).
        // Aprende o endereço remoto SÓ de pacotes vindos da porta de
        // escuta do celular (o receiver Android, ligado na porta
        // configurada). Pacotes de áudio do microfone vêm de uma porta
        // efêmera e não podem mudar o destino do áudio do PC.
        match transport.recv_packet() {
            Ok(Some((pkt, from))) => {
                if from.port() == phone_listen_port && transport.remote() != from {
                    transport.set_remote(from);
                    info!("Celular detectado em {}", from);
                }
                if pkt.kind == PKT_AUDIO && !unexpected_audio_logged {
                    warn!("Pacote de áudio recebido no modo --pc-audio (esperado só heartbeat); ignorando.");
                    unexpected_audio_logged = true;
                }
            }
            Ok(None) => {}
            Err(err) => warn!("Erro ao receber UDP: {}", err),
        }

        // Drena o buffer em quadros inteiros de 5 ms (480 amostras).
        // Se o atraso passar de ~40 ms (metade do buffer), descarta
        // os quadros mais antigos, no máximo 4 por iteração, para
        // manter a latência limitada sem girar descartando sem fim.
        let mut dropped_now = 0;
        while dropped_now < 4 && cons.occupied_len() > cap / 2 {
            let mut tmp = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
            if pop_full_stereo_frame(&mut cons, &mut tmp) {
                frames_dropped += 1;
                dropped_now += 1;
            } else {
                break;
            }
        }
        // Envia no máximo 2 quadros por iteração: o laço roda a ~200 Hz
        // (timeout de 5 ms do recv / pacotes do celular a cada 5 ms),
        // então 2 quadros/iteração = até 400 quadros/s, com folga para
        // acompanhar a produção da captura (200 quadros/s) e drenar
        // um pequeno atraso sem esvaziar o buffer em rajada.
        let mut sent_now = 0;
        let mut saw_empty = false;
        for _ in 0..2 {
            let mut frame = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
            if !pop_full_stereo_frame(&mut cons, &mut frame) {
                saw_empty = true;
                break;
            }
            // VU da captura (antes do volume).
            let mut peak = 0.0f32;
            let mut sum_sq = 0.0f32;
            for &s in &frame {
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
                sum_sq += s * s;
            }
            bridge_stats
                .input_meter
                .update(peak, (sum_sq / frame.len() as f32).sqrt());
            let pcm = pack_stereo_frame(&frame, params.output_volume.get());
            match transport.send_audio(true, &pcm) {
                Ok(()) => {
                    send_err_logged = false;
                    frames_sent += 1;
                    sent_now += 1;
                }
                Err(err) => {
                    if !send_err_logged {
                        warn!("Falha ao enviar quadro UDP: {}", err);
                        send_err_logged = true;
                    }
                    break;
                }
            }
        }
        if sent_now == 0 && saw_empty {
            // Nada pronto para enviar: underrun de captura (silêncio no
            // telefone, sem enviar quadro parcial). Falha de envio UDP
            // não conta aqui — o quadro já foi consumido e o erro é
            // logado 1x acima.
            underruns += 1;
            thread::sleep(Duration::from_millis(1));
        }

        // Heartbeat de volta para o celular (1/s, via UdpTransport).
        if let Err(err) = transport.send_heartbeat_if_due() {
            if !hb_err_logged {
                warn!("Falha ao enviar heartbeat ao celular: {}", err);
                hb_err_logged = true;
            }
        } else {
            hb_err_logged = false;
        }

        let state = transport.session_state();
        if state != last_state {
            info!("Sessão UDP: {:?} -> {:?}", last_state, state);
            last_state = state;
        }
        if last_report.elapsed() >= Duration::from_secs(2) {
            // Roteamento explícito (correção da Parte 9, fix 5).
            router.ensure(false, true);
            let (in_peak, in_rms) = bridge_stats.input_meter.take_snapshot();
            info!(
                "Áudio PC {} | quadros_enviados={} descartados={} underruns={} buf={:.0}% | VU cap={:+.1}/{:+.1} dBFS | sessão={:?} ultimo_rx={:?}",
                stats.summary(),
                frames_sent,
                frames_dropped,
                underruns,
                cons.occupied_len() as f32 / cap as f32 * 100.0,
                audio::processing::linear_to_dbfs(in_peak),
                audio::processing::linear_to_dbfs(in_rms),
                transport.session_state(),
                transport.last_rx_ago()
            );
            last_report = Instant::now();
        }
    }

    drop(input_handle);
    info!(
        "Áudio do PC encerrado. {} quadros enviados ({} descartados). {}",
        frames_sent,
        frames_dropped,
        stats.summary()
    );
    Ok(())
}

/// Percentual de CPU do processo entre duas amostras de ticks
/// (utime+stime em jiffies, 100/s no Linux). Função pura, testável.
fn cpu_usage_percent(ticks_before: u64, ticks_after: u64, elapsed: Duration) -> f32 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return 0.0;
    }
    let cpu_secs = ticks_after.saturating_sub(ticks_before) as f64 / 100.0;
    (cpu_secs / secs * 100.0) as f32
}

/// Lê utime+stime do processo em /proc/self/stat (Linux). O campo
/// `comm` pode conter espaços e parênteses: corta no último ')' e
/// utime/stime são os campos 14 e 15 (índices 11 e 12 após o comm).
/// Devolve None fora do Linux ou se a leitura falhar.
fn read_process_cpu_ticks() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// Medidor de CPU do processo (Parte 9): amostra a cada relatório
/// e guarda o último percentual medido.
struct CpuMeter {
    last_ticks: Option<u64>,
    last_at: Option<Instant>,
    last_pct: Option<f32>,
}

impl CpuMeter {
    fn new() -> Self {
        Self {
            last_ticks: None,
            last_at: None,
            last_pct: None,
        }
    }

    /// Amostra agora; devolve o percentual desde a amostra anterior
    /// (None na primeira amostra ou fora do Linux).
    fn sample(&mut self) -> Option<f32> {
        let ticks = read_process_cpu_ticks()?;
        let now = Instant::now();
        let pct = match (self.last_ticks, self.last_at) {
            (Some(prev), Some(at)) => Some(cpu_usage_percent(prev, ticks, now.duration_since(at))),
            _ => None,
        };
        self.last_ticks = Some(ticks);
        self.last_at = Some(now);
        if let Some(p) = pct {
            self.last_pct = Some(p);
        }
        self.last_pct
    }
}

/// Lado de captura do full-duplex: monitor do voice2sound-speaker
/// (entrada CPAL) -> ring buffer estéreo de amostras f32.
struct CaptureSide {
    // O handle não é lido: segurá-lo mantém o stream CPAL ativo;
    // soltá-lo (drop) para o stream. O mesmo vale para PlaybackSide.
    #[allow(dead_code)]
    handle: audio::input::InputHandle,
    cons: HeapCons<f32>,
    cap: usize,
}

/// Lado de reprodução do full-duplex: ring buffer de amostras f32
/// (alimentado pelo jitter buffer do microfone) -> saída CPAL.
struct PlaybackSide {
    #[allow(dead_code)]
    handle: audio::output::OutputHandle,
    prod: HeapProd<f32>,
    out_channels: u16,
}

fn open_udp_capture(
    input_sel: &str,
    params: Arc<audio::processing::AudioParams>,
    stats: Arc<audio::processing::BridgeStats>,
) -> Result<CaptureSide, String> {
    use audio::processing::{bridge_capacity_samples, DEFAULT_BUFFER_MS, DEFAULT_SAMPLE_RATE};
    use audio::udp::SAMPLE_RATE;
    let in_dev = audio::devices::find_input_device(Some(input_sel)).map_err(|e| {
        format!(
            "{}. Dica: confira o monitor com `cargo run -- --list-devices` e `pactl list short sources | grep voice2sound`; alternativa: `pactl set-default-source voice2sound-speaker.monitor` e rode com `--input default`",
            e
        )
    })?;
    let (in_cfg, in_fmt) = audio::input::select_input_config(&in_dev, SAMPLE_RATE)?;
    if in_cfg.sample_rate != SAMPLE_RATE {
        return Err(format!(
            "entrada '{}' não aceita {} Hz (escolhida {} Hz); o protótipo é fixo em 48 kHz",
            input_sel, SAMPLE_RATE, in_cfg.sample_rate
        ));
    }
    let cap = bridge_capacity_samples(DEFAULT_SAMPLE_RATE, 2, DEFAULT_BUFFER_MS);
    let (prod, cons) = HeapRb::<f32>::new(cap).split();
    let prod_slot = Arc::new(Mutex::new(None));
    let handle = audio::input::start_input(
        &in_dev,
        in_cfg,
        in_fmt,
        2,
        audio::processing::ReturnOnDrop::new(prod, Arc::clone(&prod_slot)),
        params,
        stats,
    )?;
    info!(
        "Captura ativa: {} ({} Hz, {} ch, {}). Toque áudio no sink voice2sound-speaker.",
        dev_label(&in_dev, "<entrada>"),
        handle.config.sample_rate,
        handle.config.channels,
        handle.sample_format
    );
    Ok(CaptureSide {
        handle,
        cons,
        cap,
    })
}

fn open_udp_playback(
    output_sel: &str,
    params: Arc<audio::processing::AudioParams>,
    stats: Arc<audio::processing::BridgeStats>,
) -> Result<PlaybackSide, String> {
    use audio::processing::{bridge_capacity_samples, DEFAULT_BUFFER_MS, DEFAULT_SAMPLE_RATE};
    use audio::udp::SAMPLE_RATE;
    let out_dev = audio::devices::find_output_device(Some(output_sel))?;
    let (out_cfg, out_fmt) = audio::output::select_output_config(&out_dev, SAMPLE_RATE)?;
    if out_cfg.sample_rate != SAMPLE_RATE {
        return Err(format!(
            "saída '{}' não aceita {} Hz (escolhida {} Hz); o protótipo é fixo em 48 kHz",
            output_sel, SAMPLE_RATE, out_cfg.sample_rate
        ));
    }
    let out_channels = out_cfg.channels;
    let out_cap = bridge_capacity_samples(DEFAULT_SAMPLE_RATE, out_channels, DEFAULT_BUFFER_MS);
    let (prod, cons) = HeapRb::<f32>::new(out_cap).split();
    let cons_slot = Arc::new(Mutex::new(None));
    let handle = audio::output::start_output(
        &out_dev,
        out_cfg,
        out_fmt,
        audio::processing::ReturnOnDrop::new(cons, Arc::clone(&cons_slot)),
        out_cap,
        true,
        params,
        stats,
    )?;
    info!(
        "Saída ativa: {} ({} Hz, {} ch, {}). O roteamento explícito move a saída deste processo para o voice2sound-mic-sink (o Discord lê a fonte voice2sound-mic).",
        dev_label(&out_dev, "<saída>"),
        handle.config.sample_rate,
        handle.config.channels,
        handle.sample_format
    );
    Ok(PlaybackSide {
        handle,
        prod,
        out_channels,
    })
}

/// Parte 9 (M3): full-duplex — microfone do celular -> PC E áudio
/// do PC -> celular num único processo, com um único UdpTransport.
///
/// Reutiliza o jitter buffer + PLC da Parte 6, o emissor corrigido
/// da Parte 8 (quadros inteiros de 5 ms) e o DriftReader da Parte 4
/// (ativo na saída do microfone). As duas direções são
/// independentes: se a captura falhar, a reprodução continua (e
/// vice-versa); cada lado reinicia sozinho com backoff exponencial.
///
/// Estabilidade / reconexão:
/// - A sessão UDP (heartbeat 1 s, caída após 3 s) nunca encerra o
///   processo: em Down o loop continua enviando heartbeats para o
///   último endereço conhecido; quando os pacotes voltam, a sessão
///   volta a Alive e o jitter buffer do microfone é reiniciado
///   (seq antigas não geram PLC em rajada).
/// - O endereço remoto é reaprendido a cada pacote (ver
///   `learn_remote`): se o celular ganhar um IP novo por DHCP após
///   a queda do Wi-Fi, o áudio do PC passa a ir para o IP novo
///   sem reiniciar nada.
///
/// Latência (Parte 9): o celular devolve cada heartbeat com a mesma
/// seq (eco); o RTT é medido no PC e a latência de ida é estimada
/// como RTT/2. O jitter buffer (~30 ms) e os buffers CPAL somam a
/// essa rede: o critério é < 100 ms por direção no Wi-Fi.
/// O CPU do processo é medido via /proc/self/stat e logado.
fn run_full_duplex(
    remote_ip: &str,
    remote_port: u16,
    listen_port: u16,
    input_sel: &str,
    output_sel: &str,
    input_gain: f32,
    output_volume: f32,
    monitor_mic: bool,
    duration_secs: Option<u64>,
) -> Result<(), String> {
    use audio::processing::{
        push_frame_mapped, AudioParams, Backoff, BridgeStats, DriftController,
    };
    use audio::udp::{
        bytes_to_i16, learn_remote, JitterBuffer, RttEstimator, SessionState, UdpStats,
        UdpTransport, FRAME_BYTES_MONO, FRAME_BYTES_STEREO, PKT_AUDIO, PKT_HEARTBEAT,
    };

    let remote: std::net::SocketAddr = format!("{}:{}", remote_ip, remote_port)
        .parse()
        .map_err(|e| format!("endereço do celular inválido {}:{}: {}", remote_ip, remote_port, e))?;
    let stats = Arc::new(UdpStats::default());
    let mut transport = UdpTransport::bind(listen_port, remote, Arc::clone(&stats))
        .map_err(|e| format!("falha ao abrir UDP na porta {}: {}", listen_port, e))?;
    transport
        .set_read_timeout(Duration::from_millis(5))
        .map_err(|e| format!("falha ao ajustar timeout UDP: {}", e))?;
    info!(
        "Full-duplex: escutando :{}, celular em {} (mic -> PC e áudio do PC -> celular no mesmo processo). Rode o app Android apontando para este PC.",
        listen_port, remote
    );

    let params = Arc::new(AudioParams::new(input_gain, output_volume));
    let bridge_stats = Arc::new(BridgeStats::default());

    // Abre os dois lados; se um falhar na largada, o outro continua
    // e o que falhou é tentado de novo com backoff no loop.
    let mut capture: Option<CaptureSide> =
        match open_udp_capture(input_sel, params.clone(), bridge_stats.clone()) {
            Ok(c) => Some(c),
            Err(err) => {
                warn!("Captura indisponível na largada: {}. Tentando de novo com backoff.", err);
                None
            }
        };
    let mut playback: Option<PlaybackSide> =
        match open_udp_playback(output_sel, params.clone(), bridge_stats.clone()) {
            Ok(p) => Some(p),
            Err(err) => {
                warn!("Reprodução indisponível na largada: {}. Tentando de novo com backoff.", err);
                None
            }
        };
    if capture.is_none() && playback.is_none() {
        return Err(
            "nem a captura nem a reprodução puderam ser abertas; confira os dispositivos com --list-devices"
                .to_string(),
        );
    }

    // Correção da Parte 9, fix 5 — roteamento explícito: o microfone
    // do celular tem que ir para o voice2sound-mic-sink e a captura
    // tem que vir do voice2sound-speaker.monitor, sem depender do
    // sink/fonte padrão (se o padrão for o speaker, a voz volta no
    // áudio do celular). O Router move só os streams deste processo
    // e é chamado de novo a cada relatório, para cobrir streams
    // recriados após falha. Fix 9: espera os streams aparecerem e
    // serem movidos antes do primeiro quadro de áudio.
    let mut router = audio::routing::Router::new();
    router.ensure_before_first_frame(true, true, Duration::from_millis(2000));
    if monitor_mic {
        info!("Monitoramento do microfone ATIVO (--monitor-mic): sua voz será misturada no áudio enviado ao celular, para testar a qualidade dela.");
    } else {
        info!("Monitoramento do microfone desligado (padrão): sua voz NÃO volta no áudio do celular. Para ouvir sua voz, rode com --monitor-mic.");
    }

    let phone_listen_port = remote_port;
    let mut mic_jb: Option<JitterBuffer> = None;
    let mut jb_channels: u16 = 1;
    let mut last_seq: Option<u16> = None;
    let mut last_played_seq: Option<u16> = None;
    let mut last_state = SessionState::Waiting;
    let mut was_down = false;
    let mut reconnects: u64 = 0;
    // Correção da Parte 9, fix 6: avisar quando o eco de heartbeat
    // para de chegar (RTT sem medição) e quando ele volta.
    let mut rtt_stale_warned = false;
    let mut rtt = RttEstimator::new();
    let mut cpu_meter = CpuMeter::new();
    // Correção da Parte 9, fix 7: medidores VU próprios por
    // direção. O `bridge_stats` é compartilhado com os callbacks
    // CPAL — o callback da captura alimenta `input_meter` com a
    // música do PC e o callback da reprodução alimenta
    // `output_meter` com o microfone — então, no full-duplex, o
    // "VU mic" do log misturava a música do PC e andava junto
    // com o "VU cap", parecendo que a saída do microfone tocava
    // o áudio capturado (a música) em vez dos quadros do
    // celular. A fiação dos buffers está certa (o microfone toca
    // só o jitter buffer do celular, a captura só vai para o
    // envio UDP); o que estava cruzado era o medidor. Estes dois
    // medidores só são alimentados aqui no loop: o do mic só com
    // os quadros recebidos do celular, o da captura só com os
    // quadros enviados ao celular.
    let mic_meter = audio::processing::LevelMeter::default();
    let cap_meter = audio::processing::LevelMeter::default();
    // Drift do lado de envio (PC -> celular): ocupação do ring de
    // captura suavizada pelo DriftController; o descarte de backlog
    // já limita o atraso, aqui o valor só é medido e logado.
    let mut send_drift = DriftController::default();
    let mut send_drift_ppm: i32 = 0;
    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut mic_frames_rx: u64 = 0;
    let mut mic_frames_played: u64 = 0;
    // Fix 8: contador PRÓPRIO do caminho do mic. O
    // bridge_stats.overruns é compartilhado com o callback de
    // captura do PC — no teste de fumaça ele marcava 21989 com
    // zero quadros de mic recebidos, e no s-mint confundiria o
    // diagnóstico ("a voz some" vs "a captura do PC encheu o
    // ring"). Este aqui só conta quadro do mic descartado.
    let mut mic_output_overruns: u64 = 0;
    let mut pc_frames_sent: u64 = 0;
    let mut pc_frames_dropped: u64 = 0;
    let mut pc_underruns: u64 = 0;
    // Correção da Parte 9: contar underrun por iteração vazia inflava
    // o número (~1 por quadro enviado); só fome real conta (5 ms).
    let mut pc_underrun_counter = UnderrunCounter::default();
    // Monitoramento do microfone (--monitor-mic): último quadro do
    // microfone, em estéreo, para misturar no áudio do PC.
    let mut last_mic_frame = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
    let mut hb_err_logged = false;
    let mut send_err_logged = false;
    let mut in_backoff = Backoff::default();
    let mut out_backoff = Backoff::default();
    let mut in_retry_at: Option<Instant> = None;
    let mut out_retry_at: Option<Instant> = None;

    loop {
        if let Some(secs) = duration_secs {
            if start.elapsed() >= Duration::from_secs(secs) {
                info!("Tempo limite de {}s atingido. Encerrando.", secs);
                break;
            }
        }
        let now = Instant::now();

        // Captura falhou ou nunca abriu: reinicia só ela, com backoff.
        if capture.is_none() || bridge_stats.input_error.load(Ordering::Acquire) {
            if in_retry_at.is_none_or(|t| now >= t) {
                drop(capture.take());
                match open_udp_capture(input_sel, params.clone(), bridge_stats.clone()) {
                    Ok(c) => {
                        capture = Some(c);
                        bridge_stats.clear_input_error();
                        in_backoff.reset();
                        in_retry_at = None;
                        info!("Captura (áudio do PC) reiniciada.");
                    }
                    Err(err) => {
                        let delay = in_backoff.next_delay();
                        warn!(
                            "Captura indisponível: {}. Nova tentativa em {} ms.",
                            err,
                            delay.as_millis()
                        );
                        in_retry_at = Some(now + delay);
                    }
                }
            }
        }
        // Reprodução falhou ou nunca abriu: reinicia só ela, com backoff.
        if playback.is_none() || bridge_stats.output_error.load(Ordering::Acquire) {
            if out_retry_at.is_none_or(|t| now >= t) {
                drop(playback.take());
                match open_udp_playback(output_sel, params.clone(), bridge_stats.clone()) {
                    Ok(p) => {
                        playback = Some(p);
                        bridge_stats.clear_output_error();
                        out_backoff.reset();
                        out_retry_at = None;
                        info!("Reprodução (microfone do celular) reiniciada.");
                    }
                    Err(err) => {
                        let delay = out_backoff.next_delay();
                        warn!(
                            "Reprodução indisponível: {}. Nova tentativa em {} ms.",
                            err,
                            delay.as_millis()
                        );
                        out_retry_at = Some(now + delay);
                    }
                }
            }
        }

        // Recebe pacotes do celular (timeout de 5 ms, não trava o envio).
        match transport.recv_packet() {
            Ok(Some((pkt, from))) => {
                // Reaprende o endereço remoto (IP novo após reconexão
                // de Wi-Fi; nunca a porta efêmera do microfone).
                let learned = learn_remote(transport.remote(), from, phone_listen_port);
                if learned != transport.remote() {
                    transport.set_remote(learned);
                    info!("Celular detectado em {}", learned);
                }
                if pkt.kind == PKT_AUDIO {
                    mic_frames_rx += 1;
                    if let Some(prev) = last_seq {
                        let gap = audio::udp::seq_diff(pkt.seq, prev);
                        if gap > 1 {
                            stats
                                .lost
                                .fetch_add((gap - 1) as u64, Ordering::Relaxed);
                        } else if gap < 0 {
                            stats.out_of_order.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    last_seq = Some(pkt.seq);
                    let stereo = pkt.is_stereo();
                    let in_channels: u16 = if stereo { 2 } else { 1 };
                    let expected_len = if stereo {
                        FRAME_BYTES_STEREO
                    } else {
                        FRAME_BYTES_MONO
                    };
                    if pkt.payload.len() != expected_len {
                        warn!(
                            "Pacote de áudio seq={} com {} bytes (esperado {}); descartado.",
                            pkt.seq,
                            pkt.payload.len(),
                            expected_len
                        );
                    } else {
                        if mic_jb.is_none() {
                            mic_jb = Some(JitterBuffer::new(in_channels));
                            jb_channels = in_channels;
                            info!(
                                "Primeiro quadro do celular: seq={} {} ({} bytes).",
                                pkt.seq,
                                if stereo { "estéreo" } else { "mono" },
                                pkt.payload.len()
                            );
                        }
                        if let Ok(samples) = bytes_to_i16(&pkt.payload) {
                            let mut peak = 0.0f32;
                            let mut sum_sq = 0.0f32;
                            for &s in &samples {
                                let v = (s as f32 / 32768.0).abs();
                                if v > peak {
                                    peak = v;
                                }
                                sum_sq += v * v;
                            }
                            if !samples.is_empty() {
                                // VU do mic (fix 7): só os quadros
                                // recebidos do celular — o medidor
                                // compartilhado misturava a música.
                                mic_meter.update(
                                    peak,
                                    (sum_sq / samples.len() as f32).sqrt(),
                                );
                            }
                            if let Some(jb) = mic_jb.as_mut() {
                                match jb.push(pkt.seq, &samples) {
                                    audio::udp::PushOutcome::Late => {
                                        stats.dropped_late.fetch_add(1, Ordering::Relaxed);
                                    }
                                    audio::udp::PushOutcome::Duplicate => {}
                                    audio::udp::PushOutcome::Accepted => {}
                                }
                            }
                        }
                    }
                } else if pkt.kind == PKT_HEARTBEAT {
                    // Eco de heartbeat: mede o RTT da rede. Só
                    // correlaciona ecos vindos da porta de escuta do
                    // celular (4051), de onde o receiver devolve o eco.
                    // O microfone também manda heartbeats periódicos, e
                    // o contador de seq do celular é compartilhado entre
                    // áudio e heartbeat — um heartbeat do microfone
                    // (porta efêmera) tem seq no mesmo espaço dos
                    // heartbeats do PC e não pode virar "eco" (no teste
                    // do s-mint isso contaminava a medição de RTT).
                    if from.port() == phone_listen_port {
                        if let Some(d) = rtt.note_received(pkt.seq, Instant::now()) {
                            debug!(
                                "Eco de heartbeat seq={}: RTT {:.1} ms (ida ~{:.1} ms)",
                                pkt.seq,
                                d.as_secs_f64() * 1000.0,
                                d.as_secs_f64() * 500.0
                            );
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(err) => warn!("Erro ao receber UDP: {}", err),
        }

        // Transição de sessão: Down -> Alive = reconexão (Wi-Fi caiu
        // e voltou). Reinicia o jitter buffer do microfone para as
        // seq antigas não virarem PLC em rajada; nada mais precisa
        // ser reiniciado — o envio continua para o endereço atual.
        let state = transport.session_state();
        if state != last_state {
            info!("Sessão UDP: {:?} -> {:?}", last_state, state);
            if state == SessionState::Alive && was_down {
                reconnects += 1;
                mic_jb = None;
                last_seq = None;
                last_played_seq = None;
                info!(
                    "Sessão restabelecida (reconexão #{}): jitter buffer do mic reiniciado; o áudio volta sozinho, sem reiniciar o app nem o PC.",
                    reconnects
                );
            }
            if state == SessionState::Down {
                was_down = true;
            }
            last_state = state;
        }

        // Esvazia o jitter buffer do microfone para a saída (com
        // DriftReader ativo na saída — compensação de drift).
        if let (Some(jb), Some(pb)) = (mic_jb.as_mut(), playback.as_mut()) {
            while let Some(frame) = jb.pop_frame() {
                if let Some(prev) = last_played_seq {
                    if audio::udp::seq_diff(frame.seq, prev) != 1 {
                        debug!(
                            "Sequência de reprodução: {} após {} (PLC={})",
                            frame.seq, prev, frame.plc
                        );
                    }
                }
                last_played_seq = Some(frame.seq);
                if frame.plc {
                    stats.plc_frames.fetch_add(1, Ordering::Relaxed);
                }
                let gain = params.input_gain.get();
                let frame_f32: Vec<f32> = frame
                    .samples
                    .iter()
                    .map(|&s| (s as f32 / 32768.0 * gain).clamp(-1.0, 1.0))
                    .collect();
                let in_ch = jb_channels as usize;
                // Monitoramento (--monitor-mic): guarda o último
                // quadro do microfone, em estéreo, para misturar no
                // áudio do PC que vai para o celular. Sem o flag, o
                // quadro é guardado mas nunca misturado.
                if in_ch == 1 {
                    for (i, &v) in frame_f32.iter().enumerate() {
                        last_mic_frame[i * 2] = v;
                        last_mic_frame[i * 2 + 1] = v;
                    }
                } else {
                    last_mic_frame.copy_from_slice(&frame_f32[..PC_AUDIO_FRAME_SAMPLES]);
                }
                let mut dropped = false;
                for chunk in frame_f32.chunks_exact(in_ch) {
                    if !push_frame_mapped(
                        &mut pb.prod,
                        in_ch,
                        pb.out_channels as usize,
                        chunk,
                    ) {
                        dropped = true;
                    }
                }
                if dropped {
                    mic_output_overruns += 1;
                }
                mic_frames_played += 1;
            }
        }

        // Envia o áudio do PC (captura -> quadros inteiros de 5 ms).
        if let Some(cap) = capture.as_mut() {
            let cap_total = cap.cap;
            send_drift_ppm = (send_drift
                .update_delta(cap.cons.occupied_len() as f64 / cap_total as f64)
                * 1_000_000.0) as i32;
            let mut dropped_now = 0;
            while dropped_now < 4 && cap.cons.occupied_len() > cap_total / 2 {
                let mut tmp = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
                if pop_full_stereo_frame(&mut cap.cons, &mut tmp) {
                    pc_frames_dropped += 1;
                    dropped_now += 1;
                } else {
                    break;
                }
            }
            let mut sent_now = 0;
            let mut saw_empty = false;
            for _ in 0..2 {
                let mut frame = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
                if !pop_full_stereo_frame(&mut cap.cons, &mut frame) {
                    saw_empty = true;
                    break;
                }
                let mut peak = 0.0f32;
                let mut sum_sq = 0.0f32;
                for &s in &frame {
                    let a = s.abs();
                    if a > peak {
                        peak = a;
                    }
                    sum_sq += s * s;
                }
                // VU da captura (fix 7): só os quadros enviados ao
                // celular — o medidor compartilhado misturava o mic.
                cap_meter.update(peak, (sum_sq / frame.len() as f32).sqrt());
                // Monitoramento (--monitor-mic): mistura a voz no
                // áudio do PC que vai para o celular (teste de
                // qualidade). Sem o flag, o quadro segue puro.
                if monitor_mic {
                    mix_monitor_frame(&mut frame, &last_mic_frame, 0.5);
                }
                let pcm = pack_stereo_frame(&frame, params.output_volume.get());
                match transport.send_audio(true, &pcm) {
                    Ok(()) => {
                        send_err_logged = false;
                        pc_frames_sent += 1;
                        sent_now += 1;
                    }
                    Err(err) => {
                        if !send_err_logged {
                            warn!("Falha ao enviar quadro UDP: {}", err);
                            send_err_logged = true;
                        }
                        break;
                    }
                }
            }
            if sent_now == 0 && saw_empty {
                // Só conta fome real (ver UnderrunCounter): o loop
                // gira mais rápido que a cadência de 5 ms da captura.
                if pc_underrun_counter.note_empty(now) {
                    pc_underruns += 1;
                }
                thread::sleep(Duration::from_millis(2));
            } else if sent_now > 0 {
                pc_underrun_counter.note_sent(now);
            }
        }

        // Heartbeat de volta para o celular (1/s); anota a seq para
        // medir o RTT quando o eco voltar.
        match transport.send_heartbeat_if_due() {
            Ok(true) => {
                if let Some(seq) = transport.last_heartbeat_seq() {
                    rtt.note_sent(seq, Instant::now());
                }
                hb_err_logged = false;
            }
            Ok(false) => {}
            Err(err) => {
                if !hb_err_logged {
                    warn!("Falha ao enviar heartbeat ao celular: {}", err);
                    hb_err_logged = true;
                }
            }
        }

        if last_report.elapsed() >= Duration::from_secs(2) {
            // Roteamento explícito (correção da Parte 9, fix 5):
            // revalida a cada relatório — cobre streams recriados
            // após falha, sem depender do sink/fonte padrão.
            router.ensure(true, true);
            let (mic_peak, mic_rms) = mic_meter.take_snapshot();
            let (cap_peak, cap_rms) = cap_meter.take_snapshot();
            // Correção da Parte 9, fix 6: o RTT expira sem eco novo
            // (em vez de ficar congelado no log) e o aviso sai uma
            // vez quando a medição para e quando ela volta.
            let rtt_now = rtt.last_rtt_ms_at(Instant::now());
            if rtt_now.is_none() && rtt.samples() > 0 && !rtt_stale_warned {
                warn!("Sem eco de heartbeat há mais de 3 s — RTT sem medição (o eco do celular parou de chegar na porta 4051); o áudio continua, só a medição de latência está parada.");
                rtt_stale_warned = true;
            } else if rtt_now.is_some() && rtt_stale_warned {
                info!("Eco de heartbeat voltou — RTT medido de novo.");
                rtt_stale_warned = false;
            }
            let rtt_txt = rtt_now
                .map(|v| format!("{:.1}", v))
                .unwrap_or_else(|| "-".to_string());
            let oneway_txt = rtt_now
                .map(|v| format!("{:.1}", v / 2.0))
                .unwrap_or_else(|| "-".to_string());
            let cpu_txt = cpu_meter
                .sample()
                .map(|v| format!("{:.0}%", v))
                .unwrap_or_else(|| "-".to_string());
            info!(
                "Full-duplex mic rx={} quadros={} plc={} VU mic={:+.1}/{:+.1} dBFS | pc tx={} descartados={} underruns={} VU cap={:+.1}/{:+.1} dBFS | rtt={}ms (ida~{}ms) | cpu={} | drift mic={:+}ppm pc={:+}ppm | monitor={} | sessão={:?} reconexões={} | mic jb={} und_saída={} over={}",
                mic_frames_rx,
                mic_frames_played,
                stats.plc_frames.load(Ordering::Relaxed),
                audio::processing::linear_to_dbfs(mic_peak),
                audio::processing::linear_to_dbfs(mic_rms),
                pc_frames_sent,
                pc_frames_dropped,
                pc_underruns,
                audio::processing::linear_to_dbfs(cap_peak),
                audio::processing::linear_to_dbfs(cap_rms),
                rtt_txt,
                oneway_txt,
                cpu_txt,
                bridge_stats.drift_ppm.load(Ordering::Relaxed),
                send_drift_ppm,
                if monitor_mic { "on" } else { "off" },
                transport.session_state(),
                reconnects,
                // Correção da Parte 9, fix 8 — saúde do caminho do
                // microfone, que não aparecia no log: profundidade do
                // jitter buffer do mic, underruns do callback de
                // saída (fome real na hora de tocar o mic) e overruns
                // (quadros do mic descartados porque o ring de saída
                // estava cheio). Se a voz some, é aqui que aparece.
                mic_jb.as_ref().map(|jb| jb.buffered_frames()).unwrap_or(0),
                bridge_stats.underruns.load(Ordering::Relaxed),
                mic_output_overruns,
            );
            last_report = Instant::now();
        }
    }

    drop(capture.take());
    drop(playback.take());
    info!(
        "Full-duplex encerrado. Mic: {} quadros recebidos, {} reproduzidos. PC: {} quadros enviados ({} descartados). Reconexões: {}. Ressincronizações do jitter do mic: {}. RTT médio: {} ms ({} amostras). {}",
        mic_frames_rx,
        mic_frames_played,
        pc_frames_sent,
        pc_frames_dropped,
        reconnects,
        mic_jb.as_ref().map(|jb| jb.resyncs()).unwrap_or(0),
        rtt.avg_rtt_ms()
            .map(|v| format!("{:.1}", v))
            .unwrap_or_else(|| "-".to_string()),
        rtt.samples(),
        stats.summary()
    );
    Ok(())
}

fn run_local_duplex(
    input_sel: Option<&str>,
    output_sel: Option<&str>,
    input_gain: f32,
    output_volume: f32,
    duration_secs: Option<u64>,
) -> Result<(), String> {
    let params = Arc::new(audio::processing::AudioParams::new(input_gain, output_volume));
    let stats = Arc::new(audio::processing::BridgeStats::default());
    let mut session = Some(DuplexSession::open(
        input_sel,
        output_sel,
        params.clone(),
        stats.clone(),
    )?);

    info!(
        "Full-duplex local iniciado (buffer {} ms, reconexão automática). Pressione Ctrl+C para parar.",
        audio::processing::DEFAULT_BUFFER_MS
    );

    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut last_default_check = Instant::now();
    let mut last_over = 0u64;
    let mut last_under = 0u64;
    let mut in_backoff = audio::processing::Backoff::default();
    let mut out_backoff = audio::processing::Backoff::default();
    let mut full_backoff = audio::processing::Backoff::default();
    let mut in_retry_at: Option<Instant> = None;
    let mut out_retry_at: Option<Instant> = None;
    let mut full_retry_at: Option<Instant> = None;

    loop {
        if let Some(secs) = duration_secs {
            if start.elapsed() >= Duration::from_secs(secs) {
                info!("Tempo limite de {}s atingido. Encerrando.", secs);
                break;
            }
        }

        let now = Instant::now();

        // Se sessão caiu completamente ou resampler falhou, reconstrói tudo com backoff.
        let resampler_failed = stats.resampler_error.load(Ordering::Acquire);
        if session.is_none() || resampler_failed {
            if resampler_failed {
                if let Some(mut s) = session.take() {
                    s.shutdown();
                }
                warn!("Erro no resampler; reconstruindo streams de áudio.");
            }
            if full_retry_at.is_none_or(|t| now >= t) {
                match DuplexSession::open(input_sel, output_sel, params.clone(), stats.clone()) {
                    Ok(s) => {
                        session = Some(s);
                        full_backoff.reset();
                        in_backoff.reset();
                        out_backoff.reset();
                        full_retry_at = None;
                        in_retry_at = None;
                        out_retry_at = None;
                    }
                    Err(err) => {
                        let delay = full_backoff.next_delay();
                        warn!(
                            "Falha ao reabrir sessão de áudio: {}. Nova tentativa em {} ms.",
                            err,
                            delay.as_millis()
                        );
                        full_retry_at = Some(now + delay);
                    }
                }
            }
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        let mut need_full_rebuild = false;
        if let Some(s) = session.as_mut() {
            // Checa troca de dispositivo padrão quando usuário não travou um ID fixo.
            if last_default_check.elapsed() >= Duration::from_secs(1) {
                if follows_default(input_sel) {
                    if let Ok(dev) = audio::devices::find_input_device(None) {
                        if dev_label(&dev, "<entrada>") != s.input_id {
                            info!("Dispositivo padrão de entrada mudou; reiniciando entrada.");
                            stats.input_error.store(true, Ordering::Release);
                        }
                    }
                }
                if follows_default(output_sel) {
                    if let Ok(dev) = audio::devices::find_output_device(None) {
                        if dev_label(&dev, "<saída>") != s.output_id {
                            info!("Dispositivo padrão de saída mudou; reiniciando saída.");
                            stats.output_error.store(true, Ordering::Release);
                        }
                    }
                }
                last_default_check = now;
            }

            if stats.input_error.load(Ordering::Acquire) && in_retry_at.is_none_or(|t| now >= t) {
                match s.restart_input(input_sel) {
                    Ok(true) => {
                        in_backoff.reset();
                        in_retry_at = None;
                    }
                    Ok(false) => {
                        info!("Taxa/buffer de entrada alterados; reconstruindo sessão.");
                        need_full_rebuild = true;
                    }
                    Err(err) => {
                        let delay = in_backoff.next_delay();
                        warn!(
                            "Falha ao reiniciar entrada: {}. Nova tentativa em {} ms.",
                            err,
                            delay.as_millis()
                        );
                        in_retry_at = Some(now + delay);
                    }
                }
            }

            if !need_full_rebuild
                && stats.output_error.load(Ordering::Acquire)
                && out_retry_at.is_none_or(|t| now >= t)
            {
                match s.restart_output(output_sel) {
                    Ok(true) => {
                        out_backoff.reset();
                        out_retry_at = None;
                    }
                    Ok(false) => {
                        info!("Taxa/canais de saída alterados; reconstruindo sessão.");
                        need_full_rebuild = true;
                    }
                    Err(err) => {
                        let delay = out_backoff.next_delay();
                        warn!(
                            "Falha ao reiniciar saída: {}. Nova tentativa em {} ms.",
                            err,
                            delay.as_millis()
                        );
                        out_retry_at = Some(now + delay);
                    }
                }
            }
        }

        if need_full_rebuild {
            if let Some(mut s) = session.take() {
                s.shutdown();
            }
            full_retry_at = Some(now);
            continue;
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
        thread::sleep(Duration::from_millis(100));
    }

    if let Some(mut s) = session.take() {
        s.shutdown();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio::udp::{bytes_to_i16, FRAME_BYTES_STEREO, FRAME_SAMPLES};

    #[test]
    fn pack_stereo_frame_converts_and_clamps() {
        // 5 ms estéreo: L=0.5, R=-0.5 intercalados.
        let mut frame = Vec::with_capacity(FRAME_SAMPLES * 2);
        for _ in 0..FRAME_SAMPLES {
            frame.push(0.5f32);
            frame.push(-0.5f32);
        }
        let pcm = pack_stereo_frame(&frame, 1.0);
        assert_eq!(pcm.len(), FRAME_BYTES_STEREO);
        let samples = bytes_to_i16(&pcm).expect("i16");
        assert_eq!(samples.len(), FRAME_SAMPLES * 2);
        assert_eq!(samples[0], (0.5 * 32767.0) as i16);
        assert_eq!(samples[1], (-0.5 * 32767.0) as i16);
        // Ganho 2x com clamp: 0.8 -> 1.0, não estoura o i16.
        let loud = vec![0.8f32; FRAME_SAMPLES * 2];
        let pcm2 = pack_stereo_frame(&loud, 2.0);
        let s2 = bytes_to_i16(&pcm2).expect("i16");
        assert!(s2.iter().all(|&v| v == 32767));
        // Volume 0 = silêncio.
        let pcm3 = pack_stereo_frame(&loud, 0.0);
        assert!(bytes_to_i16(&pcm3).expect("i16").iter().all(|&v| v == 0));
    }

    #[test]
    fn pack_stereo_frame_pads_short_frame_with_silence() {
        let pcm = pack_stereo_frame(&[0.25f32, -0.25f32], 1.0);
        assert_eq!(pcm.len(), FRAME_BYTES_STEREO);
        let samples = bytes_to_i16(&pcm).expect("i16");
        assert_eq!(samples[0], (0.25 * 32767.0) as i16);
        assert_eq!(samples[1], (-0.25 * 32767.0) as i16);
        assert!(samples[2..].iter().all(|&v| v == 0));
    }

    /// Correção da Parte 9, fix 5 (--monitor-mic): a mistura soma
    /// o microfone (com ganho) no quadro do PC, com limite.
    #[test]
    fn mix_monitor_frame_adds_mic_and_clamps() {
        // PC em silêncio + mic 0.4 a 0.5x = 0.2 nos dois canais.
        let mut frame = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
        let mic = [0.4f32; PC_AUDIO_FRAME_SAMPLES];
        mix_monitor_frame(&mut frame, &mic, 0.5);
        assert!(frame.iter().all(|&v| (v - 0.2).abs() < 1e-6));
        // PC 0.6 + mic 0.9 a 0.5x = 1.05 -> limita em 1.0.
        let mut loud = [0.6f32; PC_AUDIO_FRAME_SAMPLES];
        let mic_loud = [0.9f32; PC_AUDIO_FRAME_SAMPLES];
        mix_monitor_frame(&mut loud, &mic_loud, 0.5);
        assert!(loud.iter().all(|&v| v == 1.0));
        // Ganho 0 ou microfone em silêncio: o quadro não muda.
        let mut untouched = [0.3f32; PC_AUDIO_FRAME_SAMPLES];
        mix_monitor_frame(&mut untouched, &mic, 0.0);
        assert!(untouched.iter().all(|&v| v == 0.3));
        let mut untouched2 = [0.3f32; PC_AUDIO_FRAME_SAMPLES];
        mix_monitor_frame(&mut untouched2, &[0.0f32; PC_AUDIO_FRAME_SAMPLES], 0.5);
        assert!(untouched2.iter().all(|&v| v == 0.3));
    }

    /// Bug da Parte 8: o emissor retirava só 2 amostras por quadro
    /// (pop_frame) e empacotava 480 — o buffer enchia e o envio
    /// travava. pop_full_stereo_frame deve retirar um quadro inteiro.
    #[test]
    fn cpu_usage_percent_computes() {
        // 100 ticks (1 s de CPU) em 2 s de parede = 50%.
        assert!((cpu_usage_percent(1000, 1100, Duration::from_secs(2)) - 50.0).abs() < 0.01);
        // Sem avanço de ticks = 0%; sem tempo = 0% (sem divisão por zero).
        assert_eq!(cpu_usage_percent(1000, 1000, Duration::from_secs(2)), 0.0);
        assert_eq!(cpu_usage_percent(1000, 1100, Duration::from_secs(0)), 0.0);
        // 200 ticks em 1 s = 200% (mais de um núcleo trabalhando).
        assert!((cpu_usage_percent(0, 200, Duration::from_secs(1)) - 200.0).abs() < 0.01);
    }

    #[test]
    fn pop_full_stereo_frame_drains_whole_5ms_packet() {
        use audio::processing::push_frame_mapped;
        use ringbuf::traits::Observer;
        let cap = PC_AUDIO_FRAME_SAMPLES * 4;
        let (mut prod, mut cons) = HeapRb::<f32>::new(cap).split();
        // Simula a captura mono (1 ch) duplicada para estéreo:
        // 240 amostras mono viram 480 amostras estéreo no buffer.
        for i in 0..FRAME_SAMPLES {
            let v = i as f32 / FRAME_SAMPLES as f32;
            assert!(push_frame_mapped(&mut prod, 1, 2, &[v]));
        }
        assert_eq!(cons.occupied_len(), PC_AUDIO_FRAME_SAMPLES);
        let mut out = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
        assert!(pop_full_stereo_frame(&mut cons, &mut out));
        assert_eq!(cons.occupied_len(), 0);
        // L == R em cada par, com a rampa mono original.
        for i in 0..FRAME_SAMPLES {
            let expect = i as f32 / FRAME_SAMPLES as f32;
            assert_eq!(out[i * 2], expect);
            assert_eq!(out[i * 2 + 1], expect);
        }
        // O pacote empacotado a partir daqui tem 960 bytes de áudio real.
        let pcm = pack_stereo_frame(&out, 1.0);
        assert_eq!(pcm.len(), FRAME_BYTES_STEREO);
        let samples = bytes_to_i16(&pcm).expect("i16");
        assert!(samples.iter().any(|&v| v != 0));
    }

    #[test]
    fn pop_full_stereo_frame_needs_whole_packet() {
        use audio::processing::push_frame_mapped;
        use ringbuf::traits::Observer;
        let (mut prod, mut cons) = HeapRb::<f32>::new(PC_AUDIO_FRAME_SAMPLES * 2).split();
        // Só meio quadro (120 amostras mono -> 240 estéreo): não pode
        // consumir nada, senão desalinharia L/R.
        for _ in 0..(FRAME_SAMPLES / 2) {
            assert!(push_frame_mapped(&mut prod, 1, 2, &[0.5]));
        }
        assert_eq!(cons.occupied_len(), FRAME_SAMPLES);
        let mut out = [0.0f32; PC_AUDIO_FRAME_SAMPLES];
        assert!(!pop_full_stereo_frame(&mut cons, &mut out));
        assert_eq!(cons.occupied_len(), FRAME_SAMPLES);
        // Completa o quadro e aí sim retira tudo.
        for _ in 0..(FRAME_SAMPLES / 2) {
            assert!(push_frame_mapped(&mut prod, 1, 2, &[0.5]));
        }
        assert!(pop_full_stereo_frame(&mut cons, &mut out));
        assert_eq!(cons.occupied_len(), 0);
        assert!(out.iter().all(|&v| v == 0.5));
    }

    /// Correção da Parte 9: o loop de envio gira mais rápido que a
    /// cadência de 5 ms da captura, então "iteração sem quadro" não
    /// é underrun. Correção da Parte 9, fix 6: só conta quando
    /// passou um período inteiro de quadro (10 ms) desde o último
    /// quadro enviado sem nada para enviar — antes do primeiro
    /// quadro, não conta.
    #[test]
    fn underrun_counter_counts_real_starvation_only() {
        let mut c = UnderrunCounter::default();
        let t0 = Instant::now();
        // Antes do primeiro quadro enviado: esperando a captura,
        // não é fome.
        assert!(!c.note_empty(t0));
        assert!(!c.note_empty(t0 + Duration::from_millis(20)));
        c.note_sent(t0);
        // Dentro do intervalo do próximo quadro: não conta.
        assert!(!c.note_empty(t0 + Duration::from_millis(2)));
        assert!(!c.note_empty(t0 + Duration::from_millis(9)));
        // Passou um período inteiro de quadro sem nada: conta.
        assert!(c.note_empty(t0 + Duration::from_millis(11)));
        // Logo depois: não conta de novo (no máximo 1 a cada 5 ms).
        assert!(!c.note_empty(t0 + Duration::from_millis(12)));
        assert!(c.note_empty(t0 + Duration::from_millis(16)));
        // Quadro enviado recomeça a contagem do zero.
        c.note_sent(t0 + Duration::from_millis(16));
        assert!(!c.note_empty(t0 + Duration::from_millis(20)));
        assert!(c.note_empty(t0 + Duration::from_millis(27)));
    }

    /// Correção da Parte 9, fix 7: os medidores VU do full-duplex
    /// têm que ser independentes — o "VU mic" só recebe os
    /// quadros do celular e o "VU cap" só os quadros do PC. O
    /// bug era usar o `bridge_stats` compartilhado, que os
    /// callbacks CPAL também alimentam (captura -> input_meter,
    // reprodução -> output_meter): o VU do mic passava a
    // acompanhar o VU da captura, parecendo que o microfone
    // tocava a música. Dois medidores separados não vazam um
    // para o outro.
    #[test]
    fn full_duplex_meters_are_independent() {
        use crate::audio::processing::LevelMeter;
        let mic = LevelMeter::default();
        let cap = LevelMeter::default();
        // Só a captura (música alta) alimenta o medidor dela.
        cap.update(1.0, 0.8);
        let (mic_peak, mic_rms) = mic.take_snapshot();
        assert_eq!(mic_peak, 0.0, "o VU do mic não pode ver a música");
        assert_eq!(mic_rms, 0.0);
        let (cap_peak, cap_rms) = cap.take_snapshot();
        assert_eq!(cap_peak, 1.0);
        assert_eq!(cap_rms, 0.8);
        // Só o microfone (voz) alimenta o medidor dele: o pico da
        // captura volta a 0 no próximo snapshot (o pico zera ao
        // ler); o RMS guarda o último valor, não o da voz.
        mic.update(0.5, 0.25);
        let (cap_peak2, _) = cap.take_snapshot();
        assert_eq!(cap_peak2, 0.0, "o pico da captura não pode ver a voz");
        let (mic_peak2, mic_rms2) = mic.take_snapshot();
        assert_eq!(mic_peak2, 0.5);
        assert_eq!(mic_rms2, 0.25);
    }
}
