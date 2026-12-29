//! Roteamento explícito dos streams do Voice2Sound no PipeWire/PulseAudio
//! (correção da Parte 9, fix 5).
//!
//! O problema: no `--full-duplex` (e no `--android-mic`), o CPAL abre
//! a saída na rota PipeWire (`alsa:pipewire`), que leva o áudio ao
//! sink **padrão**. Se o sink padrão for o `voice2sound-speaker` (o
//! que o teste da Parte 8 deixava configurado), o áudio do microfone
//! do celular é escrito no speaker — e o monitor desse sink é
//! justamente a fonte de onde o PC captura o áudio para mandar de
//! volta ao celular. A voz do usuário volta no fone. Não é eco
//! acústico, é roteamento dentro do PC.
//!
//! A correção não depende do sink padrão nem do CPAL achar os
//! dispositivos virtuais pelo nome (ele não acha — só via
//! `alsa:pipewire`/`alsa:default`): depois de abrir os streams, o
//! app move os **seus próprios** streams com `pactl` — o sink-input
//! (reprodução do microfone) vai para o `voice2sound-mic-sink` e o
//! source-output (captura do áudio do PC) vai para o
//! `voice2sound-speaker.monitor`. Só streams do próprio processo
//! (mesmo PID) são movidos; os streams dos outros apps (ex.: o
//! player de música) não são tocados.
//!
//! Se o `pactl` não existir ou os dispositivos virtuais não
//! estiverem criados, o roteamento falha com aviso e o app continua
//! rodando como antes — o usuário ainda pode acertar a rota à mão
//! (ver `docs/full-duplex.md`).

use std::collections::HashMap;
use std::process::Command;

use log::{info, warn};

/// Sink que o Discord/Meet lê (fonte `voice2sound-mic` é o remap
/// do monitor dele): para cá vai o microfone do celular.
pub const MIC_SINK: &str = "voice2sound-mic-sink";
/// Monitor do sink de áudio do PC: de cá vem o áudio do PC.
pub const SPEAKER_MONITOR: &str = "voice2sound-speaker.monitor";

/// Nome do binário, usado como fallback quando o stream não traz
/// o PID do processo (alguns servidores omitem a propriedade).
const OUR_BINARY: &str = "voice2sound";

/// Um stream de áudio listado pelo `pactl` (sink-input ou
/// source-output), com o dispositivo onde ele está e de quem ele é.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub id: u32,
    /// Índice do sink (sink-input) ou da source (source-output)
    /// onde o stream está ligado.
    pub device_index: u32,
    pub pid: Option<u32>,
    pub binary: Option<String>,
}

/// Uma ação de roteamento: mover um stream para o dispositivo certo.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteAction {
    /// `move-sink-input` ou `move-source-output`.
    pub command: &'static str,
    pub stream_id: u32,
    pub target: String,
}

/// Resultado de uma tentativa de roteamento (para log e teste).
#[derive(Debug, Default)]
pub struct RoutingReport {
    pub sink_inputs_moved: usize,
    pub source_outputs_moved: usize,
    pub our_streams: usize,
    /// Algum stream nosso estava no lugar errado (ex.: o microfone
    /// no speaker — o loopback que esta correção elimina).
    pub loopback_found: bool,
    pub error: Option<String>,
}

/// Estado do roteador: guarda o último erro para não repetir o
/// mesmo aviso a cada ciclo, e se o "tudo certo" já foi anunciado.
pub struct Router {
    last_error: Option<String>,
    announced_ok: bool,
}

impl Router {
    pub fn new() -> Self {
        Self {
            last_error: None,
            announced_ok: false,
        }
    }

