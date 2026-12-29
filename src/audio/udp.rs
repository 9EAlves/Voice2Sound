//! Transporte UDP e protocolo de sessão (Parte 6).
//!
//! Formato fixo do protótipo: PCM 48 kHz s16le, quadros de 5 ms
//! (mono 480 bytes/pacote, estéreo 960 bytes/pacote).
//!
//! Cabeçalho de 12 bytes (big-endian onde há multi-byte):
//!   versão(1) · tipo(1) · seq(2) · timestamp em amostras(4) · flags(1) · reservado(3)
//!   + payload PCM s16le.
//!
//! Tipos: 0 = áudio, 1 = heartbeat. Flags: bit 0 = estéreo (0 = mono).
//! Heartbeat a cada 1 s; sem heartbeat por 3 s = sessão caída.
//! Jitter buffer adaptativo 20–40 ms, começando em ~30 ms.
//! Sem tokio/async: `std::thread` + `UdpSocket` com timeouts.

use std::{
    collections::BTreeMap,
    io,
    net::{SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// Versão do protocolo.
pub const PROTOCOL_VERSION: u8 = 1;
/// Tamanho do cabeçalho em bytes.
pub const HEADER_LEN: usize = 12;
/// Taxa de amostragem fixa do protótipo.
pub const SAMPLE_RATE: u32 = 48_000;
/// Amostras por quadro de 5 ms a 48 kHz.
pub const FRAME_SAMPLES: usize = 240;
/// Bytes de PCM por quadro mono (5 ms, s16le).
pub const FRAME_BYTES_MONO: usize = FRAME_SAMPLES * 2;
/// Bytes de PCM por quadro estéreo (5 ms, s16le).
pub const FRAME_BYTES_STEREO: usize = FRAME_SAMPLES * 2 * 2;

/// Tipo de pacote: áudio.
pub const PKT_AUDIO: u8 = 0;
/// Tipo de pacote: heartbeat.
pub const PKT_HEARTBEAT: u8 = 1;

/// Intervalo entre heartbeats.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
/// Sem heartbeat por este tempo = sessão caída.
pub const SESSION_TIMEOUT: Duration = Duration::from_secs(3);

/// Jitter buffer: mínimo 20 ms = 4 quadros de 5 ms.
pub const JITTER_MIN_FRAMES: usize = 4;
/// Jitter buffer: máximo 40 ms = 8 quadros de 5 ms.
pub const JITTER_MAX_FRAMES: usize = 8;
/// Jitter buffer inicial: ~30 ms = 6 quadros.
pub const JITTER_START_FRAMES: usize = 6;
/// PLC: ganho aplicado ao quadro repetido (fade por quadro perdido).
pub const PLC_FADE: f32 = 0.85;

/// Flags do cabeçalho: bit 0 = estéreo.
pub const FLAG_STEREO: u8 = 0x01;

/// Um pacote do protocolo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// Tipo: [`PKT_AUDIO`] ou [`PKT_HEARTBEAT`].
    pub kind: u8,
    /// Número de sequência (u16, com wrap).
    pub seq: u16,
    /// Timestamp em amostras (48 kHz).
    pub timestamp: u32,
    /// Flags (bit 0 = estéreo).
    pub flags: u8,
    /// Payload PCM s16le (vazio em heartbeat).
    pub payload: Vec<u8>,
}

impl Packet {
    /// Cria um pacote de áudio.
    pub fn audio(seq: u16, timestamp: u32, stereo: bool, pcm: &[u8]) -> Self {
        Self {
            kind: PKT_AUDIO,
            seq,
            timestamp,
            flags: if stereo { FLAG_STEREO } else { 0 },
            payload: pcm.to_vec(),
        }
    }

    /// Cria um heartbeat (sem payload).
    pub fn heartbeat(seq: u16, timestamp: u32) -> Self {
        Self {
            kind: PKT_HEARTBEAT,
            seq,
            timestamp,
            flags: 0,
            payload: Vec::new(),
        }
    }

    /// Verdadeiro se o pacote carrega áudio estéreo.
    pub fn is_stereo(&self) -> bool {
        self.flags & FLAG_STEREO != 0
    }

    /// Serializa o pacote (cabeçalho + payload).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.push(PROTOCOL_VERSION);
        out.push(self.kind);
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.push(self.flags);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&self.payload);
        out
    }

    /// Desserializa e valida um datagrama recebido.
    pub fn decode(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < HEADER_LEN {
            return Err(format!(
                "pacote curto: {} bytes (mínimo {})",
                buf.len(),
                HEADER_LEN
            ));
        }
        if buf[0] != PROTOCOL_VERSION {
            return Err(format!(
                "versão de protocolo {} (esperada {})",
                buf[0], PROTOCOL_VERSION
            ));
        }
        let kind = buf[1];
        if kind != PKT_AUDIO && kind != PKT_HEARTBEAT {
            return Err(format!("tipo de pacote inválido: {}", kind));
        }
        if buf[9] != 0 || buf[10] != 0 || buf[11] != 0 {
            return Err("bytes reservados do cabeçalho devem ser zero".to_string());
        }
        let seq = u16::from_be_bytes([buf[2], buf[3]]);
        let timestamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let flags = buf[8];
        let payload = buf[HEADER_LEN..].to_vec();
        if kind == PKT_AUDIO && payload.is_empty() {
            return Err("pacote de áudio sem payload".to_string());
        }
        if kind == PKT_AUDIO && payload.len() % 2 != 0 {
            return Err("payload PCM com tamanho ímpar".to_string());
        }
        Ok(Self {
            kind,
            seq,
            timestamp,
            flags,
            payload,
        })
    }
}

