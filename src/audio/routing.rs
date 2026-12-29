//! Roteamento explícito dos streams do Voice2Sound no PipeWire/PulseAudio
//! (correção da Parte 9, fix 5; identificação refeita no fix 6).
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
//! são movidos; os streams dos outros apps (ex.: o player de
//! música) não são tocados.
//!
//! Por que o fix 5 não funcionou no s-mint (2026-12-29, 0.9.5):
//! ele identificava "nosso" stream só por `application.process.id`
//! (PID próprio, com fallback em `application.process.binary`).
//! Mas o stream que o PipeWire mostra para a saída ALSA do CPAL é
//! `application.name = "PipeWire ALSA [voice2sound]"`, com
//! `media.name = "ALSA Playback"` — e o bloco não trazia PID nem
//! binário para casar. Resultado: o roteador achava zero streams
//! nossos e não movia nada — e, pior, não logava nada nesse caso,
//! então a falha era invisível. O fix 6 identifica o stream por
//! todos os sinais que o PipeWire dá (PID, binário, cliente dono
//! do stream via `pactl list clients`, e `application.name`
//! contendo `voice2sound`), verifica depois de mover se o stream
//! ficou no lugar certo, e avisa alto no log quando não encontra
//! nenhum stream nosso ou quando o movimento não pega.
//!
//! Fix 9: na largada, o `ensure` rodava uma vez só — mas o stream
//! do CPAL pode demorar a aparecer no PipeWire (registro
//! assíncrono), então a primeira chamada podia não achar nada e o
//! primeiro quadro de áudio ia para o sink/fonte padrão antes do
//! ciclo de 2 s mover o stream. O `ensure_before_first_frame`
//! espera (até 2 s) o stream aparecer e ser movido, antes do
//! primeiro quadro; se o tempo esgotar, avisa no log e o app
//! segue — o ciclo de 2 s continua tentando.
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
    /// Índice do cliente dono do stream (`Client:` no pactl).
    pub client: Option<u32>,
    /// `application.name` (ex.: "PipeWire ALSA [voice2sound]").
    pub app_name: Option<String>,
    /// `media.name` (ex.: "ALSA Playback").
    pub media_name: Option<String>,
}

/// Um cliente listado pelo `pactl list clients`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientInfo {
    pub id: u32,
    pub pid: Option<u32>,
    pub binary: Option<String>,
    /// `application.name` do cliente.
    pub name: Option<String>,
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
    pub found_sink_inputs: usize,
    pub found_source_outputs: usize,
    /// Uma linha por stream encontrado (id, nome, PID, dispositivo).
    pub details: Vec<String>,
    /// Algum stream nosso estava no lugar errado (ex.: o microfone
    /// no speaker — o loopback que esta correção elimina).
    pub loopback_found: bool,
    /// Depois da passada, todo stream nosso confirmado no lugar
    /// certo (falso quando não há stream nosso para confirmar).
    pub verified: bool,
    pub error: Option<String>,
}

/// Estado do roteador: guarda o último erro / último aviso de
/// "nenhum stream nosso" para não repetir a mesma linha a cada
/// ciclo, e se o "tudo certo" já foi anunciado.
pub struct Router {
    last_error: Option<String>,
    last_no_streams: Option<String>,
    announced_ok: bool,
}

impl Router {
    pub fn new() -> Self {
        Self {
            last_error: None,
            last_no_streams: None,
            announced_ok: false,
        }
    }