    /// Garante o roteamento dos streams deste processo (chamado na
    /// largada e a cada ciclo de relatório, para cobrir streams
    /// recriados após falha). `route_output` move a reprodução do
    /// microfone para o mic-sink; `route_input` move a captura
    /// para o monitor do speaker.
    pub fn ensure(&mut self, route_output: bool, route_input: bool) {
        let report = ensure_routing(route_output, route_input);
        if let Some(err) = &report.error {
            if self.last_error.as_deref() != Some(err.as_str()) {
                warn!("Roteamento explícito indisponível: {}. O áudio segue o sink/fonte padrão — confira a rota em docs/full-duplex.md.", err);
                self.last_error = Some(err.clone());
                self.announced_ok = false;
            }
            return;
        }
        self.last_error = None;
        if report.sink_inputs_moved > 0 || report.source_outputs_moved > 0 {
            info!(
                "Roteamento explícito aplicado: {} saída(s) movida(s) para {} e {} captura(s) movida(s) para {}.",
                report.sink_inputs_moved, MIC_SINK, report.source_outputs_moved, SPEAKER_MONITOR
            );
            self.announced_ok = false;
        }
        if report.loopback_found {
            warn!("Microfone estava sendo escrito no {} (a voz voltava no áudio do celular); movido para {}.", SPEAKER_MONITOR.trim_end_matches(".monitor"), MIC_SINK);
        }
        if report.our_streams > 0 && !self.announced_ok {
            info!(
                "Roteamento explícito ativo: microfone do celular -> {} ({} stream(s) nosso(s) no lugar certo).",
                MIC_SINK, report.our_streams
            );
            self.announced_ok = true;
        }
    }
}

/// Planejamento puro do roteamento (sem rodar pactl): decide quais
/// streams mover, a partir das listas já lidas. Devolve as ações,
/// se algum stream nosso estava no lugar errado (loopback) e
/// quantos streams nossos existem.
pub fn plan_actions(
    sink_inputs: &[StreamInfo],
    source_outputs: &[StreamInfo],
    sinks: &HashMap<String, u32>,
    sources: &HashMap<String, u32>,
    pid: u32,
    route_output: bool,
    route_input: bool,
) -> (Vec<RouteAction>, bool, usize) {
    let mut actions = Vec::new();
    let mut loopback = false;
    let mut ours = 0;
    if route_output {
        if let Some(&mic_idx) = sinks.get(MIC_SINK) {
            for s in sink_inputs {
                if !is_ours(s, pid) {
                    continue;
                }
                ours += 1;
                if s.device_index != mic_idx {
                    // No speaker (ou em outro sink): é o loopback.
                    loopback = true;
                    actions.push(RouteAction {
                        command: "move-sink-input",
                        stream_id: s.id,
                        target: MIC_SINK.to_string(),
                    });
                }
            }
        }
    }
    if route_input {
        if let Some(&spk_idx) = sources.get(SPEAKER_MONITOR) {
            for s in source_outputs {
                if !is_ours(s, pid) {
                    continue;
                }
                ours += 1;
                if s.device_index != spk_idx {
                    actions.push(RouteAction {
                        command: "move-source-output",
                        stream_id: s.id,
                        target: SPEAKER_MONITOR.to_string(),
                    });
                }
            }
        }
    }
    (actions, loopback, ours)
}

