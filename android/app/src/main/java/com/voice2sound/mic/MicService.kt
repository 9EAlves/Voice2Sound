package com.voice2sound.mic

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat

/**
 * Serviço em primeiro plano que captura o microfone e envia por UDP
 * (Parte 7) e reproduz o áudio do PC recebido por UDP (Parte 8).
 *
 * AudioRecord com fonte VOICE_COMMUNICATION (usa o AEC do hardware),
 * mono PCM s16le 48 kHz, quadros de 5 ms (240 amostras = 480 bytes).
 * AudioTrack com PERFORMANCE_MODE_LOW_LATENCY, estéreo PCM s16le
 * 48 kHz, quadros de 5 ms (480 amostras = 960 bytes).
 *
 * Parte 9 — volume baixo corrigido: a reprodução usava
 * USAGE_VOICE_COMMUNICATION e o Android roteava o áudio para o
 * alto-falante do ouvido, no volume de ligação. Agora usa
 * USAGE_MEDIA + CONTENT_TYPE_MUSIC: sai no alto-falante do celular,
 * no volume de mídia. O microfone continua VOICE_COMMUNICATION
 * (AEC do hardware); os dois modos coexistem — o caminho do mic
 * mantém o cancelamento de eco, e a reprodução deixa de acionar o
 * roteamento de "em ligação". Troca conhecida: como a reprodução
 * não está mais no caminho de voz, a eficácia do AEC pode variar
 * conforme o aparelho; se aparecer eco no Discord, é esse o motivo
 * a investigar primeiro. E, se houver uma ligação telefônica de
 * verdade, a mídia pode ser atenuada pelo sistema.
 *
 * O foreground service (tipos microphone + mediaPlayback) e o
 * WakeLock parcial (Parte 9) mantêm captura e reprodução com a
 * tela apagada, dentro das regras de segundo plano do Android.
 * Reconexão: UDP não tem conexão — se o Wi-Fi cair, os envios
 * falham silenciosamente e o loop continua; quando a rede volta,
 * os pacotes voltam a fluir sozinhos, sem reiniciar o serviço.
 * (Se o IP do PC mudar após a queda, o IP precisa ser digitado
 * de novo no app; a descoberta automática é uma feature futura.)
 */
class MicService : Service() {

    companion object {
        const val TAG = "Voice2SoundMic"
        const val EXTRA_HOST = "pc_host"
        const val EXTRA_PORT = "pc_port"
        private const val CHANNEL_ID = "voice2sound-mic"
        private const val NOTIFICATION_ID = 1
    }