/// Diferença de sequência com wrap (u16): positiva = `a` depois de `b`.
pub fn seq_diff(a: u16, b: u16) -> i32 {
    (a.wrapping_sub(b) as i16) as i32
}

/// Converte amostras i16 para bytes s16le.
pub fn i16_to_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Converte bytes s16le para amostras i16. Retorna erro se o tamanho for ímpar.
pub fn bytes_to_i16(buf: &[u8]) -> Result<Vec<i16>, String> {
    if buf.len() % 2 != 0 {
        return Err("payload PCM com tamanho ímpar".to_string());
    }
    let mut out = Vec::with_capacity(buf.len() / 2);
    for pair in buf.chunks_exact(2) {
        out.push(i16::from_le_bytes([pair[0], pair[1]]));
    }
    Ok(out)
}

/// Contadores do transporte (compartilháveis entre threads).
#[derive(Debug, Default)]
pub struct UdpStats {
    pub sent: AtomicU64,
    pub received: AtomicU64,
    pub lost: AtomicU64,
    pub out_of_order: AtomicU64,
    pub dropped_late: AtomicU64,
    pub plc_frames: AtomicU64,
    pub heartbeats_sent: AtomicU64,
    pub heartbeats_received: AtomicU64,
}

impl UdpStats {
    /// Resumo em uma linha, para log.
    pub fn summary(&self) -> String {
        format!(
            "tx={} rx={} perdidos={} fora_de_ordem={} descartados_atraso={} plc={} hb_tx={} hb_rx={}",
            self.sent.load(Ordering::Relaxed),
            self.received.load(Ordering::Relaxed),
            self.lost.load(Ordering::Relaxed),
            self.out_of_order.load(Ordering::Relaxed),
            self.dropped_late.load(Ordering::Relaxed),
            self.plc_frames.load(Ordering::Relaxed),
            self.heartbeats_sent.load(Ordering::Relaxed),
            self.heartbeats_received.load(Ordering::Relaxed),
        )
    }
}

/// Aprende o endereço do par a partir de um pacote recebido.
///
/// Regras (Parte 8 + Parte 9):
/// - Pacote vindo da porta de escuta do celular (onde o receiver
///   Android está ligado): usa o endereço inteiro (IP + porta).
/// - Pacote vindo de outra porta (ex.: o microfone, que sai de uma
///   porta efêmera): só atualiza o IP, mantendo a porta de escuta.
///   Isso cobre a reconexão de Wi-Fi em que o celular ganha um IP
///   novo por DHCP — o áudio do PC passa a ir para o IP novo sem
///   reiniciar nada — sem mandar o áudio para a porta efêmera,
///   onde ninguém escuta.
/// - Qualquer outro caso: mantém o endereço atual.
pub fn learn_remote(
    current: SocketAddr,
    from: SocketAddr,
    phone_listen_port: u16,
) -> SocketAddr {
    if from.port() == phone_listen_port {
        from
    } else if from.ip() != current.ip() {
        SocketAddr::new(from.ip(), current.port())
    } else {
        current
    }
}

/// Estimador de RTT por eco de heartbeat (Parte 9).
///
/// O PC anota o instante em que enviou cada heartbeat (por seq); o
/// celular devolve o heartbeat com a mesma seq (eco) assim que o
/// recebe. Quando o eco chega, o RTT é o tempo entre envio e eco, e
/// a latência de ida é estimada como RTT/2. Amostras com mais de 2 s
/// são descartadas (eco perdido ou sessão caída).
///
/// Correção da Parte 9, fix 6: o último RTT ficava congelado para
/// sempre quando o eco parava de chegar (no s-mint, travou em
/// 1862,7 ms por ~1 min) — o log mostrava um número velho como se
/// fosse atual. Agora a amostra expira: sem eco novo por 3 s, o
/// RTT passa a ser "sem medição" até o eco voltar.
#[derive(Debug, Default)]
pub struct RttEstimator {
    pending: std::collections::VecDeque<(u16, Instant)>,
    last_rtt: Option<Duration>,
    last_sample_at: Option<Instant>,
    samples: u64,
    sum: Duration,
}

/// Sem eco novo por este tempo, o último RTT é considerado velho
/// e deixa de ser mostrado (em vez de ficar congelado no log).
const RTT_STALE_AFTER: Duration = Duration::from_secs(3);

