package com.voice2sound.mic

import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Envio UDP do microfone, no mesmo protocolo da Parte 6 (lado PC).
 *
 * Formato fixo: PCM 48 kHz s16le, quadros de 5 ms (mono, 480 bytes).
 * Cabeçalho de 12 bytes (big-endian onde há multi-byte):
 *   versão(1) · tipo(1) · seq(2) · timestamp em amostras(4) · flags(1) · reservado(3)
 *   + payload PCM s16le.
 * Tipos: 0 = áudio, 1 = heartbeat. Flags: bit 0 = estéreo (0 = mono).
 * Heartbeat a cada 1 s; o PC considera a sessão caída após 3 s sem nada.
 */
class UdpMicSender(private val host: String, private val port: Int) {

    companion object {
        const val PROTOCOL_VERSION: Byte = 1
        const val PKT_AUDIO: Byte = 0
        const val PKT_HEARTBEAT: Byte = 1
        const val HEADER_LEN = 12
        const val SAMPLE_RATE = 48_000
        const val FRAME_SAMPLES = 240 // 5 ms a 48 kHz
        const val FRAME_BYTES_MONO = FRAME_SAMPLES * 2
    }

    private var socket = DatagramSocket()
    private val address: InetAddress = InetAddress.getByName(host)
    private var seq: Int = 0
    // Seq dos heartbeats (correção da Parte 9, fix 8): antes o
    // heartbeat usava o mesmo contador dos quadros de áudio — cada
    // heartbeat de 1 s consumia uma seq de áudio e o PC via um
    // buraco de 1 quadro por segundo, gerando PLC periódico e
    // contando perda que não existia. Contadores próprios agora.
    private var hbSeq: Int = 0
    private var timestamp: Int = 0 // em amostras, com wrap (u32)

    /**
     * Recria o socket de envio (correção da Parte 9, fix 2): depois
     * de uma queda de Wi-Fi, o socket antigo pode ficar preso à
     * interface que caiu e os envios falham para sempre, mesmo com
     * a rede de volta. O MicService recria o sender quando os
     * envios falham seguidos demais.
     */
    @Synchronized
    fun resetSocket() {
        runCatching { socket.close() }
        socket = DatagramSocket()
    }

    private fun encode(kind: Byte, payload: ByteArray): ByteArray {
        val buf = ByteBuffer.allocate(HEADER_LEN + payload.size)
        buf.order(ByteOrder.BIG_ENDIAN)
        buf.put(PROTOCOL_VERSION)
        buf.put(kind)
        buf.putShort((seq and 0xFFFF).toShort())
        buf.putInt(timestamp)
        buf.put(0) // flags: mono
        buf.put(0)
        buf.put(0)
        buf.put(0)
        buf.put(payload)
        return buf.array()
    }

    /** Envia um quadro de áudio mono de 5 ms (480 bytes PCM s16le). */
    fun sendAudio(pcm: ByteArray) {
        require(pcm.size == FRAME_BYTES_MONO) {
            "quadro de áudio deve ter $FRAME_BYTES_MONO bytes, recebido ${pcm.size}"
        }
        val datagram = encode(PKT_AUDIO, pcm)
        socket.send(DatagramPacket(datagram, datagram.size, address, port))
        seq = (seq + 1) and 0xFFFF
        timestamp += FRAME_SAMPLES
    }

    fun sendHeartbeat() {
        val datagram = encodeHeartbeat()
        socket.send(DatagramPacket(datagram, datagram.size, address, port))
        hbSeq = (hbSeq + 1) and 0xFFFF
    }

    /** Heartbeat com o contador próprio (fix 8): não consome seq
     * de áudio, então o PC não vê buraco de 1 quadro por segundo. */
    private fun encodeHeartbeat(): ByteArray {
        val buf = ByteBuffer.allocate(HEADER_LEN)
        buf.order(ByteOrder.BIG_ENDIAN)
        buf.put(PROTOCOL_VERSION)
        buf.put(PKT_HEARTBEAT)
        buf.putShort((hbSeq and 0xFFFF).toShort())
        buf.putInt(timestamp)
        buf.put(0)
        buf.put(0)
        buf.put(0)
        buf.put(0)
        return buf.array()
    }

    fun close() {
        runCatching { socket.close() }
    }
}