    @Volatile
    private var running = false
    private var captureThread: Thread? = null
    private var playbackThread: Thread? = null
    private var audioReceiver: UdpAudioReceiver? = null
    // WakeLock parcial (Parte 9): mantém a CPU acordada com a tela
    // apagada para captura/reprodução não cortarem no Doze.
    private var wakeLock: PowerManager.WakeLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val host = intent?.getStringExtra(EXTRA_HOST) ?: return START_NOT_STICKY
        val port = intent.getIntExtra(EXTRA_PORT, 4052)
        startForeground(NOTIFICATION_ID, buildNotification(host, port))
        if (running) return START_STICKY
        running = true
        val powerManager = getSystemService(Context.POWER_SERVICE) as PowerManager
        wakeLock = powerManager.newWakeLock(
            PowerManager.PARTIAL_WAKE_LOCK, "Voice2Sound::audio"
        ).apply {
            setReferenceCounted(false)
            acquire()
        }
        captureThread = Thread({ captureLoop(host, port) }, "v2s-mic-capture").also { it.start() }
        // Parte 8: reprodução do áudio do PC (escuta na porta 4051, a
        // audio_out_port do PC; heartbeats voltam para a porta do PC).
        playbackThread = Thread({ playbackLoop(host, port) }, "v2s-pc-playback").also { it.start() }
        Log.i(TAG, "Captura iniciada -> $host:$port")
        return START_STICKY
    }

    override fun onDestroy() {
        running = false
        audioReceiver?.stop()
        captureThread?.join(1000)
        playbackThread?.join(1000)
        captureThread = null
        playbackThread = null
        runCatching { if (wakeLock?.isHeld == true) wakeLock?.release() }
        wakeLock = null
        super.onDestroy()
    }

    /**
     * Reprodução do áudio do PC (Parte 8): recebe os quadros UDP
     * estéreo com o UdpAudioReceiver (jitter buffer + PLC) e escreve
     * no AudioTrack em modo de baixa latência.
     */
    private fun playbackLoop(host: String, pcPort: Int) {
        val minBuf = AudioTrack.getMinBufferSize(
            UdpMicSender.SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuf <= 0) {
            Log.e(TAG, "AudioTrack não suportado neste aparelho (minBuffer=$minBuf)")
            return
        }
        val track = AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    // Parte 9: USAGE_MEDIA (antes VOICE_COMMUNICATION,
                    // que roteava para o ouvido no volume de ligação).
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build()
            )
            .setAudioFormat(
                AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(UdpMicSender.SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                    .build()
            )
            .setTransferMode(AudioTrack.MODE_STREAM)
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .setBufferSizeInBytes(minBuf * 2)
            .build()
        if (track.state != AudioTrack.STATE_INITIALIZED) {
            Log.e(TAG, "AudioTrack não inicializou")
            track.release()
            return
        }
        val receiver = UdpAudioReceiver(4051, host, pcPort) { frame ->
            val written = track.write(frame, 0, frame.size)
            if (written < 0) Log.w(TAG, "AudioTrack.write retornou $written")
        }.also { audioReceiver = it }
        try {
            track.play()
            receiver.start()
            Log.i(TAG, "Reprodução iniciada (escutando :4051, PC em $host:$pcPort)")
            while (running) {
                Thread.sleep(200)
            }
        } catch (e: Exception) {
            Log.e(TAG, "Erro na reprodução: ${e.message}", e)
        } finally {
            receiver.stop()
            runCatching { track.stop() }
            track.release()
            Log.i(TAG, "Reprodução encerrada")
        }
    }

    private fun captureLoop(host: String, port: Int) {
        val minBuf = AudioRecord.getMinBufferSize(
            UdpMicSender.SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuf <= 0) {
            Log.e(TAG, "AudioRecord não suportado neste aparelho (minBuffer=$minBuf)")
            stopSelf()
            return
        }
        val record = AudioRecord(
            MediaRecorder.AudioSource.VOICE_COMMUNICATION,
            UdpMicSender.SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
            minBuf * 2
        )
        if (record.state != AudioRecord.STATE_INITIALIZED) {
            Log.e(TAG, "AudioRecord não inicializou (permissão de microfone?)")
            stopSelf()
            return
        }
        val sender = UdpMicSender(host, port)
        val pcm = ShortArray(UdpMicSender.FRAME_SAMPLES)
        val bytes = ByteArray(UdpMicSender.FRAME_BYTES_MONO)
        var lastHeartbeat = System.currentTimeMillis() - 1000
        try {
            record.startRecording()
            while (running) {
                val read = record.read(pcm, 0, pcm.size)
                if (read <= 0) {
                    if (read < 0) Log.w(TAG, "AudioRecord.read retornou $read")
                    continue
                }
                // Converte os 240 shorts lidos para bytes s16le.
                // Se a leitura vier curta, completa com silêncio (não envia quadro parcial).
                if (read < pcm.size) {
                    for (i in read until pcm.size) pcm[i] = 0
                }
                for (i in pcm.indices) {
                    val v = pcm[i].toInt()
                    bytes[i * 2] = (v and 0xFF).toByte()
                    bytes[i * 2 + 1] = ((v ushr 8) and 0xFF).toByte()
                }
                runCatching { sender.sendAudio(bytes) }
                    .onFailure { Log.w(TAG, "Falha ao enviar áudio: ${it.message}") }
                val now = System.currentTimeMillis()
                if (now - lastHeartbeat >= 1000) {
                    runCatching { sender.sendHeartbeat() }
                    lastHeartbeat = now
                }
            }
        } catch (e: Exception) {
            Log.e(TAG, "Erro na captura: ${e.message}", e)
        } finally {
            runCatching { record.stop() }
            record.release()
            sender.close()
            running = false
            Log.i(TAG, "Captura encerrada")
        }
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Microfone e áudio Voice2Sound",
            NotificationManager.IMPORTANCE_LOW
        ).apply { description = "Enviando o microfone do celular para o PC e recebendo o áudio do PC" }
        (getSystemService(NOTIFICATION_SERVICE) as NotificationManager)
            .createNotificationChannel(channel)
    }

    private fun buildNotification(host: String, port: Int): Notification {
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Voice2Sound — microfone + áudio ativos")
            .setContentText("Mic para $host:$port, áudio do PC na porta 4051")
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setOngoing(true)
            .build()
    }
}