/// Roda o roteamento uma vez. Não falha o processo: qualquer
/// problema volta em `RoutingReport.error` e o chamador decide.
pub fn ensure_routing(route_output: bool, route_input: bool) -> RoutingReport {
    let mut report = RoutingReport::default();
    let sinks = match run_pactl(&["list", "short", "sinks"]).and_then(|out| {
        Ok(parse_short_devices(&out))
    }) {
        Ok(map) => map,
        Err(err) => {
            report.error = Some(err);
            return report;
        }
    };
    let sources = match run_pactl(&["list", "short", "sources"])
        .and_then(|out| Ok(parse_short_devices(&out)))
    {
        Ok(map) => map,
        Err(err) => {
            report.error = Some(err);
            return report;
        }
    };
    if route_output && !sinks.contains_key(MIC_SINK) {
        report.error = Some(format!(
            "sink {} não encontrado (crie os dispositivos virtuais da Parte 1)",
            MIC_SINK
        ));
        return report;
    }
    if route_input && !sources.contains_key(SPEAKER_MONITOR) {
        report.error = Some(format!(
            "fonte {} não encontrada (crie os dispositivos virtuais da Parte 1)",
            SPEAKER_MONITOR
        ));
        return report;
    }

    let pid = std::process::id();
    let mut sink_inputs = Vec::new();
    let mut source_outputs = Vec::new();
    if route_output {
        match run_pactl(&["list", "sink-inputs"]) {
            Ok(out) => sink_inputs = parse_streams(&out),
            Err(err) => {
                report.error = Some(err);
                return report;
            }
        }
    }
    if route_input {
        match run_pactl(&["list", "source-outputs"]) {
            Ok(out) => source_outputs = parse_streams(&out),
            Err(err) => {
                report.error = Some(err);
                return report;
            }
        }
    }
    let (actions, loopback, ours) = plan_actions(
        &sink_inputs,
        &source_outputs,
        &sinks,
        &sources,
        pid,
        route_output,
        route_input,
    );
    report.loopback_found = loopback;
    report.our_streams = ours;

    for action in &actions {
        match run_pactl(&[
            action.command,
            &action.stream_id.to_string(),
            &action.target,
        ]) {
            Ok(_) => {
                if action.command == "move-sink-input" {
                    report.sink_inputs_moved += 1;
                } else {
                    report.source_outputs_moved += 1;
                }
            }
            Err(err) => {
                // Um move falhou (ex.: o stream fechou no meio):
                // registra e segue; o próximo ciclo tenta de novo.
                report.error = Some(format!(
                    "falha ao mover stream {} ({}) para {}: {}",
                    action.stream_id, action.command, action.target, err
                ));
                return report;
            }
        }
    }
    report
}

fn is_ours(stream: &StreamInfo, pid: u32) -> bool {
    // Com PID presente, ele decide: outro PID é outro processo,
    // mesmo que o binário seja igual (outra instância do app).
    // Sem PID, o nome do binário é o fallback.
    match stream.pid {
        Some(p) => p == pid,
        None => stream
            .binary
            .as_deref()
            .is_some_and(|b| b == OUR_BINARY),
    }
}

/// Roda `pactl` e devolve a saída em texto. Erro se o binário não
/// existir, se o comando falhar ou se a saída não for UTF-8.
fn run_pactl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("pactl")
        .args(args)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "pactl não encontrado (instale o pulseaudio-utils ou rode com PipeWire)".to_string()
            } else {
                format!("falha ao rodar pactl {}: {}", args.join(" "), e)
            }
        })?;
    if !output.status.success() {
        return Err(format!(
            "pactl {} falhou: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|e| format!("saída do pactl não é UTF-8: {}", e))
}

/// `pactl list short sinks|sources`: linhas `índice\tnome\t...`.
/// Devolve nome -> índice.
pub fn parse_short_devices(text: &str) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split('\t');
        if let (Some(idx), Some(name)) = (parts.next(), parts.next()) {
            if let Ok(idx) = idx.trim().parse::<u32>() {
                map.insert(name.trim().to_string(), idx);
            }
        }
    }
    map
}