    /// Garante o roteamento dos streams deste processo (chamado na
    /// largada e a cada ciclo de relatório, para cobrir streams
    /// recriados após falha). `route_output` move a reprodução do
    /// microfone para o mic-sink; `route_input` move a captura
    /// para o monitor do speaker. Devolve o relatório da última
    /// tentativa (ver `RoutingReport::verified`).
    pub fn ensure(&mut self, route_output: bool, route_input: bool) -> RoutingReport {
        let report = ensure_routing(route_output, route_input);
        if let Some(err) = &report.error {
            if self.last_error.as_deref() != Some(err.as_str()) {
                warn!(
                    "ROTEAMENTO FALHOU: {}. O áudio segue o sink/fonte padrão — a voz pode voltar no áudio do celular. Streams encontrados: {}.",
                    err,
                    if report.details.is_empty() {
                        "nenhum".to_string()
                    } else {
                        report.details.join(" | ")
                    }
                );
                self.last_error = Some(err.clone());
                self.announced_ok = false;
            }
            return report;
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
        if report.our_streams == 0 && (route_output || route_input) {
            // AVISO ALTO (fix 6): nenhum stream nosso encontrado —
            // o roteamento não moveu nada. Na 0.9.5 esse caso era
            // silencioso e a falha ficava invisível; agora o log
            // mostra o que foi encontrado, para o diagnóstico ser
            // possível sem adivinhar.
            let summary = format!(
                "{} sink-input(s), {} source-output(s): {}",
                report.found_sink_inputs,
                report.found_source_outputs,
                if report.details.is_empty() {
                    "nenhum".to_string()
                } else {
                    report.details.join(" | ")
                }
            );
            if self.last_no_streams.as_deref() != Some(summary.as_str()) {
                warn!(
                    "ROTEAMENTO: nenhum stream do voice2sound encontrado para mover — o microfone pode estar no sink errado e voltar no áudio do celular. Streams encontrados: {}. Confira `pactl list sink-inputs` e `pactl list clients` com o app rodando.",
                    summary
                );
                self.last_no_streams = Some(summary);
                self.announced_ok = false;
            }
            return report;
        }
        self.last_no_streams = None;
        if report.our_streams > 0 && !self.announced_ok {
            info!(
                "Roteamento explícito ativo: microfone do celular -> {} ({} stream(s) nosso(s) no lugar certo). Streams: {}.",
                MIC_SINK,
                report.our_streams,
                report.details.join(" | ")
            );
            self.announced_ok = true;
        }
        report
    }

    /// Espera o stream deste processo aparecer no PipeWire e ser
    /// movido para o lugar certo, ANTES do primeiro quadro de
    /// áudio (fix 9). Na largada, o stream do CPAL pode demorar a
    /// aparecer (registro assíncrono no PipeWire): uma única
    /// chamada a `ensure` podia não achar nada e o primeiro quadro
    /// ia para o sink/fonte padrão, voltando no áudio do celular.
    /// Repete `ensure` a cada 100 ms até o roteamento ser
    /// verificado (`verified`) ou até `timeout` esgotar; se
    /// esgotar, avisa no log e devolve o último relatório — o app
    /// segue e o ciclo de 2 s continua tentando. Chamado só na
    /// largada, antes do loop principal.
    pub fn ensure_before_first_frame(
        &mut self,
        route_output: bool,
        route_input: bool,
        timeout: std::time::Duration,
    ) -> RoutingReport {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let report = self.ensure(route_output, route_input);
            if report.verified {
                return report;
            }
            if std::time::Instant::now() >= deadline {
                warn!(
                    "Roteamento não confirmado antes do primeiro quadro (streams ainda não apareceram ou não ficaram no lugar certo) — o áudio pode começar no sink/fonte padrão; o ciclo de 2 s continua tentando."
                );
                return report;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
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
    clients: &HashMap<u32, ClientInfo>,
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
                if !is_ours(s, pid, clients) {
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
                if !is_ours(s, pid, clients) {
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

/// Uma linha legível por stream, para o log e o diagnóstico.
fn describe(kind: &str, s: &StreamInfo, ours: bool) -> String {
    format!(
        "{} #{} app={} pid={} em={} nosso={}",
        kind,
        s.id,
        s.app_name.as_deref().unwrap_or("-"),
        s.pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string()),
        s.device_index,
        if ours { "sim" } else { "não" }
    )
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

    // Clientes são só um sinal a mais para identificar nossos
    // streams (o dono do stream via `Client:`): se a lista
    // falhar, segue sem ela, sem erro.
    let clients = run_pactl(&["list", "clients"])
        .map(|out| parse_clients(&out))
        .unwrap_or_default();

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
        &clients,
        pid,
        route_output,
        route_input,
    );
    report.loopback_found = loopback;
    report.our_streams = ours;
    report.found_sink_inputs = sink_inputs.len();
    report.found_source_outputs = source_outputs.len();
    for s in &sink_inputs {
        report.details.push(describe(
            "sink-input",
            s,
            is_ours(s, pid, &clients),
        ));
    }
    for s in &source_outputs {
        report.details.push(describe(
            "source-output",
            s,
            is_ours(s, pid, &clients),
        ));
    }

    let mut moved = 0;
    for action in &actions {
        match run_pactl(&[
            action.command,
            &action.stream_id.to_string(),
            &action.target,
        ]) {
            Ok(_) => {
                moved += 1;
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

    // Verificação pós-movimento (fix 6): relê as listas e confere
    // se todo stream nosso ficou no lugar certo. Um movimento que
    // não pega (ou que o servidor desfaz) não pode passar em
    // silêncio como na 0.9.5.
    if moved > 0 {
        let (again_actions, again_loopback, again_ours) = match verify_routing(
            route_output, route_input, &sinks, &sources, &clients, pid,
        ) {
            Ok(v) => v,
            Err(err) => {
                report.error = Some(format!(
                    "movimento aplicado, mas não foi possível verificar o resultado: {}",
                    err
                ));
                return report;
            }
        };
        report.loopback_found = report.loopback_found || again_loopback;
        report.verified = again_ours > 0 && again_actions.is_empty();
        if !report.verified {
            report.error = Some(format!(
                "roteamento aplicado, mas {} stream(s) nosso(s) continua(m) no lugar errado após o movimento (verifique `pactl list sink-inputs`)",
                again_actions.len()
            ));
            return report;
        }
    } else {
        report.verified = ours > 0 && !loopback;
    }
    report
}

/// Relê as listas de streams e planeja de novo: usado para
/// verificar se os movimentos pegaram. Devolve (ações que ainda
/// faltam, loopback, streams nossos).
fn verify_routing(
    route_output: bool,
    route_input: bool,
    sinks: &HashMap<String, u32>,
    sources: &HashMap<String, u32>,
    clients: &HashMap<u32, ClientInfo>,
    pid: u32,
) -> Result<(Vec<RouteAction>, bool, usize), String> {
    let mut sink_inputs = Vec::new();
    let mut source_outputs = Vec::new();
    if route_output {
        sink_inputs = parse_streams(&run_pactl(&["list", "sink-inputs"])?);
    }
    if route_input {
        source_outputs = parse_streams(&run_pactl(&["list", "source-outputs"])?);
    }
    Ok(plan_actions(
        &sink_inputs,
        &source_outputs,
        sinks,
        sources,
        clients,
        pid,
        route_output,
        route_input,
    ))
}

/// O stream é do nosso processo? Sinais, do mais forte ao mais
/// fraco — o PID presente decide sozinho; sem ele, valem o cliente
/// dono do stream, o binário e, por último, o nome da aplicação
/// contendo `voice2sound` (o caso do stream ALSA do CPAL no
/// PipeWire: `application.name = "PipeWire ALSA [voice2sound]"`,
/// sem PID nem binário no bloco).
fn is_ours(stream: &StreamInfo, pid: u32, clients: &HashMap<u32, ClientInfo>) -> bool {
    if let Some(p) = stream.pid {
        return p == pid;
    }
    if let Some(id) = stream.client {
        if let Some(c) = clients.get(&id) {
            if let Some(p) = c.pid {
                return p == pid;
            }
            if let Some(b) = &c.binary {
                return b == OUR_BINARY;
            }
            if let Some(n) = &c.name {
                if n.contains(OUR_BINARY) {
                    return true;
                }
            }
        }
    }
    if let Some(b) = &stream.binary {
        return b == OUR_BINARY;
    }
    if let Some(n) = &stream.app_name {
        return n.contains(OUR_BINARY);
    }
    false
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
/// `Source: <idx>`, `Client: <idx>` e, em `Properties:`,
/// `application.process.id`, `application.process.binary`,
/// `application.name` e `media.name`.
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
                    client: None,
                    app_name: None,
                    media_name: None,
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
        } else if let Some(rest) = trimmed.strip_prefix("Client:") {
            if let Ok(idx) = rest.trim().parse::<u32>() {
                s.client = Some(idx);
            }
        } else if let Some(rest) = trimmed.strip_prefix("application.process.id") {
            if let Some(v) = rest.split('=').nth(1) {
                s.pid = v.trim().trim_matches('"').parse::<u32>().ok();
            }
        } else if let Some(rest) = trimmed.strip_prefix("application.process.binary") {
            if let Some(v) = rest.split('=').nth(1) {
                s.binary = Some(v.trim().trim_matches('"').to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("application.name") {
            if let Some(v) = rest.split('=').nth(1) {
                s.app_name = Some(v.trim().trim_matches('"').to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("media.name") {
            if let Some(v) = rest.split('=').nth(1) {
                s.media_name = Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    if let Some(prev) = current.take() {
        streams.push(prev);
    }
    streams
}

/// `pactl list clients`: blocos `Client #N` com, em `Properties:`,
/// `application.process.id`, `application.process.binary` e
/// `application.name`.
pub fn parse_clients(text: &str) -> HashMap<u32, ClientInfo> {
    let mut map = HashMap::new();
    let mut current: Option<ClientInfo> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Client #") {
            if let Some(prev) = current.take() {
                map.insert(prev.id, prev);
            }
            if let Ok(id) = rest.trim().parse::<u32>() {
                current = Some(ClientInfo {
                    id,
                    pid: None,
                    binary: None,
                    name: None,
                });
            }
            continue;
        }
        let Some(c) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = trimmed.strip_prefix("application.process.id") {
            if let Some(v) = rest.split('=').nth(1) {
                c.pid = v.trim().trim_matches('"').parse::<u32>().ok();
            }
        } else if let Some(rest) = trimmed.strip_prefix("application.process.binary") {
            if let Some(v) = rest.split('=').nth(1) {
                c.binary = Some(v.trim().trim_matches('"').to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("application.name") {
            if let Some(v) = rest.split('=').nth(1) {
                c.name = Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    if let Some(prev) = current.take() {
        map.insert(prev.id, prev);
    }
    map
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

    /// O caso real do s-mint na 0.9.5: o stream ALSA do CPAL no
    /// PipeWire aparece só com `application.name =
    /// "PipeWire ALSA [voice2sound]"` e `media.name = "ALSA
    /// Playback"`, sem PID nem binário — e no sink errado (162,
    /// o speaker; o mic-sink é o 143).
    const ALSA_STREAM_NO_PID: &str = "Sink Input #21\n\
        \tDriver: PipeWire\n\
        \tOwner Module: n/a\n\
        \tClient: 45\n\
        \tSink: 162\n\
        \tSample Specification: float32le 2ch 48000Hz\n\
        \tProperties:\n\
        \t\tapplication.name = \"PipeWire ALSA [voice2sound]\"\n\
        \t\tmedia.name = \"ALSA Playback\"\n";

    const SHORT_SINKS_REAL: &str = "143\tvoice2sound-mic-sink\tPipeWire\tfloat32le 2ch 48000Hz\tSUSPENDED\n\
        162\tvoice2sound-speaker\tPipeWire\tfloat32le 2ch 48000Hz\tRUNNING\n";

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
        assert_eq!(streams[0].client, Some(12));
        assert_eq!(streams[0].app_name.as_deref(), Some("ALSA Playback"));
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

    #[test]
    fn parse_clients_reads_clients() {
        let text = "Client #45\n\
            \tDriver: PipeWire\n\
            \tOwner Module: n/a\n\
            \tProperties:\n\
            \t\tapplication.name = \"PipeWire ALSA [voice2sound]\"\n\
            \t\tapplication.process.id = \"1234\"\n\
            \t\tapplication.process.binary = \"voice2sound\"\n\
            \n\
            Client #46\n\
            \tDriver: PipeWire\n\
            \tProperties:\n\
            \t\tapplication.name = \"Firefox\"\n\
            \t\tapplication.process.id = \"7777\"\n";
        let clients = parse_clients(text);
        assert_eq!(clients.len(), 2);
        assert_eq!(clients[&45].pid, Some(1234));
        assert_eq!(clients[&45].binary.as_deref(), Some("voice2sound"));
        assert_eq!(clients[&46].pid, Some(7777));
        assert_eq!(clients[&46].binary, None);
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
            &HashMap::new(),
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
        assert!(is_ours(&streams[0], 4242, &HashMap::new()));
        // Sem PID e sem binary: não é nosso, não toca.
        let text2 = "Sink Input #10\n\tSink: 89\n\tProperties:\n\t\tapplication.name = \"Playback\"\n";
        let streams2 = parse_streams(text2);
        assert!(!is_ours(&streams2[0], 4242, &HashMap::new()));
    }

    #[test]
    fn routing_identifies_alsa_stream_by_app_name() {
        // O caso da 0.9.5 no s-mint: só application.name e
        // media.name, sem PID nem binário. Tem que ser nosso e
        // tem que ir para o mic-sink (143), saindo do speaker.
        let streams = parse_streams(ALSA_STREAM_NO_PID);
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].app_name.as_deref(), Some("PipeWire ALSA [voice2sound]"));
        assert_eq!(streams[0].media_name.as_deref(), Some("ALSA Playback"));
        assert!(streams[0].pid.is_none());
        assert!(is_ours(&streams[0], 4242, &HashMap::new()));
        let sinks = parse_short_devices(SHORT_SINKS_REAL);
        let sources = parse_short_devices(SHORT_SOURCES);
        let (actions, loopback, ours) = plan_actions(
            &streams,
            &[],
            &sinks,
            &sources,
            &HashMap::new(),
            4242,
            true,
            false,
        );
        assert!(loopback);
        assert_eq!(ours, 1);
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0],
            RouteAction {
                command: "move-sink-input",
                stream_id: 21,
                target: MIC_SINK.to_string(),
            }
        );
    }

    #[test]
    fn routing_ignores_foreign_alsa_stream() {
        // Outro app via ALSA: application.name genérico, PID de
        // outro processo — não é nosso, não toca.
        let text = "Sink Input #22\n\tSink: 162\n\tProperties:\n\t\tapplication.name = \"ALSA Playback\"\n\t\tapplication.process.id = \"7777\"\n\t\tmedia.name = \"ALSA Playback\"\n";
        let streams = parse_streams(text);
        assert!(!is_ours(&streams[0], 4242, &HashMap::new()));
    }

    #[test]
    fn routing_pid_decides_over_app_name() {
        // PID presente e diferente: não é nosso, mesmo com o nome
        // parecendo nosso (outra instância do app, outro processo).
        let text = "Sink Input #23\n\tSink: 162\n\tProperties:\n\t\tapplication.name = \"PipeWire ALSA [voice2sound]\"\n\t\tapplication.process.id = \"7777\"\n";
        let streams = parse_streams(text);
        assert!(!is_ours(&streams[0], 4242, &HashMap::new()));
    }

    #[test]
    fn routing_identifies_stream_via_owning_client() {
        // Stream sem PID nem binário no bloco, mas o cliente dono
        // dele (Client: 45) é nosso — tem que contar como nosso.
        let text = "Sink Input #24\n\tClient: 45\n\tSink: 162\n\tProperties:\n\t\tapplication.name = \"PipeWire ALSA [voice2sound]\"\n";
        let streams = parse_streams(text);
        let mut clients = HashMap::new();
        clients.insert(
            45,
            ClientInfo {
                id: 45,
                pid: Some(4242),
                binary: Some("voice2sound".to_string()),
                name: Some("PipeWire ALSA [voice2sound]".to_string()),
            },
        );
        clients.insert(
            46,
            ClientInfo {
                id: 46,
                pid: Some(7777),
                binary: None,
                name: Some("Firefox".to_string()),
            },
        );
        assert!(is_ours(&streams[0], 4242, &clients));
        // Mesmo stream, cliente de outro processo: não é nosso.
        let text2 = "Sink Input #25\n\tClient: 46\n\tSink: 162\n\tProperties:\n\t\tapplication.name = \"Playback\"\n";
        let streams2 = parse_streams(text2);
        assert!(!is_ours(&streams2[0], 4242, &clients));
    }

    #[test]
    fn ensure_before_first_frame_returns_when_unverifiable() {
        // Fix 9: sem PipeWire/pactl por aqui (nesta VM), o
        // roteamento não pode ser verificado — o método tem que
        // devolver sem travar e sem pânico, e rápido com tempo
        // zero (uma tentativa só), para a largada seguir e o
        // ciclo de 2 s continuar tentando.
        let start = std::time::Instant::now();
        let mut router = Router::new();
        let report =
            router.ensure_before_first_frame(true, true, std::time::Duration::from_millis(0));
        assert!(!report.verified, "sem PipeWire não há o que verificar");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "não pode ficar preso esperando"
        );
    }
}