impl RttEstimator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Anota o envio de um heartbeat com esta seq.
    pub fn note_sent(&mut self, seq: u16, now: Instant) {
        self.prune(now);
        self.pending.push_back((seq, now));
        while self.pending.len() > 16 {
            self.pending.pop_front();
        }
    }

    /// Anota a chegada de um heartbeat (eco). Devolve o RTT se a
    /// seq corresponder a um heartbeat enviado recentemente.
    pub fn note_received(&mut self, seq: u16, now: Instant) -> Option<Duration> {
        self.prune(now);
        let pos = self.pending.iter().position(|(s, _)| *s == seq)?;
        let (_, sent_at) = self.pending.remove(pos).expect("posição válida");
        let rtt = now.duration_since(sent_at);
        self.last_rtt = Some(rtt);
        self.last_sample_at = Some(now);
        self.samples += 1;
        self.sum += rtt;
        Some(rtt)
    }

    /// Último RTT medido, em ms — mas só se a amostra for recente:
    /// sem eco novo por mais de 3 s, devolve `None` (sem medição),
    /// em vez de mostrar um valor congelado no log.
    pub fn last_rtt_ms_at(&self, now: Instant) -> Option<f64> {
        match (self.last_rtt, self.last_sample_at) {
            (Some(rtt), Some(at)) if now.duration_since(at) <= RTT_STALE_AFTER => {
                Some(rtt.as_secs_f64() * 1000.0)
            }
            _ => None,
        }
    }

    /// RTT médio de todas as amostras, em ms.
    pub fn avg_rtt_ms(&self) -> Option<f64> {
        if self.samples == 0 {
            None
        } else {
            Some(self.sum.as_secs_f64() * 1000.0 / self.samples as f64)
        }
    }

    pub fn samples(&self) -> u64 {
        self.samples
    }

    fn prune(&mut self, now: Instant) {
        while let Some((_, t)) = self.pending.front() {
            if now.duration_since(*t) > Duration::from_secs(2) {
                self.pending.pop_front();
            } else {
                break;
            }
        }
    }
}

/// Estado da sessão com o par remoto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Nunca recebemos nada do par ainda.
    Waiting,
    /// Heartbeat/pacote recebido nos últimos 3 s.
    Alive,
    /// Mais de 3 s sem nada do par.
    Down,
}

/// Resultado de inserir um quadro no jitter buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    Accepted,
    Duplicate,
    Late,
}

/// Um quadro pronto para reprodução (real ou PLC).
#[derive(Debug, Clone)]
pub struct JitterFrame {
    pub seq: u16,
    pub samples: Vec<i16>,
    /// Verdadeiro se o quadro foi gerado por PLC (perda).
    pub plc: bool,
}

/// Jitter buffer adaptativo (20–40 ms) com PLC.
///
/// Mantém os quadros ordenados por sequência. `pop_frame` só devolve
/// quadros quando o buffer atingiu o alvo, ou quando o quadro esperado
/// já chegou e há quadros posteriores enfileirados (nesse caso a falta
/// é tratada como perda e vira PLC).
pub struct JitterBuffer {
    channels: u16,
    frames: BTreeMap<u16, Vec<i16>>,
    expected_seq: Option<u16>,
    target_frames: usize,
    last_frame: Vec<i16>,
    consecutive_plc: u32,
    late_drops: u64,
    /// Ressincronizações após salto grande de seq (ex.: volta do
    /// Wi-Fi) — ver pop_frame.
    resyncs: u64,
    /// Contador de pushes sem perda, para reduzir o alvo gradualmente.
    clean_pushes: u32,
}

impl JitterBuffer {
    pub fn new(channels: u16) -> Self {
        Self {
            channels,
            frames: BTreeMap::new(),
            expected_seq: None,
            target_frames: JITTER_START_FRAMES,
            last_frame: vec![0; FRAME_SAMPLES * channels.max(1) as usize],
            consecutive_plc: 0,
            late_drops: 0,
            resyncs: 0,
            clean_pushes: 0,
        }
    }

    pub fn target_frames(&self) -> usize {
        self.target_frames
    }

    pub fn buffered_frames(&self) -> usize {
        self.frames.len()
    }

    pub fn late_drops(&self) -> u64 {
        self.late_drops
    }

    /// Quantas vezes o buffer ressincronizou após um salto de seq.
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// Insere um quadro. Pacotes duplicados ou mais antigos que o
    /// esperado são descartados.
    pub fn push(&mut self, seq: u16, samples: &[i16]) -> PushOutcome {
        if let Some(expected) = self.expected_seq {
            let diff = seq_diff(seq, expected);
            if diff < 0 {
                self.late_drops += 1;
                return PushOutcome::Late;
            }
            if diff == 0 && self.frames.contains_key(&seq) {
                return PushOutcome::Duplicate;
            }
            // Chegou fora de ordem (adiante do esperado, com buraco).
            if diff > 0 && !self.frames.contains_key(&seq) {
                // Não é erro fatal: o quadro esperado pode chegar depois.
            }
        }
        if self.frames.contains_key(&seq) {
            return PushOutcome::Duplicate;
        }
        // Amostras por quadro: mono 240, estéreo 480.
        let want = FRAME_SAMPLES * self.channels.max(1) as usize;
        let mut frame = vec![0i16; want];
        let n = samples.len().min(want);
        frame[..n].copy_from_slice(&samples[..n]);
        self.frames.insert(seq, frame);
        // Adaptação: atraso recorrente aumenta o alvo (até 40 ms).
        if self.late_drops > 0 && self.target_frames < JITTER_MAX_FRAMES {
            self.target_frames += 1;
            self.late_drops = 0;
            self.clean_pushes = 0;
        } else {
            self.clean_pushes += 1;
            if self.clean_pushes >= 200 && self.target_frames > JITTER_MIN_FRAMES {
                self.target_frames -= 1;
                self.clean_pushes = 0;
            }
        }
        // Teto de segurança: descarta o quadro mais antigo se explodir.
        while self.frames.len() > JITTER_MAX_FRAMES * 2 {
            if let Some((&oldest, _)) = self.frames.iter().next() {
                self.frames.remove(&oldest);
                self.late_drops += 1;
            } else {
                break;
            }
        }
        PushOutcome::Accepted
    }

