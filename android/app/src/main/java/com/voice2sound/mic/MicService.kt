package com.voice2sound.mic

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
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
 * Parte 9 — volume baixo corrigido (e revertido na correção da
 * Parte 9): a reprodução usava USAGE_VOICE_COMMUNICATION e o
 * Android roteava o áudio para o alto-falante do ouvido, no volume
 * de ligação. A Parte 9 trocou para USAGE_MEDIA + CONTENT_TYPE_MUSIC
 * (alto-falante, volume de mídia) — o volume ficou bom, mas o teste
 * no s-mint mostrou um apito infinito: fora do caminho de voz, o
 * AEC do hardware não tem a reprodução como referência, e o
 * microfone capta o alto-falante, que volta para o PC, que manda de
 * volta para o celular — realimentação. A correção volta a
 * reprodução para USAGE_VOICE_COMMUNICATION (com o microfone, o
 * AEC cancela o eco) e força o viva-voz pelo AudioManager
 * (setCommunicationDevice para o alto-falante embutido quando não
 * há fone conectado), então o som sai no alto-falante, não mais no
 * ouvido. O volume agora é o do canal de voz, controlado pelas
 * teclas de volume durante a reprodução. Numa ligação telefônica de
 * verdade, o sistema pode atenuar o app.
 *
 * Roteamento de saída (correção da Parte 9): ao iniciar o serviço,
 * o AudioManager escolhe o dispositivo de comunicação explicitamente
 * — fone com fio com microfone, fone USB ou Bluetooth, e só então o
 * alto-falante embutido — em vez de deixar o Android manter a rota
 * do uso anterior (no teste, a saída ficou presa no fone antigo e o
 * Eduardo teve que trocar manualmente). Um AudioDeviceCallback
 * re-roteia quando um dispositivo é conectado ou desconectado. Ao
 * parar, o modo volta a MODE_NORMAL e o dispositivo é liberado.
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
    // Roteamento de saída (correção da Parte 9): AudioManager em
    // modo comunicação + dispositivo explícito (ver routeAudioOutput).
    private var audioManager: AudioManager? = null
    private var deviceCallback: AudioDeviceCallback? = null
    // Quadros descartados porque o AudioTrack estava cheio (escrita
    // não-bloqueante; adaptação de taxa — ver playbackLoop).
    @Volatile private var playbackDroppedFrames: Long = 0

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
        // Roteamento explícito ANTES de criar o AudioTrack: o
        // dispositivo de saída tem que estar certo desde o primeiro
        // quadro, e não preso na rota do uso anterior.
        setupAudioRouting()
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
        teardownAudioRouting()
        runCatching { if (wakeLock?.isHeld == true) wakeLock?.release() }
        wakeLock = null
        super.onDestroy()
    }

    /**
     * Roteamento de saída (correção da Parte 9).
     *
     * O modo de comunicação é necessário para o
     * setCommunicationDevice funcionar e para o AEC do hardware
     * cancelar o eco do alto-falante no microfone. Sem ele, o
     * Android mantinha a rota do uso anterior (fone antigo).
     */
    private fun setupAudioRouting() {
        val am = getSystemService(Context.AUDIO_SERVICE) as AudioManager
        audioManager = am
        am.mode = AudioManager.MODE_IN_COMMUNICATION
        routeAudioOutput()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            val cb = object : AudioDeviceCallback() {
                override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>) {
                    Log.i(TAG, "Dispositivo de áudio conectado; re-roteando a saída")
                    routeAudioOutput()
                }

                override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>) {
                    Log.i(TAG, "Dispositivo de áudio desconectado; re-roteando a saída")
                    routeAudioOutput()
                }
            }
            deviceCallback = cb
            am.registerAudioDeviceCallback(cb, Handler(Looper.getMainLooper()))
        }
    }

    private fun teardownAudioRouting() {
        val am = audioManager ?: return
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                deviceCallback?.let { am.unregisterAudioDeviceCallback(it) }
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                am.clearCommunicationDevice()
            } else {
                @Suppress("DEPRECATION")
                am.isSpeakerphoneOn = false
            }
            am.mode = AudioManager.MODE_NORMAL
        }
        deviceCallback = null
        audioManager = null
    }

    /**
     * Escolhe o dispositivo de saída, nesta ordem: fone com fio com
     * microfone, fone USB, Bluetooth (SCO) e, por último, o
     * alto-falante embutido (viva-voz). Com fone, o microfone do
     * fone capta e o eco acústico é mínimo; no alto-falante, o AEC
     * do caminho de voz cancela o som que volta ao microfone.
     * Fone sem microfone não aparece como dispositivo de comunicação:
     * nesse caso a saída vai para o alto-falante e o microfone do
     * celular continua captando.
     */
    private fun routeAudioOutput() {
        val am = audioManager ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val devices = am.availableCommunicationDevices
            val preferred = devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET }
                ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_USB_HEADSET }
                ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }
                ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
            if (preferred != null) {
                val ok = am.setCommunicationDevice(preferred)
                Log.i(TAG, "Saída de áudio: ${deviceName(preferred)} (setCommunicationDevice=$ok)")
            } else {
                Log.w(TAG, "Nenhum dispositivo de comunicação disponível; mantendo a rota atual")
            }
        } else {
            @Suppress("DEPRECATION")
            am.isSpeakerphoneOn = true
            Log.i(TAG, "Saída de áudio: alto-falante (setSpeakerphoneOn, API < 31)")
        }
    }

    private fun deviceName(device: AudioDeviceInfo): String {
        val type = when (device.type) {
            AudioDeviceInfo.TYPE_WIRED_HEADSET -> "fone com fio"
            AudioDeviceInfo.TYPE_USB_HEADSET -> "fone USB"
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "Bluetooth"
            AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> "alto-falante"
            else -> "tipo ${device.type}"
        }
        return "$type (${device.productName})"
    }

    /**
     * Reprodução do áudio do PC (Parte 8): recebe os quadros UDP
     * estéreo com o UdpAudioReceiver (jitter buffer + PLC) e escreve
     * no AudioTrack em modo de baixa latência.
     *
     * Correção da Parte 9 — escrita NÃO-bloqueante: antes, o
     * `track.write` bloqueante travava a thread de recepção enquanto
     * o buffer do AudioTrack estava cheio. Como o relógio de captura
     * do PC é um pouco mais rápido que o relógio de reprodução do
     * celular, a thread ficava cada vez mais atrás dos pacotes no
     * socket — e o eco do heartbeat, que só sai quando a thread lê
     * o pacote, atrasava junto (o RTT medido no PC subiu de 3 ms
     * para 765 ms em ~3 min, medindo a fila, não a rede). Com a
     * escrita não-bloqueante a thread nunca trava: o quadro que não
     * cabe é descartado (adaptação de taxa — o relógio de reprodução
     * manda, como em VoIP) e o eco do heartbeat sai na hora. O
     * jitter buffer (teto de 12 quadros) e o PLC continuam cobrindo
     * a diferença de relógio; a perda é ~0,1-0,4% dos quadros.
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
                    // Correção da Parte 9: volta para
                    // USAGE_VOICE_COMMUNICATION (antes USAGE_MEDIA).
                    // No modo mídia o AEC do hardware não tinha a
                    // reprodução como referência e o microfone
                    // realimentava o alto-falante (apito infinito).
                    // No caminho de voz o AEC cancela o eco; o
                    // roteamento para o viva-voz é feito pelo
                    // AudioManager (ver routeAudioOutput), então o
                    // som sai no alto-falante, não no ouvido.
                    .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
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
            // Escrita não-bloqueante (correção da Parte 9): nunca
            // trava a thread de recepção; o que não coube é
            // descartado em vez de enfileirar.
            val written = track.write(frame, 0, frame.size, AudioTrack.WRITE_NON_BLOCKING)
            if (written < 0) {
                Log.w(TAG, "AudioTrack.write retornou $written")
                playbackDroppedFrames++
            } else if (written < frame.size) {
                playbackDroppedFrames++
            }
        }.also { audioReceiver = it }
        try {
            track.play()
            receiver.start()
            Log.i(TAG, "Reprodução iniciada (escutando :4051, PC em $host:$pcPort)")
            var lastLog = System.currentTimeMillis()
            while (running) {
                Thread.sleep(200)
                val now = System.currentTimeMillis()
                if (now - lastLog >= 5000) {
                    Log.i(TAG, "reprodução: rx=${receiver.received} plc=${receiver.plcFrames} descartados_atraso=${receiver.lateDrops} descartados_track=$playbackDroppedFrames")
                    lastLog = now
                }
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
