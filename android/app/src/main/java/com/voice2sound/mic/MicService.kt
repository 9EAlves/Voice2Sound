package com.voice2sound.mic

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat

/**
 * Serviço em primeiro plano que captura o microfone e envia por UDP.
 *
 * AudioRecord com fonte VOICE_COMMUNICATION (usa o AEC do hardware),
 * mono PCM s16le 48 kHz, quadros de 5 ms (240 amostras = 480 bytes).
 * O foreground service (tipo microphone) mantém a captura com a tela
 * apagada, dentro das regras de segundo plano do Android.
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
        captureThread = Thread({ captureLoop(host, port) }, "v2s-mic-capture").also { it.start() }
        Log.i(TAG, "Captura iniciada -> $host:$port")
        return START_STICKY
    }

    override fun onDestroy() {
        running = false
        captureThread?.join(1000)
        captureThread = null
        super.onDestroy()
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
            "Microfone Voice2Sound",
            NotificationManager.IMPORTANCE_LOW
        ).apply { description = "Enviando o microfone do celular para o PC" }
        (getSystemService(NOTIFICATION_SERVICE) as NotificationManager)
            .createNotificationChannel(channel)
    }

    private fun buildNotification(host: String, port: Int): Notification {
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Voice2Sound — microfone ativo")
            .setContentText("Enviando para $host:$port")
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setOngoing(true)
            .build()
    }
}