/// `pactl list sink-inputs` / `pactl list source-outputs`: blocos
/// `Sink Input #N` / `Source Output #N` com `Sink: <idx>` ou
/// `Source: <idx>` e, em `Properties:`, `application.process.id`
/// e `application.process.binary`.
pub fn parse_streams(text: &str) -> Vec<StreamInfo> {
    let mut streams = Vec::new();
    let mut current: Option<StreamInfo> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Sink Input #")
            .or_else(|| trimmed.strip_prefix("Source Output #"))
        {
            if let Some(prev) = current.take() {
                streams.push(prev);
            }
            if let Ok(id) = rest.trim().parse::<u32>() {
                current = Some(StreamInfo {
                    id,
                    device_index: u32::MAX,
                    pid: None,
                    binary: None,
                });
            }
            continue;
        }
        let Some(s) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = trimmed.strip_prefix("Sink:") {
            if let Ok(idx) = rest.trim().parse::<u32>() {
                s.device_index = idx;
            }
        } else if let Some(rest) = trimmed.strip_prefix("Source:") {
            if let Ok(idx) = rest.trim().parse::<u32>() {
                s.device_index = idx;
            }
        } else if let Some(rest) = trimmed.strip_prefix("application.process.id") {
            if let Some(v) = rest.split('=').nth(1) {
                s.pid = v.trim().trim_matches('"').parse::<u32>().ok();
            }
        } else if let Some(rest) = trimmed.strip_prefix("application.process.binary") {
            if let Some(v) = rest.split('=').nth(1) {
                s.binary = Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    if let Some(prev) = current.take() {
        streams.push(prev);
    }
    streams
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT_SINKS: &str = "70\tvoice2sound-mic-sink\tPipeWire\tfloat32le 2ch 48000Hz\tIDLE\n\
        89\tvoice2sound-speaker\tPipeWire\tfloat32le 2ch 48000Hz\tIDLE\n\
        90\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n";

    const SHORT_SOURCES: &str = "70\tvoice2sound-mic-sink.monitor\tPipeWire\tfloat32le 2ch 48000Hz\tIDLE\n\
        89\tvoice2sound-speaker.monitor\tPipeWire\tfloat32le 2ch 48000Hz\tIDLE\n";

    const SINK_INPUTS: &str = "Sink Input #5\n\
        \tDriver: protocol-native.c\n\
        \tOwner Module: 8\n\
        \tClient: 12\n\
        \tSink: 89\n\
        \tSample Specification: float32le 2ch 48000Hz\n\
        \tProperties:\n\
        \t\tapplication.name = \"ALSA Playback\"\n\
        \t\tapplication.process.id = \"1234\"\n\
        \t\tapplication.process.binary = \"voice2sound\"\n\
        \n\
        Sink Input #6\n\
        \tDriver: protocol-native.c\n\
        \tOwner Module: 8\n\
        \tClient: 13\n\
        \tSink: 89\n\
        \tSample Specification: s16le 2ch 48000Hz\n\
        \tProperties:\n\
        \t\tapplication.name = \"Playback\"\n\
        \t\tapplication.process.id = \"7777\"\n\
        \t\tapplication.process.binary = \"firefox\"\n\
        \n\
        Sink Input #7\n\
        \tDriver: protocol-native.c\n\
        \tOwner Module: 8\n\
        \tClient: 14\n\
        \tSink: 70\n\
        \tSample Specification: float32le 2ch 48000Hz\n\
        \tProperties:\n\
        \t\tapplication.name = \"ALSA Playback\"\n\
        \t\tapplication.process.id = \"1234\"\n\
        \t\tapplication.process.binary = \"voice2sound\"\n";

    const SOURCE_OUTPUTS: &str = "Source Output #3\n\
        \tDriver: protocol-native.c\n\
        \tOwner Module: 8\n\
        \tClient: 12\n\
        \tSource: 70\n\
        \tSample Specification: float32le 2ch 48000Hz\n\
        \tProperties:\n\
        \t\tapplication.name = \"ALSA Capture\"\n\
        \t\tapplication.process.id = \"1234\"\n\
        \t\tapplication.process.binary = \"voice2sound\"\n\
        \n\
        Source Output #4\n\
        \tDriver: protocol-native.c\n\
        \tOwner Module: 8\n\
        \tClient: 13\n\
        \tSource: 89\n\
        \tSample Specification: s16le 2ch 48000Hz\n\
        \tProperties:\n\
        \t\tapplication.name = \"ALSA Capture\"\n\
        \t\tapplication.process.id = \"1234\"\n\
        \t\tapplication.process.binary = \"voice2sound\"\n";

    #[test]
    fn parse_short_devices_maps_name_to_index() {
        let sinks = parse_short_devices(SHORT_SINKS);
        assert_eq!(sinks.get("voice2sound-mic-sink"), Some(&70));
        assert_eq!(sinks.get("voice2sound-speaker"), Some(&89));
        assert_eq!(sinks.len(), 3);
        let sources = parse_short_devices(SHORT_SOURCES);
        assert_eq!(sources.get("voice2sound-speaker.monitor"), Some(&89));
    }

    #[test]
    fn parse_streams_reads_sink_inputs() {
        let streams = parse_streams(SINK_INPUTS);
        assert_eq!(streams.len(), 3);
        assert_eq!(streams[0].id, 5);
        assert_eq!(streams[0].device_index, 89);
        assert_eq!(streams[0].pid, Some(1234));
        assert_eq!(streams[0].binary.as_deref(), Some("voice2sound"));
        assert_eq!(streams[1].binary.as_deref(), Some("firefox"));
        assert_eq!(streams[2].device_index, 70);
    }

    #[test]
    fn parse_streams_reads_source_outputs() {
        let streams = parse_streams(SOURCE_OUTPUTS);
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].id, 3);
        assert_eq!(streams[0].device_index, 70);
        assert_eq!(streams[1].device_index, 89);
    }

    /// Decisão de roteamento via a função pura usada pelo
    /// ensure_routing: só os streams do próprio processo são
    /// movidos, e só quando estão no dispositivo errado.
    fn plan_for_test(pid: u32) -> (Vec<RouteAction>, bool, usize) {
        let sinks = parse_short_devices(SHORT_SINKS);
        let sources = parse_short_devices(SHORT_SOURCES);
        plan_actions(
            &parse_streams(SINK_INPUTS),
            &parse_streams(SOURCE_OUTPUTS),
            &sinks,
            &sources,
            pid,
            true,
            true,
        )
    }

    #[test]
    fn routing_moves_only_our_misrouted_streams() {
        // PID 1234 = voice2sound; o stream #5 (nosso, no speaker)
        // tem que ir para o mic-sink, o #7 (nosso, já no mic-sink)
        // fica, e o #6 (firefox, no speaker) não é tocado.
        let (actions, loopback, ours) = plan_for_test(1234);
        assert!(loopback, "o stream no speaker é o loopback");
        assert_eq!(ours, 4);
        assert_eq!(actions.len(), 2);
        assert_eq!(
            actions[0],
            RouteAction {
                command: "move-sink-input",
                stream_id: 5,
                target: MIC_SINK.to_string(),
            }
        );
        // Captura nossa #3 está no monitor do mic-sink (70) e tem
        // que ir para o monitor do speaker (89); a #4 já está lá.
        assert_eq!(
            actions[1],
            RouteAction {
                command: "move-source-output",
                stream_id: 3,
                target: SPEAKER_MONITOR.to_string(),
            }
        );
    }

    #[test]
    fn routing_ignores_other_apps_streams() {
        // PID 9999 (firefox): nenhum stream é nosso, nada a mover.
        let (actions, loopback, ours) = plan_for_test(9999);
        assert!(!loopback);
        assert_eq!(ours, 0);
        assert!(actions.is_empty());
    }

    #[test]
    fn routing_matches_by_binary_when_pid_missing() {
        // Stream sem PID mas com binary voice2sound conta como nosso.
        let text = "Sink Input #9\n\tSink: 89\n\tProperties:\n\t\tapplication.process.binary = \"voice2sound\"\n";
        let streams = parse_streams(text);
        assert_eq!(streams.len(), 1);
        assert!(is_ours(&streams[0], 4242));
        // Sem PID e sem binary: não é nosso, não toca.
        let text2 = "Sink Input #10\n\tSink: 89\n\tProperties:\n\t\tapplication.name = \"Playback\"\n";
        let streams2 = parse_streams(text2);
        assert!(!is_ours(&streams2[0], 4242));
    }
}