    /// Gera um quadro PLC repetindo o último quadro com fade.
    fn plc_frame(&mut self, seq: u16) -> JitterFrame {
        self.consecutive_plc += 1;
        let gain = PLC_FADE.powi(self.consecutive_plc as i32);
        let samples: Vec<i16> = self
            .last_frame
            .iter()
            .map(|s| ((*s as f32) * gain).clamp(-32768.0, 32767.0) as i16)
            .collect();
        JitterFrame {
            seq,
            samples,
            plc: true,
        }
    }

    /// Retira o próximo quadro em ordem, ou `None` se ainda não há
    /// quadros suficientes no buffer.
    pub fn pop_frame(&mut self) -> Option<JitterFrame> {
        if self.frames.is_empty() {
            return None;
        }
        // Primeira chamada: sincroniza no menor seq presente.
        if self.expected_seq.is_none() {
            if self.frames.len() < self.target_frames {
                return None;
            }
            if let Some((&first, _)) = self.frames.iter().next() {
                self.expected_seq = Some(first);
            }
        }
        let expected = self.expected_seq.unwrap_or(0);
        // Ressincronização (correção da Parte 9, fix 2): se o quadro
        // esperado sumiu e só há quadros muito à frente (salto maior
        // que 32, ex.: a volta do Wi-Fi depois de segundos fora), o
        // esperado nunca chega e o `has_later` abaixo nunca é
        // verdadeiro — o buffer trava para sempre, mesmo com pacotes
        // chegando (o mesmo travamento existia no receiver Android).
        // Nesse caso o salto é perda definitiva: pula para o menor
        // seq presente e segue. O teto de 32 quadros continua valendo
        // para buracos pequenos, que viram PLC normalmente.
        if let Some((&first, _)) = self.frames.iter().next() {
            if seq_diff(first, expected) > 32 {
                self.resyncs += 1;
                self.expected_seq = Some(first);
                self.consecutive_plc = 0;
                return self.pop_frame();
            }
        }
        if let Some(frame) = self.frames.remove(&expected) {
            self.expected_seq = Some(expected.wrapping_add(1));
            self.consecutive_plc = 0;
            self.last_frame = frame.clone();
            return Some(JitterFrame {
                seq: expected,
                samples: frame,
                plc: false,
            });
        }
        // Quadro esperado ausente: só declara perda se já há quadros
        // posteriores enfileirados (ou seja, o esperado não vai chegar).
        let has_later = self
            .frames
            .keys()
            .any(|&s| seq_diff(s, expected) > 0 && seq_diff(s, expected) <= 32);
        if !has_later {
            return None;
        }
        self.expected_seq = Some(expected.wrapping_add(1));
        Some(self.plc_frame(expected))
    }
}

/// Transporte UDP com heartbeat e detecção de sessão.
pub struct UdpTransport {
    socket: UdpSocket,
    remote: SocketAddr,
    next_seq: u16,
    /// Seq dos heartbeats (correção da Parte 9, fix 8): antes o
    /// heartbeat usava o mesmo contador dos quadros de áudio — cada
    /// heartbeat de 1 s consumia uma seq de áudio e o receptor do
    /// outro lado via um buraco de 1 quadro por segundo, gerando PLC
    /// periódico (um "blip" regular) e contando perda que não
    /// existia. Áudio e heartbeat agora têm contadores próprios.
    next_hb_seq: u16,
    next_timestamp: u32,
    last_rx: Option<Instant>,
    last_hb_tx: Instant,
    /// Seq do último heartbeat enviado (Parte 9: correlação do eco
    /// de RTT; None antes do primeiro heartbeat).
    last_hb_seq: Option<u16>,
    stats: Arc<UdpStats>,
}

impl UdpTransport {
    /// Abre o socket local e define o par remoto (IP manual).
    pub fn bind(local_port: u16, remote: SocketAddr, stats: Arc<UdpStats>) -> io::Result<Self> {
        let socket = UdpSocket::bind(("0.0.0.0", local_port))?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        Ok(Self {
            socket,
            remote,
            next_seq: 0,
            next_hb_seq: 0,
            next_timestamp: 0,
            last_rx: None,
            last_hb_tx: Instant::now() - HEARTBEAT_INTERVAL,
            last_hb_seq: None,
            stats,
        })
    }

