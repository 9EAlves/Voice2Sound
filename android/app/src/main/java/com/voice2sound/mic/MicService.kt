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
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.AutomaticGainControl
import android.media.audiofx.NoiseSuppressor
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
 * Parte 9, fix 3 (fone Bluetooth): a saída pode ser escolhida na
 * tela do app (automático / Bluetooth / alto-falante / fone com
 * fio), salva em preferências. Bluetooth usa o perfil HFP
 * (TYPE_BLUETOOTH_SCO): som de chamada, mono e banda de voz, mas
 * sem retorno, porque o som não sai pelo alto-falante — o A2DP é
 * som de alta qualidade só para ouvir, sem microfone, e não serve
 * para falar e ouvir ao mesmo tempo. A tela mostra a saída em uso
 * (broadcast ACTION_OUTPUT_CHANGED).
 *
 * O foreground service (tipos microphone + mediaPlayback) e o
 * WakeLock parcial (Parte 9) mantêm captura e reprodução com a
 * tela apagada, dentro das regras de segundo plano do Android.
 * Reconexão (correção da Parte 9, fix 2): UDP não tem conexão —
 * se o Wi-Fi cair, os envios falham e o loop continua; quando a
 * rede volta, os pacotes voltam a fluir sozinhos. Mas o teste
 * mostrou que só o lado PC voltava: no celular, o jitter buffer
 * travava com o salto de seq (ver UdpAudioReceiver) e o serviço,
 * se morto pelo sistema, reiniciava com intent nulo e morria.
 * Por isso o receiver ressincroniza após salto grande, o socket
 * de recepção é recriado se quebrar, a captura recria o
 * AudioRecord e o socket de envio se falharem seguidos, e o
 * host/porta ficam salvos para o serviço retomar sozinho.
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
        // Ganho de software do microfone (correção da Parte 9, fix 2):
        // compensa o abafamento do VOICE_COMMUNICATION. 2x = +6 dB.
        private const val MIC_GAIN = 2.0f
        // A partir deste nível de reprodução o microfone é atenuado
        // (ducking): o som que volta pelo alto-falante perde força
        // no loop e o retorno some, sem cortar a voz próxima quando
        // a reprodução está baixa.
        private const val DUCK_THRESHOLD = 0.08f
        private const val DUCK_MIN = 0.25f
        private const val PREFS_NAME = "voice2sound"
        private const val PREF_HOST = "pc_host"
        private const val PREF_PORT = "pc_port"
        // Saída de áudio (Parte 9, fix 3 — fone Bluetooth): modo
        // escolhido na tela do app, salvo para sobreviver ao
        // restart do serviço. 0 = automático, 1 = Bluetooth,
        // 2 = alto-falante, 3 = fone com fio.
        const val EXTRA_OUTPUT_MODE = "output_mode"
        const val ACTION_OUTPUT_CHANGED = "com.voice2sound.mic.OUTPUT_CHANGED"
        const val EXTRA_OUTPUT_DEVICE = "output_device"
        const val OUTPUT_AUTO = 0
        const val OUTPUT_BLUETOOTH = 1
        const val OUTPUT_SPEAKER = 2
        const val OUTPUT_WIRED = 3
        private const val PREF_OUTPUT_MODE = "output_mode"
        private const val PREF_LAST_OUTPUT = "last_output"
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
    // Modo de saída escolhido pelo usuário (ver routeAudioOutput).
    @Volatile
    private var outputMode = OUTPUT_AUTO
    // Quadros descartados porque o AudioTrack estava cheio (escrita
    // não-bloqueante; adaptação de taxa — ver playbackLoop).
    @Volatile private var playbackDroppedFrames: Long = 0
    // Nível da reprodução (RMS 0..1, suavizado) — a captura usa para
    // o ducking contra o retorno (correção da Parte 9, fix 2).
    @Volatile private var playbackLevel: Float = 0f

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // Correção da Parte 9, fix 2 — retomar após o sistema matar
        // o serviço: com START_STICKY o Android reinicia o serviço
        // com intent nulo e o host/porta se perdiam (o serviço
        // morria em seguida e só voltava com Iniciar manual). Salva
        // os dados e, com intent nulo, retoma os salvos.
        val prefs = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val host = intent?.getStringExtra(EXTRA_HOST)
            ?: prefs.getString(PREF_HOST, null)
            ?: return START_NOT_STICKY
        val port = if (intent != null) intent.getIntExtra(EXTRA_PORT, 4052)
            else prefs.getInt(PREF_PORT, 4052)
        // Modo de saída (Parte 9, fix 3): a tela do app pode mandar
        // só a troca de modo (sem host/porta) com o serviço já
        // rodando; nesse caso só re-roteia, sem reiniciar os loops.
        val mode = if (intent != null && intent.hasExtra(EXTRA_OUTPUT_MODE))
            intent.getIntExtra(EXTRA_OUTPUT_MODE, OUTPUT_AUTO)
        else prefs.getInt(PREF_OUTPUT_MODE, OUTPUT_AUTO)
        outputMode = mode
        prefs.edit().putString(PREF_HOST, host).putInt(PREF_PORT, port)
            .putInt(PREF_OUTPUT_MODE, mode).apply()
        startForeground(NOTIFICATION_ID, buildNotification(host, port))
        if (running) {
            routeAudioOutput()
            return START_STICKY
        }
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
            // Se o SCO Bluetooth foi ativado (ver routeAudioOutput),
            // desliga ao parar para o fone voltar ao normal.
            @Suppress("DEPRECATION")
            runCatching {
                am.stopBluetoothSco()
                am.isBluetoothScoOn = false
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
     * Escolhe o dispositivo de saída (Parte 9, fix 3 — fone
     * Bluetooth).
     *
     * Perfil Bluetooth: microfone + alto-falante ao mesmo tempo
     * forçam o perfil HFP (mãos-livres) — é o perfil de chamada,
     * mono e banda de voz, mas sem retorno, porque o som não sai
     * pelo alto-falante do celular. O A2DP é som de alta qualidade
     * só para ouvir, sem microfone, e não serve aqui: pelo A2DP o
     * fone não devolve microfone, e o microfone do celular
     * continuaria captando o ambiente. Por isso o dispositivo de
     * comunicação escolhido é sempre o TYPE_BLUETOOTH_SCO (HFP),
     * nunca o A2DP — a música vai soar como numa chamada, não
     * como num fone de música. É o preço de falar e ouvir ao
     * mesmo tempo sem eco.
     *
     * Modos (escolha na tela do app, salva em preferências):
     * automático (fone com fio, USB, Bluetooth, alto-falante),
     * Bluetooth (SCO; sem fone conectado, cai para o
     * alto-falante e avisa no log), alto-falante (viva-voz) e
     * fone com fio (com fio ou USB; sem ele, alto-falante).
     * Conectar/desconectar com o app rodando re-roteia sozinho
     * pelo AudioDeviceCallback; se o Bluetooth cair no meio, a
     * saída volta para o alto-falante sem travar.
     */
    private fun routeAudioOutput() {
        val am = audioManager ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val devices = am.availableCommunicationDevices
            val preferred: AudioDeviceInfo? = when (outputMode) {
                OUTPUT_BLUETOOTH -> devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }
                    ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
                OUTPUT_SPEAKER -> devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
                OUTPUT_WIRED -> devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET }
                    ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_USB_HEADSET }
                    ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
                else -> devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET }
                    ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_USB_HEADSET }
                    ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }
                    ?: devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
            }
            if (preferred != null) {
                if (outputMode == OUTPUT_BLUETOOTH && preferred.type != AudioDeviceInfo.TYPE_BLUETOOTH_SCO) {
                    Log.w(TAG, "Modo Bluetooth escolhido mas nenhum fone Bluetooth conectado; usando ${deviceName(preferred)}")
                }
                val ok = am.setCommunicationDevice(preferred)
                Log.i(TAG, "Saída de áudio: ${deviceName(preferred)} (modo=$outputMode, setCommunicationDevice=$ok)")
                if (!ok && preferred.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO) {
                    // Alguns aparelhos só ativam o SCO quando o app
                    // pede explicitamente; o callback de dispositivos
                    // re-roteia quando o SCO aparece.
                    startBluetoothScoFallback(am)
                }
                announceOutput(deviceName(preferred))
            } else {
                Log.w(TAG, "Nenhum dispositivo de comunicação disponível; mantendo a rota atual")
            }
        } else {
            // API < 31: sem setCommunicationDevice; SCO e viva-voz
            // pelos métodos antigos.
            @Suppress("DEPRECATION")
            when (outputMode) {
                OUTPUT_BLUETOOTH -> {
                    am.startBluetoothSco()
                    am.isBluetoothScoOn = true
                    Log.i(TAG, "Saída de áudio: Bluetooth (SCO, API < 31)")
                    announceOutput("Bluetooth (fone)")
                }
                OUTPUT_WIRED -> {
                    am.isSpeakerphoneOn = false
                    Log.i(TAG, "Saída de áudio: fone com fio (API < 31)")
                    announceOutput("fone com fio")
                }
                OUTPUT_SPEAKER -> {
                    am.isSpeakerphoneOn = true
                    Log.i(TAG, "Saída de áudio: alto-falante (API < 31)")
                    announceOutput("alto-falante")
                }
                else -> {
                    am.isSpeakerphoneOn = true
                    Log.i(TAG, "Saída de áudio: alto-falante (API < 31)")
                    announceOutput("alto-falante")
                }
            }
        }
    }

    /**
     * Fallback do SCO Bluetooth: pede o SCO explicitamente quando
     * o setCommunicationDevice devolveu false. O SCO leva até
     * alguns segundos para conectar; o AudioDeviceCallback
     * re-roteia quando ele aparece em availableCommunicationDevices.
     */
    @Suppress("DEPRECATION")
    private fun startBluetoothScoFallback(am: AudioManager) {
        runCatching {
            am.startBluetoothSco()
            am.isBluetoothScoOn = true
            Log.i(TAG, "SCO Bluetooth solicitado (fallback após setCommunicationDevice=false)")
        }
    }

    /** Avisa a tela do app qual saída está em uso (e salva a
     * última, para a tela mostrar ao reabrir). */
    private fun announceOutput(name: String) {
        runCatching {
            getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit().putString(PREF_LAST_OUTPUT, name).apply()
        }
        sendBroadcast(Intent(ACTION_OUTPUT_CHANGED).putExtra(EXTRA_OUTPUT_DEVICE, name))
    }

    private fun deviceName(device: AudioDeviceInfo): String {
        val type = when (device.type) {
            AudioDeviceInfo.TYPE_WIRED_HEADSET -> "fone com fio"
            AudioDeviceInfo.TYPE_USB_HEADSET -> "fone USB"
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "Bluetooth (fone)"
            AudioDeviceInfo.TYPE_BLUETOOTH_A2DP -> "Bluetooth (A2DP)"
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
            // Nível da reprodução para o ducking do microfone
            // (correção da Parte 9, fix 2): RMS do quadro, suavizado.
            var sumSq = 0.0
            for (s in frame) {
                val v = s / 32768.0
                sumSq += v * v
            }
            val rms = kotlin.math.sqrt(sumSq / frame.size.coerceAtLeast(1)).toFloat()
            playbackLevel = playbackLevel * 0.8f + rms * 0.2f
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
            // Correção da Parte 9, fix 2: volume da reprodução em
            // 0.9 — tira um pouco do ganho do loop acústico
            // (alto-falante -> microfone -> PC -> celular) sem o som
            // ficar baixo; o resto do retorno é tratado pelo AEC e
            // pelo ducking do microfone.
            track.setVolume(0.9f)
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

    /**
     * Captura do microfone (Parte 7) com as correções da Parte 9,
     * fix 2.
     *
     * Captação fraca: a fonte VOICE_COMMUNICATION aplica AEC +
     * supressão de ruído + ganho automático da plataforma, e a
     * supressão abafava a voz próxima (no primeiro teste, sem o
     * viva-voz forçado, o microfone pegava tudo até 30 cm). Aqui
     * o cancelador de eco fica ligado (é ele que segura o apito),
     * mas a supressão de ruído e o ganho automático são
     * desligados — e o ganho passa a ser fixo, em software
     * (MIC_GAIN), bem mais previsível. Ressalva honesta: em
     * alguns aparelhos a supressão vive no HAL e não desliga por
     * aqui; nesse caso o ganho de software é o que compensa.
     *
     * Retorno do áudio: além do AEC, o microfone sofre ducking
     * ligado ao nível da reprodução — quando o alto-falante está
     * alto, o ganho do microfone cai (mínimo 0.25x), tirando
     * força do loop acústico; com a reprodução baixa, o ganho
     * volta ao normal e a voz próxima passa inteira.
     *
     * Retomada: o loop externo recria o AudioRecord se ele morrer
     * (ex.: troca de dispositivo, erro do HAL) e recria o socket
     * de envio depois de muitos envios falhados seguidos (ex.:
     * Wi-Fi caiu e o socket ficou preso à interface antiga) — a
     * captura volta sozinha, sem parar e iniciar pelo app.
     */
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
        var sender = UdpMicSender(host, port)
        val pcm = ShortArray(UdpMicSender.FRAME_SAMPLES)
        val bytes = ByteArray(UdpMicSender.FRAME_BYTES_MONO)
        try {
            while (running) {
                val record = AudioRecord(
                    MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                    UdpMicSender.SAMPLE_RATE,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                    minBuf * 2
                )
                if (record.state != AudioRecord.STATE_INITIALIZED) {
                    Log.e(TAG, "AudioRecord não inicializou (permissão de microfone?)")
                    record.release()
                    Thread.sleep(500)
                    continue
                }
                // Efeitos da sessão de captura: AEC ligado, supressão
                // de ruído e ganho automático desligados (ver acima).
                // Cada um pode não existir no aparelho (create nulo).
                val sessionId = record.audioSessionId
                val aec = AcousticEchoCanceler.create(sessionId)
                if (aec != null) {
                    runCatching { aec.enabled = true }
                    Log.i(TAG, "Cancelador de eco: disponível, enabled=${aec.enabled}")
                } else {
                    Log.w(TAG, "Cancelador de eco: não disponível neste aparelho")
                }
                val ns = NoiseSuppressor.create(sessionId)
                if (ns != null) {
                    runCatching { ns.enabled = false }
                    Log.i(TAG, "Supressão de ruído: disponível, desligada (enabled=${ns.enabled})")
                }
                val agc = AutomaticGainControl.create(sessionId)
                if (agc != null) {
                    runCatching { agc.enabled = false }
                    Log.i(TAG, "Ganho automático: disponível, desligado (enabled=${agc.enabled})")
                }
                var lastHeartbeat = System.currentTimeMillis() - 1000
                var sendFailures = 0
                var readErrors = 0
                var recordDead = false
                try {
                    record.startRecording()
                    Log.i(TAG, "Captura iniciada (ganho ${MIC_GAIN}x, ducking ativo)")
                    while (running && !recordDead) {
                        val read = record.read(pcm, 0, pcm.size)
                        if (read <= 0) {
                            if (read < 0) {
                                readErrors++
                                if (readErrors > 100) {
                                    Log.e(TAG, "AudioRecord.read falhando seguido ($read); recriando a captura")
                                    recordDead = true
                                }
                            }
                            continue
                        }
                        readErrors = 0
                        // Ganho de software + ducking contra o retorno.
                        val level = playbackLevel
                        val duck = if (level <= DUCK_THRESHOLD) 1.0f
                            else (DUCK_THRESHOLD / level).coerceIn(DUCK_MIN, 1.0f)
                        val gain = MIC_GAIN * duck
                        // Converte os 240 shorts lidos para bytes s16le.
                        // Se a leitura vier curta, completa com silêncio (não envia quadro parcial).
                        if (read < pcm.size) {
                            for (i in read until pcm.size) pcm[i] = 0
                        }
                        for (i in pcm.indices) {
                            val v = (pcm[i] * gain).toInt()
                                .coerceIn(-32768, 32767)
                            bytes[i * 2] = (v and 0xFF).toByte()
                            bytes[i * 2 + 1] = ((v ushr 8) and 0xFF).toByte()
                        }
                        runCatching { sender.sendAudio(bytes) }
                            .onSuccess { sendFailures = 0 }
                            .onFailure {
                                sendFailures++
                                if (sendFailures > 200) {
                                    Log.w(TAG, "Envios falhando seguido; recriando o socket de envio")
                                    runCatching { sender.close() }
                                    sender = UdpMicSender(host, port)
                                    sendFailures = 0
                                }
                            }
                        val now = System.currentTimeMillis()
                        if (now - lastHeartbeat >= 1000) {
                            runCatching { sender.sendHeartbeat() }
                            lastHeartbeat = now
                        }
                    }
                } catch (e: Exception) {
                    Log.e(TAG, "Erro na captura: ${e.message}", e)
                    recordDead = true
                } finally {
                    runCatching { record.stop() }
                    // Libera os efeitos antes do AudioRecord.
                    runCatching { aec?.release() }
                    runCatching { ns?.release() }
                    runCatching { agc?.release() }
                    record.release()
                }
                if (running && recordDead) {
                    try { Thread.sleep(500) } catch (_: InterruptedException) { return }
                }
            }
        } catch (e: Exception) {
            Log.e(TAG, "Erro na captura: ${e.message}", e)
        } finally {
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
