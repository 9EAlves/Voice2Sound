package com.voice2sound.mic

import android.util.Log
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.TreeMap

/**
 * Recepção UDP do áudio do PC (Parte 8, M2), no mesmo protocolo da
 * Parte 6 (lado PC).
 *
 * Formato fixo: PCM 48 kHz s16le, quadros estéreo de 5 ms
 * (480 amostras = 960 bytes). Cabeçalho de 12 bytes (big-endian onde
 * há multi-byte): versão(1) · tipo(1) · seq(2) · timestamp(4) ·
 * flags(1) · reservado(3) + payload. Tipos: 0 = áudio, 1 = heartbeat.
 * Flags: bit 0 = estéreo.
 *
 * Jitter buffer adaptativo simples (alvo ~30 ms = 6 quadros): ordena
 * por seq, descarta atrasados/duplicados, e em perda gera PLC
 * repetindo o último quadro com fade 0.85. Envia heartbeat de 1 s
 * para o PC, para a sessão do lado PC ficar Alive.
 *
 * Correção da Parte 9: o `onFrame` NÃO pode bloquear (o
 * MicService escreve no AudioTrack em modo não-bloqueante). Antes,
 * a escrita bloqueante travava esta thread de recepção e o eco do
 * heartbeat atrasava junto com a fila — o RTT medido no PC subiu
 * de 3 ms para 765 ms em ~3 min, medindo a fila, não a rede.
 *
 * Correção da Parte 9, fix 11 — vigia do buffer travado: o logcat
 * da 0.9.9 mostrou a reprodução travada por minutos, com a taxa
 * de recepção em ~50 quadros/5 s, todos descartados como
 * atrasados e o PLC congelado. A causa é um beco sem saída do
 * jitter buffer: quando o seq esperado fica à frente do fluxo,
 * todo pacote que chega é descartado como atrasado no pushFrame,
 * antes de entrar no mapa — então o drain nunca vê os pacotes e
 * a ressincronização por salto (> 32) nunca dispara, porque o
 * mapa fica vazio. O vigia conta os descartes seguidos como
 * atrasado e, após 20 (~100 ms de áudio), ressincroniza o
 * esperado para o quadro mais recente e insere ele: o travamento
 * de minutos vira um corte de ~100 ms.
 */