    /// Endereço atual do par remoto (para onde vão áudio/heartbeat).
    pub fn remote(&self) -> SocketAddr {
        self.remote
    }

    /// Atualiza o par remoto (ex.: aprendido do primeiro pacote recebido
    /// do celular, cuja porta de origem pode diferir da configurada).
    pub fn set_remote(&mut self, addr: SocketAddr) {
        self.remote = addr;
    }

    /// Envia um quadro de áudio (5 ms, PCM s16le).
    pub fn send_audio(&mut self, stereo: bool, pcm: &[u8]) -> io::Result<()> {
        let pkt = Packet::audio(self.next_seq, self.next_timestamp, stereo, pcm);
        self.next_seq = self.next_seq.wrapping_add(1);
        // Um quadro de 5 ms a 48 kHz = SAMPLE_RATE / 200 amostras.
        self.next_timestamp = self
            .next_timestamp
            .wrapping_add(SAMPLE_RATE / 200);
        let buf = pkt.encode();
        self.socket.send_to(&buf, self.remote)?;
        self.stats.sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Envia um heartbeat, no máximo 1 por segundo (chame em loop).
    /// Retorna `true` se enviou.
    pub fn send_heartbeat_if_due(&mut self) -> io::Result<bool> {
        if self.last_hb_tx.elapsed() < HEARTBEAT_INTERVAL {
            return Ok(false);
        }
        let pkt = Packet::heartbeat(self.next_hb_seq, self.next_timestamp);
        self.last_hb_seq = Some(self.next_hb_seq);
        self.next_hb_seq = self.next_hb_seq.wrapping_add(1);
        let buf = pkt.encode();
        self.socket.send_to(&buf, self.remote)?;
        self.stats
            .heartbeats_sent
            .fetch_add(1, Ordering::Relaxed);
        self.last_hb_tx = Instant::now();
        Ok(true)
    }

    /// Seq do último heartbeat enviado, se houver (Parte 9: o
    /// RttEstimator usa-a para correlacionar o eco do celular).
    pub fn last_heartbeat_seq(&self) -> Option<u16> {
        self.last_hb_seq
    }

    /// Ajusta o timeout de leitura do socket (padrão: 100 ms no bind).
    /// A Parte 8 usa 5 ms para não travar o loop de envio de áudio.
    pub fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.socket.set_read_timeout(Some(timeout))
    }