class UdpAudioReceiver(
    private val listenPort: Int,
    private val pcHost: String,
    private val pcPort: Int,
    private val onFrame: (ShortArray) -> Unit
) {

    companion object {
        private const val TAG = "Voice2SoundAudio"
        private const val PROTOCOL_VERSION: Byte = 1
        private const val PKT_AUDIO: Byte = 0
        private const val PKT_HEARTBEAT: Byte = 1
        private const val HEADER_LEN = 12
        private const val SAMPLE_RATE = 48_000
        private const val FRAME_SAMPLES = 240 // 5 ms a 48 kHz
        private const val FRAME_BYTES_STEREO = FRAME_SAMPLES * 2 * 2 // 960
        private const val FLAG_STEREO: Byte = 0x01
        private const val TARGET_FRAMES = 8 // ~40 ms (fix 8: era 6, ~30 ms — no Wi-Fi com jitter o buffer curto vivia em PLC/ressincronização, e a música travava e chiava; 40 ms ainda cabe no orçamento de 100 ms por direção)
        // Descartes seguidos como atrasado até o vigia ressincronizar
        // (fix 11): ~100 ms de áudio.
        private const val LATE_STREAK_LIMIT = 20
    }

    @Volatile
    private var running = false
    private var thread: Thread? = null
    private var socket: DatagramSocket? = null

    // Contadores para log (lidos pela thread de reprodução).
    @Volatile var received: Long = 0
        private set
    @Volatile var plcFrames: Long = 0
        private set
    @Volatile var lateDrops: Long = 0
        private set
    // Ressincronizações do vigia (fix 11): quantas vezes o buffer
    // travado foi destravado para o quadro mais recente.
    @Volatile var watchdogResyncs: Long = 0
        private set

    private val frames = TreeMap<Int, ShortArray>()
    private var expectedSeq: Int? = null
    private var lastFrame = ShortArray(FRAME_SAMPLES * 2)
    private var consecutivePlc = 0
    // Descartes seguidos como atrasado (fix 11): se o seq esperado
    // ficar à frente do fluxo, todo pacote que chega é descartado
    // como atrasado antes de entrar no mapa — e a ressincronização
    // do drain (salto > 32) nunca dispara, porque o mapa fica vazio.
    // Foi assim que a reprodução travou por minutos no teste do
    // s-mint (rx ~50/5 s, todos atrasados, PLC congelado).
    private var lateStreak = 0
    // Seq dos heartbeats periódicos deste receiver (o eco de heartbeat
    // da Parte 9 usa a seq do heartbeat recebido do PC, não esta).
    private var hbSeq = 0

    fun start() {
        if (running) return
        running = true
        // Correção da Parte 9, fix 2 — retentativa do socket: se o
        // receiveLoop morrer (ex.: a interface de rede sumiu com o
        // Wi-Fi e o socket quebrou), recria o socket depois de 500 ms
        // e continua, em vez de deixar a reprodução parada até o
        // usuário reiniciar o app. O stop() continua funcionando
        // porque o loop só repete enquanto `running` for true.
        thread = Thread({
            while (running) {
                try {
                    receiveLoop()
                } catch (e: Exception) {
                    if (running) Log.e(TAG, "Recepção caiu; tentando de novo em 500 ms: ${e.message}", e)
                }
                if (running) {
                    try { Thread.sleep(500) } catch (_: InterruptedException) { return@Thread }
                }
            }
        }, "v2s-audio-recv").also { it.start() }
        Log.i(TAG, "Recepção iniciada na porta $listenPort, heartbeats para $pcHost:$pcPort")
    }

    fun stop() {
        running = false
        runCatching { socket?.close() }
        thread?.join(1000)
        thread = null
    }

    /** Diferença de seq com wrap (u16): positiva = `a` depois de `b`. */
    private fun seqDiff(a: Int, b: Int): Int {
        val d = (a - b + 65536) % 65536
        return if (d > 32768) d - 65536 else d
    }

    private fun receiveLoop() {
        val socket = DatagramSocket(listenPort).also { this.socket = it }
        socket.soTimeout = 100
        val pcAddress = InetAddress.getByName(pcHost)
        val buf = ByteArray(HEADER_LEN + FRAME_BYTES_STEREO)
        var lastHeartbeat = System.currentTimeMillis() - 1000
        var lastLog = System.currentTimeMillis()
        try {
            while (running) {
                val packet = DatagramPacket(buf, buf.size)
                runCatching { socket.receive(packet) }.onFailure {
                    // Timeout (100 ms): só verifica o flag `running` e o heartbeat.
                    if (socket.isClosed) return
                }
                if (packet.length >= HEADER_LEN) {
                    // Eco de heartbeat (Parte 9): o PC mede o RTT da
                    // rede devolvendo o heartbeat com a mesma seq.
                    // Responde na hora, sem esperar o heartbeat de 1 s.
                    if (packet.data[1] == PKT_HEARTBEAT) {
                        val hbSeqEcho = ((packet.data[2].toInt() and 0xFF) shl 8) or
                            (packet.data[3].toInt() and 0xFF)
                        sendHeartbeat(socket, pcAddress, hbSeqEcho)
                    }
                    handlePacket(packet.data, packet.length)?.let { samples ->
                        received++
                        pushFrame(samples.first, samples.second)
                    }
                }
                drain()
                val now = System.currentTimeMillis()
                if (now - lastHeartbeat >= 1000) {
                    sendHeartbeat(socket, pcAddress, hbSeq)
                    hbSeq = (hbSeq + 1) and 0xFFFF
                    lastHeartbeat = now
                }
                if (now - lastLog >= 5000) {
                    Log.i(TAG, "rx=$received plc=$plcFrames descartados_atraso=$lateDrops ressinc=$watchdogResyncs buffer=${frames.size}")
                    lastLog = now
                }
            }
        } catch (e: Exception) {
            if (running) Log.e(TAG, "Erro na recepção: ${e.message}", e)
        } finally {
            runCatching { socket.close() }
            this.socket = null
            Log.i(TAG, "Recepção encerrada (rx=$received plc=$plcFrames)")
        }
    }

    /**
     * Valida o cabeçalho e devolve (seq, amostras) para pacote de áudio,
     * ou null para heartbeat/inválido.
     */
    private fun handlePacket(data: ByteArray, len: Int): Pair<Int, ShortArray>? {
        val bb = ByteBuffer.wrap(data, 0, len).order(ByteOrder.BIG_ENDIAN)
        if (bb.get().toInt() != PROTOCOL_VERSION.toInt()) return null
        val kind = bb.get()
        val seq = bb.short.toInt() and 0xFFFF
        bb.int // timestamp em amostras (não usado na reprodução)
        val flags = bb.get()
        if (kind == PKT_HEARTBEAT) return null
        if (kind != PKT_AUDIO) return null
        // Correção pendente desde a Parte 8 (aplicada localmente no
        // s-mint com sed, nunca commitada): `and` bit a bit entre
        // Byte e Byte não compila em Kotlin — converte para Int.
        if ((flags.toInt() and FLAG_STEREO.toInt()) == 0) {
            Log.w(TAG, "Pacote de áudio mono recebido no modo estéreo; ignorado.")
            return null
        }
        val payloadLen = len - HEADER_LEN
        if (payloadLen != FRAME_BYTES_STEREO) {
            Log.w(TAG, "Pacote de áudio com $payloadLen bytes (esperado $FRAME_BYTES_STEREO); ignorado.")
            return null
        }
        val samples = ShortArray(FRAME_SAMPLES * 2)
        val le = ByteBuffer.wrap(data, HEADER_LEN, payloadLen).order(ByteOrder.LITTLE_ENDIAN)
        le.asShortBuffer().get(samples)
        return seq to samples
    }

    private fun pushFrame(seq: Int, samples: ShortArray) {
        val expected = expectedSeq
        if (expected != null) {
            val diff = seqDiff(seq, expected)
            if (diff < 0) {
                lateDrops++
                // Vigia do buffer travado (fix 11): o seq esperado
                // ficou à frente do fluxo e todo pacote que chega é
                // descartado como atrasado — o drain nunca vê os
                // pacotes (não entram no mapa) e a ressincronização
                // por salto nunca dispara. Após 20 descartes
                // seguidos, ressincroniza para o quadro mais
                // recente: o travamento de minutos vira um corte de
                // ~100 ms. O quadro que chega é o mais novo, então
                // cai na inserção abaixo e retoma a reprodução.
                lateStreak++
                if (lateStreak >= LATE_STREAK_LIMIT) {
                    Log.w(TAG, "Jitter buffer travado (esperado $expected, chegando $seq): ressincronizando para o quadro mais recente")
                    frames.clear()
                    expectedSeq = seq
                    consecutivePlc = 0
                    lateStreak = 0
                    watchdogResyncs++
                } else {
                    return
                }
            }
            if (diff == 0 && frames.containsKey(seq)) return // duplicado
        }
        lateStreak = 0
        if (frames.containsKey(seq)) return // duplicado
        frames[seq] = samples
        while (frames.size > TARGET_FRAMES * 2) {
            frames.pollFirstEntry()
            lateDrops++
        }
    }

    /** Retira quadros em ordem para o AudioTrack (com PLC em perda). */
    private fun drain() {
        while (true) {
            if (frames.isEmpty()) return
            if (expectedSeq == null) {
                if (frames.size < TARGET_FRAMES) return
                expectedSeq = frames.firstKey()
            }
            val expected = expectedSeq ?: return
            // Ressincronização (correção da Parte 9, fix 2) — A CAUSA
            // da reprodução não voltar após a queda do Wi-Fi: se o
            // quadro esperado sumiu e só há quadros muito à frente
            // (salto maior que 32, ex.: 10 s fora = ~2000 quadros),
            // o `hasLater` abaixo nunca é verdadeiro e o drain
            // retorna None para sempre, mesmo com pacotes chegando —
            // a reprodução travava até o usuário reiniciar o app,
            // embora o lado PC já tivesse reconectado (o log do PC
            // mostrava a sessão Alive de novo). O salto é perda
            // definitiva: pula para o menor seq presente e segue.
            // Buracos pequenos (<= 32) continuam virando PLC.
            val first = frames.firstKey()
            if (seqDiff(first, expected) > 32) {
                Log.w(TAG, "Ressincronizando jitter buffer: esperado $expected, próximo $first (salto ${seqDiff(first, expected)})")
                expectedSeq = first
                consecutivePlc = 0
                continue
            }
            val frame = frames.remove(expected)
            if (frame != null) {
                consecutivePlc = 0
                lastFrame = frame.copyOf()
                expectedSeq = (expected + 1) % 65536
                onFrame(frame)
                continue
            }
            // Quadro esperado ausente: só declara perda se há quadros
            // posteriores enfileirados (o esperado não vai chegar).
            val hasLater = frames.keys.any { seqDiff(it, expected) in 1..32 }
            if (!hasLater) return
            consecutivePlc++
            plcFrames++
            val gain = Math.pow(0.85, consecutivePlc.toDouble()).toFloat()
            val plc = ShortArray(lastFrame.size) { i ->
                (lastFrame[i] * gain).toInt().coerceIn(-32768, 32767).toShort()
            }
            expectedSeq = (expected + 1) % 65536
            onFrame(plc)
        }
    }

    private fun sendHeartbeat(socket: DatagramSocket, pcAddress: InetAddress, seq: Int) {
        val buf = ByteBuffer.allocate(HEADER_LEN).order(ByteOrder.BIG_ENDIAN)
        buf.put(PROTOCOL_VERSION)
        buf.put(PKT_HEARTBEAT)
        buf.putShort((seq and 0xFFFF).toShort())
        buf.putInt(0)
        buf.put(0)
        buf.put(0)
        buf.put(0)
        buf.put(0)
        val bytes = buf.array()
        runCatching {
            socket.send(DatagramPacket(bytes, bytes.size, pcAddress, pcPort))
        }.onFailure { Log.w(TAG, "Falha ao enviar heartbeat: ${it.message}") }
    }
}