    /// Recebe um pacote (bloqueia até o timeout do socket, ~100 ms).
    /// Retorna `Ok(None)` em timeout.
    pub fn recv_packet(&mut self) -> io::Result<Option<(Packet, SocketAddr)>> {
        let mut buf = vec![0u8; HEADER_LEN + FRAME_BYTES_STEREO];
        match self.socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                self.last_rx = Some(Instant::now());
                self.stats.received.fetch_add(1, Ordering::Relaxed);
                match Packet::decode(&buf[..n]) {
                    Ok(pkt) => {
                        if pkt.kind == PKT_HEARTBEAT {
                            self.stats
                                .heartbeats_received
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(Some((pkt, from)))
                    }
                    Err(err) => {
                        log::warn!("Pacote UDP inválido de {}: {}", from, err);
                        Ok(None)
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock
                || err.kind() == io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Estado da sessão com o par.
    pub fn session_state(&self) -> SessionState {
        match self.last_rx {
            None => SessionState::Waiting,
            Some(t) => {
                if t.elapsed() < SESSION_TIMEOUT {
                    SessionState::Alive
                } else {
                    SessionState::Down
                }
            }
        }
    }

    /// Tempo desde o último pacote recebido, se houver.
    pub fn last_rx_ago(&self) -> Option<Duration> {
        self.last_rx.map(|t| t.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_frame(value: i16, channels: usize) -> Vec<u8> {
        i16_to_bytes(&vec![value; FRAME_SAMPLES * channels])
    }

    #[test]
    fn header_roundtrip_audio_mono() {
        let pcm = pcm_frame(1000, 1);
        let pkt = Packet::audio(42, 48000, false, &pcm);
        let encoded = pkt.encode();
        assert_eq!(encoded.len(), HEADER_LEN + FRAME_BYTES_MONO);
        assert_eq!(encoded[0], PROTOCOL_VERSION);
        assert_eq!(encoded[1], PKT_AUDIO);
        let back = Packet::decode(&encoded).expect("decode");
        assert_eq!(back, pkt);
        assert!(!back.is_stereo());
    }

    #[test]
    fn header_roundtrip_audio_stereo() {
        let pcm = pcm_frame(-500, 2);
        let pkt = Packet::audio(65535, 0, true, &pcm);
        let back = Packet::decode(&pkt.encode()).expect("decode");
        assert_eq!(back.seq, 65535);
        assert!(back.is_stereo());
        assert_eq!(back.payload.len(), FRAME_BYTES_STEREO);
    }

    #[test]
    fn header_roundtrip_heartbeat() {
        let pkt = Packet::heartbeat(7, 12345);
        let back = Packet::decode(&pkt.encode()).expect("decode");
        assert_eq!(back.kind, PKT_HEARTBEAT);
        assert!(back.payload.is_empty());
    }

    #[test]
    fn decode_rejects_bad_version_and_short() {
        let mut bad = Packet::audio(1, 0, false, &pcm_frame(0, 1)).encode();
        bad[0] = 99;
        assert!(Packet::decode(&bad).is_err());
        assert!(Packet::decode(&bad[..5]).is_err());
        let mut bad_kind = Packet::audio(1, 0, false, &pcm_frame(0, 1)).encode();
        bad_kind[1] = 9;
        assert!(Packet::decode(&bad_kind).is_err());
        let mut bad_reserved = Packet::audio(1, 0, false, &pcm_frame(0, 1)).encode();
        bad_reserved[9] = 1;
        assert!(Packet::decode(&bad_reserved).is_err());
    }

    #[test]
    fn seq_diff_wraps() {
        assert_eq!(seq_diff(1, 0), 1);
        assert_eq!(seq_diff(0, 65535), 1);
        assert_eq!(seq_diff(65535, 0), -1);
        assert_eq!(seq_diff(5, 5), 0);
    }

    #[test]
    fn jitter_buffer_orders_and_detects_loss() {
        let mut jb = JitterBuffer::new(1);
        let frame = |v: i16| vec![v; FRAME_SAMPLES];
        // Fora de ordem: 2, 0, 1 — o 0 só sai quando o buffer enche.
        assert_eq!(jb.push(2, &frame(2)), PushOutcome::Accepted);
        assert_eq!(jb.push(0, &frame(0)), PushOutcome::Accepted);
        assert_eq!(jb.push(1, &frame(1)), PushOutcome::Accepted);
        // Duplicado.
        assert_eq!(jb.push(1, &frame(1)), PushOutcome::Duplicate);
        for s in 3..9u16 {
            jb.push(s, &frame(s as i16));
        }
        // Pop em ordem 0..8.
        for expected in 0..9u16 {
            let f = jb.pop_frame().expect("quadro");
            assert_eq!(f.seq, expected);
            assert!(!f.plc);
        }
    }

    #[test]
    fn jitter_buffer_drops_late_and_plc_on_gap() {
        let mut jb = JitterBuffer::new(1);
        let frame = |v: i16| vec![v; FRAME_SAMPLES];
        for s in 0..9u16 {
            if s == 4 {
                continue; // simula perda do quadro 4
            }
            jb.push(s, &frame(s as i16));
        }
        let mut seqs = Vec::new();
        let mut plc_seqs = Vec::new();
        while let Some(f) = jb.pop_frame() {
            if f.plc {
                plc_seqs.push(f.seq);
                // PLC repete o último quadro real com fade: não é silêncio.
                assert!(f.samples.iter().any(|&s| s != 0));
            }
            seqs.push(f.seq);
        }
        assert_eq!(seqs, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(plc_seqs, vec![4]);
        // Quadro atrasado depois do consumo é descartado.
        assert_eq!(jb.push(4, &frame(4)), PushOutcome::Late);
    }

    #[test]
    fn jitter_buffer_resyncs_after_large_gap() {
        let mut jb = JitterBuffer::new(1);
        let frame = |v: i16| vec![v; FRAME_SAMPLES];
        // Consome os quadros 0..8 para fixar o esperado em 9.
        for s in 0..9u16 {
            jb.push(s, &frame(s as i16));
        }
        for _ in 0..9 {
            jb.pop_frame().expect("quadro");
        }
        // Salto grande (volta do Wi-Fi depois de segundos fora):
        // o esperado (9) nunca chega; chegam 100..108. Sem a
        // ressincronização, pop_frame retornaria None para sempre.
        for s in 100..109u16 {
            jb.push(s, &frame(s as i16));
        }
        assert_eq!(jb.resyncs(), 0);
        let f = jb.pop_frame().expect("ressincroniza e devolve quadro");
        assert_eq!(f.seq, 100);
        assert!(!f.plc);
        assert_eq!(jb.resyncs(), 1);
        // E segue em ordem a partir daí.
        let f2 = jb.pop_frame().expect("101");
        assert_eq!(f2.seq, 101);
    }

    #[test]
    fn plc_fades_with_consecutive_losses() {
        let mut jb = JitterBuffer::new(1);
        let frame = vec![1000i16; FRAME_SAMPLES];
        jb.push(0, &frame);
        for s in 1..9u16 {
            jb.push(s, &vec![1000i16; FRAME_SAMPLES]);
        }
        // Consome 0, depois força perdas em 1 e 2 removendo-as do mapa
        // indiretamente: esvazia e recria o cenário com buraco duplo.
        let _ = jb.pop_frame();
        let mut jb2 = JitterBuffer::new(1);
        jb2.push(10, &frame);
        for s in 13..19u16 {
            jb2.push(s, &frame);
        }
        // Pop: 10 real, 11 PLC, 12 PLC (fade maior), 13 real.
        let f10 = jb2.pop_frame().expect("10");
        assert!(!f10.plc);
        let f11 = jb2.pop_frame().expect("11 plc");
        assert!(f11.plc);
        let f12 = jb2.pop_frame().expect("12 plc");
        assert!(f12.plc);
        assert!(f12.samples[0].abs() < f11.samples[0].abs());
    }

    /// Em VMs com rede direta bloqueada, o envio UDP falha com
    /// `PermissionDenied` — nesse caso o teste é pulado (a verificação
    /// real acontece no s-mint, onde UDP local funciona).
    fn skip_if_net_blocked<T>(r: io::Result<T>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("SKIP: envio UDP bloqueado nesta VM ({})", e);
                None
            }
            Err(e) => panic!("erro de rede inesperado: {}", e),
        }
    }

    #[test]
    fn set_read_timeout_shortens_recv() {
        let stats = Arc::new(UdpStats::default());
        let mut t = UdpTransport::bind(0, "127.0.0.1:9".parse().expect("addr"), stats)
            .expect("bind");
        t.set_read_timeout(Duration::from_millis(5)).expect("timeout");
        let start = Instant::now();
        let got = t.recv_packet().expect("recv");
        assert!(got.is_none());
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "recv com timeout de 5 ms demorou {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn session_timeout_after_3s_without_packets() {
        let stats = Arc::new(UdpStats::default());
        let mut t = UdpTransport::bind(0, "127.0.0.1:9".parse().expect("addr"), stats)
            .expect("bind");
        assert_eq!(t.session_state(), SessionState::Waiting);
        // Simula último pacote há 4 s: manipula via recv de loopback.
        let other = UdpSocket::bind("127.0.0.1:0").expect("bind2");
        let local = t.socket.local_addr().expect("local addr");
        let pkt = Packet::heartbeat(0, 0).encode();
        let sent = other.send_to(&pkt, local);
        let Some(_) = skip_if_net_blocked(sent) else {
            return;
        };
        let got = t.recv_packet().expect("recv");
        assert!(got.is_some());
        assert_eq!(t.session_state(), SessionState::Alive);
        std::thread::sleep(Duration::from_millis(3100));
        assert_eq!(t.session_state(), SessionState::Down);
    }

    #[test]
    fn heartbeat_interval_is_1s() {
        let stats = Arc::new(UdpStats::default());
        let mut t = UdpTransport::bind(0, "127.0.0.1:9".parse().expect("addr"), stats)
            .expect("bind");
        let Some(sent) = skip_if_net_blocked(t.send_heartbeat_if_due()) else {
            return;
        };
        assert!(sent);
        // Imediato: ainda não deve enviar de novo.
        assert!(!t.send_heartbeat_if_due().expect("hb2"));
    }

    #[test]
    fn heartbeat_seq_is_separate_from_audio_seq() {
        // Correção da Parte 9, fix 8: o heartbeat não pode consumir
        // seq de áudio — cada heartbeat roubava 1 quadro por segundo
        // do receptor (PLC periódico + perda contada à toa). A seq
        // anda antes do envio, então o teste vale mesmo com o UDP
        // bloqueado nesta VM (o send falha, o contador já andou).
        let stats = Arc::new(UdpStats::default());
        let mut t = UdpTransport::bind(0, "127.0.0.1:9".parse().expect("addr"), stats)
            .expect("bind");
        let pcm = pcm_frame(0, 1);
        for _ in 0..3 {
            let _ = t.send_audio(false, &pcm);
        }
        assert_eq!(t.next_seq, 3, "3 quadros de áudio: seqs 0, 1, 2");
        // Primeiro heartbeat: contador próprio, começando em 0 — a
        // seq de áudio não mexe.
        let _ = t.send_heartbeat_if_due();
        assert_eq!(t.last_heartbeat_seq(), Some(0));
        assert_eq!(t.next_seq, 3, "heartbeat não consumiu seq de áudio");
        // Mais áudio segue sem buraco: próxima seq de áudio é 3.
        let _ = t.send_audio(false, &pcm);
        assert_eq!(t.next_seq, 4);
        // Segundo heartbeat (intervalo vencido à força): seq 1 no
        // contador próprio, áudio intacto.
        t.last_hb_tx = Instant::now() - HEARTBEAT_INTERVAL - Duration::from_millis(1);
        let _ = t.send_heartbeat_if_due();
        assert_eq!(t.last_heartbeat_seq(), Some(1));
        assert_eq!(t.next_seq, 4);
    }

    #[test]
    fn transport_loopback_audio_roundtrip() {
        let stats_a = Arc::new(UdpStats::default());
        let stats_b = Arc::new(UdpStats::default());
        let mut a = UdpTransport::bind(0, "127.0.0.1:0".parse().expect("addr"), stats_a)
            .expect("bind a");
        let addr_a = a.socket.local_addr().expect("addr a");
        let mut b = UdpTransport::bind(0, addr_a, stats_b).expect("bind b");
        a.remote = b.socket.local_addr().expect("addr b");
        let pcm = pcm_frame(1234, 1);
        let Some(_) = skip_if_net_blocked(a.send_audio(false, &pcm)) else {
            return;
        };
        let (pkt, _) = b.recv_packet().expect("recv").expect("pacote");
        assert_eq!(pkt.kind, PKT_AUDIO);
        assert_eq!(pkt.payload, pcm);
        assert_eq!(b.stats.received.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn learn_remote_uses_listen_port_source_fully() {
        let current: SocketAddr = "192.168.1.172:4051".parse().expect("addr");
        let from: SocketAddr = "192.168.1.174:4051".parse().expect("addr");
        assert_eq!(learn_remote(current, from, 4051), from);
    }

    #[test]
    fn learn_remote_keeps_port_for_ephemeral_mic_source() {
        // Microfone do celular sai de porta efêmera: o destino do
        // áudio do PC não pode virar essa porta (Parte 8).
        let current: SocketAddr = "192.168.1.174:4051".parse().expect("addr");
        let from: SocketAddr = "192.168.1.174:36668".parse().expect("addr");
        assert_eq!(learn_remote(current, from, 4051), current);
    }

    #[test]
    fn learn_remote_updates_ip_on_wifi_reconnect() {
        // Celular ganhou IP novo por DHCP após a queda do Wi-Fi: o
        // pacote do microfone (porta efêmera) traz o IP novo; a
        // porta de escuta (4051) é mantida.
        let current: SocketAddr = "192.168.1.174:4051".parse().expect("addr");
        let from: SocketAddr = "192.168.1.180:36668".parse().expect("addr");
        let learned = learn_remote(current, from, 4051);
        assert_eq!(learned.ip().to_string(), "192.168.1.180");
        assert_eq!(learned.port(), 4051);
    }

    #[test]
    fn rtt_estimator_matches_echo_by_seq() {
        let mut est = RttEstimator::new();
        let t0 = Instant::now();
        est.note_sent(10, t0);
        est.note_sent(11, t0);
        // Eco com seq desconhecida: sem amostra.
        assert!(est.note_received(99, t0 + Duration::from_millis(5)).is_none());
        // Eco do heartbeat 10, 12 ms depois.
        let rtt = est
            .note_received(10, t0 + Duration::from_millis(12))
            .expect("rtt");
        assert!(rtt >= Duration::from_millis(12));
        assert!(rtt < Duration::from_millis(100));
        assert_eq!(est.samples(), 1);
        assert!(est
            .last_rtt_ms_at(t0 + Duration::from_millis(12))
            .expect("ms")
            >= 12.0);
        // O mesmo eco de novo não conta duas vezes.
        assert!(est.note_received(10, t0 + Duration::from_millis(20)).is_none());
        assert_eq!(est.samples(), 1);
    }

    #[test]
    fn rtt_estimator_drops_stale_pending() {
        let mut est = RttEstimator::new();
        let t0 = Instant::now();
        est.note_sent(5, t0);
        // Eco 3 s depois: o pendente expirou (> 2 s), sem amostra.
        assert!(est
            .note_received(5, t0 + Duration::from_secs(3))
            .is_none());
        assert_eq!(est.samples(), 0);
        assert!(est.last_rtt_ms_at(t0 + Duration::from_secs(3)).is_none());
        assert!(est.avg_rtt_ms().is_none());
    }

    #[test]
    fn rtt_last_sample_expires_without_new_echo() {
        // Correção da Parte 9, fix 6: o RTT não pode ficar
        // congelado no log quando o eco para de chegar — sem eco
        // novo por 3 s, a medição expira.
        let mut est = RttEstimator::new();
        let t0 = Instant::now();
        est.note_sent(7, t0);
        est.note_received(7, t0 + Duration::from_millis(20));
        assert!(est.last_rtt_ms_at(t0 + Duration::from_millis(20)).is_some());
        assert!(est.last_rtt_ms_at(t0 + Duration::from_secs(2)).is_some());
        assert!(est.last_rtt_ms_at(t0 + Duration::from_secs(4)).is_none());
        // Eco novo reativa a medição.
        est.note_sent(8, t0 + Duration::from_secs(4));
        est.note_received(8, t0 + Duration::from_secs(4) + Duration::from_millis(10));
        assert!(est
            .last_rtt_ms_at(t0 + Duration::from_secs(4) + Duration::from_millis(10))
            .is_some());
    }

    /// Correção da Parte 9: o jitter buffer é a fila de adaptação de
    /// taxa do receptor — se o emissor for mais rápido que a
    /// reprodução, os quadros mais antigos são descartados em vez de
    /// enfileirar sem limite (fila que crescia sem parar era o que
    /// fazia o RTT medido subir de 3 ms para 765 ms no s-mint).
    #[test]
    fn jitter_buffer_stays_bounded_when_sender_is_faster() {
        let mut jb = JitterBuffer::new(2);
        let frame = vec![1000i16; FRAME_SAMPLES * 2];
        for s in 0..200u16 {
            jb.push(s, &frame);
        }
        assert!(
            jb.buffered_frames() <= JITTER_MAX_FRAMES * 2,
            "buffer estourou: {} quadros",
            jb.buffered_frames()
        );
        assert!(jb.target_frames() >= JITTER_MIN_FRAMES);
        assert!(jb.target_frames() <= JITTER_MAX_FRAMES);
        // Os quadros mais antigos foram descartados: o primeiro
        // disponível é bem mais recente que o 0.
        let first = jb.pop_frame().expect("quadro");
        assert!(
            first.seq > 100,
            "esperava descarte dos quadros antigos, primeiro seq={}",
            first.seq
        );
    }
}
