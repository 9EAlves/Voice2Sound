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
 * Parte 9, fix 4 (Bluetooth só para ouvir — modo extra, para quem
 * não tem microfone no fone): "Bluetooth (música)" usa o A2DP
 * (estéreo, qualidade de música) só para ouvir, e o microfone do
 * próprio celular para falar. O truque é o canal de captura: a
 * fonte VOICE_COMMUNICATION abre o canal de voz do Bluetooth
 * (SCO) e o Android troca o perfil de música para o de chamada —
 * por isso o som caía para qualidade de ligação. As fontes MIC /
 * CAMCORDER / UNPROCESSED, as mesmas que apps de gravação de
 * vídeo usam, captam o microfone embutido sem acionar o SCO, então
 * o A2DP continua ativo. Neste modo o microfone do fone NUNCA é
 * usado (nunca abre SCO nem HFP), o AudioManager fica em
 * MODE_NORMAL (não MODE_IN_COMMUNICATION) e a reprodução usa
 * USAGE_MEDIA, para cair no A2DP. Sem som no alto-falante não há
 * eco, então o AEC e o ducking do microfone são desligados neste
 * modo. O celular precisa ficar perto da boca. Se nenhum fone
 * A2DP estiver conectado, a saída cai para o alto-falante e a tela
 * mostra isso.
 *
 * Parte 9, fix 5 (microfone voltando no áudio do PC): no PC, o
 * roteamento agora é explícito (ver `src/audio/routing.rs`) — o
 * microfone do celular vai para o voice2sound-mic-sink e nunca
 * para o speaker. Mas o Eduardo quer ouvir a própria voz como
 * OPÇÃO, para testar a qualidade dela: o botão "Ouvir minha voz"
 * na tela do app (e a flag `--monitor-mic` no PC) mistura o
 * microfone na reprodução do celular, de propósito. Desligado por
 * padrão: sem ele, a voz nunca aparece no áudio do celular.
 *
 * Parte 9, fix 7 (música chegando como microfone): duas causas
 * juntas. No PC, os medidores VU do log estavam cruzados — o
 * callback da captura alimentava o "VU mic" com a música do PC
 * (ver `src/main.rs`, medidores próprios por direção) — e a
 * fiação dos buffers estava certa (o microfone toca só o jitter
 * buffer do celular). No celular, a rota PEDIDA nem sempre era
 * a rota REAL: a reprodução podia cair para o alto-falante
 * mesmo com o fone A2DP conectado, e o microfone do celular
 * captava o alto-falante. Agora a rota real é verificada pelo
 * `AudioTrack.routedDevice` a cada 200 ms; no modo de música,
 * se a reprodução estiver de fato no alto-falante, o microfone
 * é travado (envia silêncio) até a rota voltar ao fone, e a
 * tela avisa. A captura no modo de música força o microfone
 * embutido (`setPreferredDevice`) e registra RMS + rota a cada
 * 5 s no log, para provar se o AudioRecord capta de verdade.
 * O monitoramento "Ouvir minha voz" só mistura na reprodução
 * do celular, nunca no envio do microfone (verificado no fix 7).
 *
 * Parte 9, fix 8 (microfone não captava a voz em nenhum modo,
 * e a música chiava/travava): a trava do fix 7 só era avaliada
 * quando a rota mudava, e o valor da rota sobrevivia à
 * recriação do track — a trava podia ficar errada para sempre.
 * Agora ela é avaliada a cada 200 ms, só trava com a rota
 * confirmada fora do fone (2 leituras) E reprodução audível
 * (com a música pausada, a voz passa), e é reavaliada do zero
 * a cada track novo. O nível da reprodução decai quando o som
 * para (antes ficava congelado alto e o ducking ficava errado).
 * O microfone embutido agora é forçado sempre que não há fone
 * em uso (não só no modo de música). A tela mostra o
 * diagnóstico ao vivo do microfone (RMS, rota, trava, modo).
 * Seq separada para heartbeat (PC e celular): o heartbeat não
 * consome mais seq de áudio (1 PLC por segundo some). A
 * reprodução da música foi suavizada: jitter maior no receiver
 * e buffer maior do AudioTrack, com retentativa de escrita
 * parcial.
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
        // Modo extra (Parte 9, fix 4): fone Bluetooth só para ouvir
        // (A2DP, som de música) + microfone do celular. Não usa o
        // microfone do fone nem abre o SCO/HFP.
        const val OUTPUT_MUSIC = 4
        private const val PREF_OUTPUT_MODE = "output_mode"
        private const val PREF_LAST_OUTPUT = "last_output"
        // Monitoramento do microfone (Parte 9, fix 5): "Ouvir minha
        // voz" — mistura a própria voz na reprodução do celular,
        // para testar a qualidade dela. Desligado por padrão: sem
        // ele, a voz nunca volta no áudio do celular.
        const val EXTRA_MONITOR = "monitor_mic"
        private const val PREF_MONITOR = "monitor_mic"
        private const val MONITOR_GAIN = 0.5f
        // Diagnóstico do microfone (Parte 9, fix 8): a tela do app
        // mostra ao vivo se o microfone está captando (RMS), a rota,
        // se está travado e o modo — sem precisar de logcat. O
        // serviço manda 1x por segundo.
        const val ACTION_MIC_DIAG = "com.voice2sound.mic.MIC_DIAG"
        const val EXTRA_DIAG_RMS = "diag_rms"
        const val EXTRA_DIAG_ROUTE = "diag_route"
        const val EXTRA_DIAG_GATED = "diag_gated"
        const val EXTRA_DIAG_MODE = "diag_mode"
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
    // Modo "Bluetooth (música)" (Parte 9, fix 4): captura e
    // reprodução mudam junto com ele, com o app rodando.
    private fun isMusicMode(): Boolean = outputMode == OUTPUT_MUSIC
    // Quadros descartados porque o AudioTrack estava cheio (escrita
    // não-bloqueante; adaptação de taxa — ver playbackLoop).
    @Volatile private var playbackDroppedFrames: Long = 0
    // Nível da reprodução (RMS 0..1, suavizado) — a captura usa para
    // o ducking contra o retorno (correção da Parte 9, fix 2).
    @Volatile private var playbackLevel: Float = 0f
    // Rota REAL de reprodução (Parte 9, fix 7): o que o
    // routeAudioOutput PEDE nem sempre é o que o sistema USA —
    // a rota de mídia pode cair para o alto-falante mesmo com o
    // fone A2DP conectado, e aí o microfone do celular passa a
    // captar o alto-falante (a "música no microfone"). O
    // AudioTrack diz a rota real (routedDevice), verificada a
    // cada 200 ms no loop de reprodução. Nulo = ainda sem rota
    // confirmada (nesse caso o microfone fica ligado).
    @Volatile private var playbackRoutedType: Int? = null
    // Microfone travado no modo de música (fix 7): quando a
    // reprodução está de fato no alto-falante, o microfone do
    // celular só captaria o alto-falante — envia silêncio e
    // avisa na tela, até a rota voltar para o fone.
    @Volatile private var musicMicGated: Boolean = false
    // Trava do microfone, refeita no fix 8: a versão anterior só
    // avaliava a trava quando a rota MUDAVA, e o valor da rota
    // sobrevivia à recriação do track — se o track novo caísse no
    // alto-falante com o valor antigo ainda dizendo "fone" (ou o
    // contrário), a trava ficava errada para sempre. Agora a
    // avaliação é feita a cada verificação (200 ms), com
    // confirmação: quantas leituras seguidas viram a rota fora
    // do fone. Zera quando a rota volta ao fone ou é desconhecida.
    @Volatile private var routeNonHeadsetStreak = 0
    // Pedido de recriação do AudioTrack (fix 7): quando a rota
    // cai para o alto-falante no modo de música, recriar o
    // track uma vez pode resolver a rota para o A2DP.
    @Volatile private var playbackRebuildRequested: Boolean = false
    // Nível da captura (RMS 0..1, suavizado) — diagnóstico
    // (fix 7): prova se o AudioRecord está captando de verdade.
    @Volatile private var captureRms: Float = 0f
    // Monitoramento do microfone (Parte 9, fix 5): "Ouvir minha
    // voz" — ligado na tela do app, desligado por padrão. O último
    // quadro do microfone (mono, 240 amostras, já com ganho) fica
    // aqui para a reprodução misturar na saída do celular.
    @Volatile
    private var monitorMic = false
    @Volatile
    private var lastMicFrame: ShortArray? = null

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
        // Monitoramento do microfone (Parte 9, fix 5): a tela pode
        // mandar só a troca do "Ouvir minha voz" com o serviço já
        // rodando; vale na hora, sem reiniciar os loops.
        val monitor = if (intent != null && intent.hasExtra(EXTRA_MONITOR))
            intent.getBooleanExtra(EXTRA_MONITOR, false)
        else prefs.getBoolean(PREF_MONITOR, false)
        monitorMic = monitor
        prefs.edit().putString(PREF_HOST, host).putInt(PREF_PORT, port)
            .putInt(PREF_OUTPUT_MODE, mode).putBoolean(PREF_MONITOR, monitor).apply()
        startForeground(NOTIFICATION_ID, buildNotification(host, port))
        if (running) {
            routeAudioOutput()
            Log.i(TAG, "Monitoramento do microfone: ${if (monitorMic) "ligado (sua voz volta no áudio do celular)" else "desligado"}")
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
        Log.i(TAG, "Monitoramento do microfone: ${if (monitorMic) "ligado (sua voz volta no áudio do celular)" else "desligado (padrão)"}")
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
        // No modo de música o AudioManager fica em MODE_NORMAL (ver
        // routeAudioOutput): o modo de comunicação é o que amarra a
        // saída ao caminho de voz e ajuda a acionar o SCO.
        if (!isMusicMode()) am.mode = AudioManager.MODE_IN_COMMUNICATION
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
        // Modo "Bluetooth (música)" (Parte 9, fix 4): não usa o
        // caminho de voz — ver routeMusicOutput.
        if (isMusicMode()) {
            routeMusicOutput(am)
            return
        }
        // Voltando do modo de música (ou primeira vez): o caminho
        // de voz precisa do modo de comunicação, que o modo de
        // música tinha deixado em MODE_NORMAL.
        am.mode = AudioManager.MODE_IN_COMMUNICATION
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
     * Saída "Bluetooth (música)" (Parte 9, fix 4 — modo extra).
     *
     * O fone só ouve, em A2DP (estéreo, qualidade de música); o
     * microfone é o do celular (fonte MIC, ver captureLoop) e o
     * do fone nunca é usado. Para o A2DP não cair para o HFP, nada
     * aqui pode pedir o caminho de voz: o AudioManager fica em
     * MODE_NORMAL, nenhum dispositivo de comunicação é escolhido
     * e o SCO é desligado se estava ligado. A reprodução usa
     * USAGE_MEDIA (ver playbackLoop), que é o caminho de mídia e
     * cai no A2DP sozinho quando o fone está conectado. Sem fone
     * A2DP conectado, o som vai para o alto-falante e a tela mostra
     * isso — o modo continua valendo e o fone assume sozinho quando
     * conectar (o AudioDeviceCallback re-roteia).
     *
     * Ressalva honesta: nada aqui garante que o A2DP fique ativo —
     * é o sistema que decide a rota de mídia. O que este modo
     * garante é não pedir o SCO: sem SCO, não há motivo para o
     * sistema trocar para o HFP. Se em algum aparelho o A2DP cair
     * mesmo assim, o log mostra "A2DP: não" e o som fica no
     * alto-falante; o teste no s-mint é o que confirma.
     */
    private fun routeMusicOutput(am: AudioManager) {
        runCatching {
            am.mode = AudioManager.MODE_NORMAL
            @Suppress("DEPRECATION")
            runCatching {
                am.stopBluetoothSco()
                am.isBluetoothScoOn = false
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                runCatching { am.clearCommunicationDevice() }
            }
        }
        val a2dpConnected = runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                am.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
                    .any { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP }
            } else {
                @Suppress("DEPRECATION")
                am.isBluetoothA2dpOn
            }
        }.getOrDefault(false)
        if (a2dpConnected) {
            Log.i(TAG, "Saída de áudio: Bluetooth (música, A2DP) — microfone do celular")
            announceOutput("Bluetooth (música)")
        } else {
            Log.w(TAG, "Modo Bluetooth (música) sem fone A2DP conectado (A2DP: não); usando o alto-falante até o fone conectar")
            announceOutput("alto-falante (música: sem fone A2DP)")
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

    /** A rota real de reprodução está num fone (A2DP, SCO, com fio, USB)? */
    private fun isHeadsetRoute(type: Int?): Boolean = type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP
        || type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO
        || type == AudioDeviceInfo.TYPE_WIRED_HEADSET
        || type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES
        || type == AudioDeviceInfo.TYPE_USB_HEADSET

    private fun routeTypeName(type: Int?): String = when (type) {
        null -> "desconhecida"
        AudioDeviceInfo.TYPE_BLUETOOTH_A2DP -> "Bluetooth (A2DP)"
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "Bluetooth (fone)"
        AudioDeviceInfo.TYPE_WIRED_HEADSET -> "fone com fio"
        AudioDeviceInfo.TYPE_WIRED_HEADPHONES -> "fone com fio"
        AudioDeviceInfo.TYPE_USB_HEADSET -> "fone USB"
        AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> "alto-falante"
        AudioDeviceInfo.TYPE_BUILTIN_EARPIECE -> "alto-falante do ouvido"
        else -> "tipo $type"
    }

    /** Nome do modo de saída, para o diagnóstico do microfone. */
    private fun outputModeName(): String = when (outputMode) {
        OUTPUT_AUTO -> "automático"
        OUTPUT_BLUETOOTH -> "Bluetooth (fone)"
        OUTPUT_SPEAKER -> "alto-falante"
        OUTPUT_WIRED -> "fone com fio"
        OUTPUT_MUSIC -> "Bluetooth (música)"
        else -> "modo $outputMode"
    }

    /**
     * Verifica a rota REAL da reprodução (Parte 9, fix 7, refeita
     * no fix 8).
     *
     * O `routeAudioOutput` só diz o que foi PEDIDO; a rota de
     * fato é do sistema, e pode cair para o alto-falante mesmo
     * com o fone A2DP conectado — foi assim que a música passou
     * a chegar como "microfone": o alto-falante tocava a música
     * e o microfone do celular captava o alto-falante. O
     * `AudioTrack.routedDevice` é a verdade, verificada aqui a
     * cada 200 ms. Nos modos de voz a rota real só é registrada
     * (o AEC + ducking tratam o retorno); no modo de música,
     * se a rota real for o alto-falante, o microfone é travado
     * (envia silêncio, a sessão continua Alive) e o track é
     * recriado uma vez para tentar resolver a rota.
     *
     * Fix 8 — por que a trava foi refeita: a versão anterior só
     * avaliava a trava quando a rota MUDAVA, e o valor da rota
     * sobrevivia à recriação do track. Se o track novo caísse no
     * alto-falante com o valor antigo ainda dizendo "fone" (ou o
     * contrário), a trava ficava errada para sempre — microfone
     * mudo sem motivo, ou captando o alto-falante sem travar.
     * Agora a trava é avaliada a cada verificação, não só na
     * mudança, e só trava com a rota CONFIRMADA fora do fone (2
     * leituras seguidas) E reprodução audível: sem som no
     * alto-falante não há o que vazar, então o microfone tem
     * que ficar vivo — com a música pausada, a voz passa. Quando
     * a reprodução some ou a rota volta ao fone, a trava solta.
     */
    private fun checkPlaybackRoute(track: AudioTrack, music: Boolean) {
        val routed = runCatching { track.routedDevice?.type }.getOrNull()
        if (routed != playbackRoutedType) {
            playbackRoutedType = routed
            Log.i(TAG, "Reprodução roteada para: ${routeTypeName(routed)}")
        }
        if (!music) {
            routeNonHeadsetStreak = 0
            setMicGated(false, false)
            return
        }
        // Modo de música: rota confirmada no fone = microfone vivo.
        if (routed != null && isHeadsetRoute(routed)) {
            routeNonHeadsetStreak = 0
            setMicGated(false, true)
            return
        }
        // Rota confirmada fora do fone (alto-falante, ouvido ou
        // outra): conta as leituras seguidas; só trava com
        // confirmação (2x) e reprodução audível.
        if (routed != null && !isHeadsetRoute(routed)) {
            routeNonHeadsetStreak++
            if (routeNonHeadsetStreak >= 2 && playbackLevel > 0.02f) {
                setMicGated(true, true)
            } else if (playbackLevel <= 0.005f) {
                // Sem som no alto-falante não há vazamento: com a
                // música pausada, a voz tem que passar.
                setMicGated(false, true)
            }
            return
        }
        // Rota ainda desconhecida (nulo): não decide nada sozinha.
        // Mas sem reprodução audível não há o que vazar.
        routeNonHeadsetStreak = 0
        if (playbackLevel <= 0.005f) setMicGated(false, true)
    }

    /** Liga/desliga a trava do microfone, com log e aviso na tela
     * só na transição. Ligar pede a recriação do track uma vez,
     * para tentar resolver a rota para o fone. O aviso na tela só
     * sai no modo de música (fora dele, a trava só é desligada
     * em silêncio). */
    private fun setMicGated(on: Boolean, music: Boolean) {
        if (on == musicMicGated) return
        musicMicGated = on
        if (on) {
            Log.w(TAG, "MODO MÚSICA COM A REPRODUÇÃO NO ALTO-FALANTE: o microfone do celular captaria o alto-falante — microfone pausado (enviando silêncio) até a rota voltar para o fone")
            if (music) announceOutput("alto-falante (música: microfone pausado)")
            audioManager?.let { routeMusicOutput(it) }
            playbackRebuildRequested = true
        } else {
            Log.i(TAG, "Microfone retomado (rota no fone ou sem reprodução audível)")
            if (music) announceOutput("Bluetooth (música)")
        }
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
        try {
            while (running) {
                val music = isMusicMode()
                // Fix 8: rota e trava reavaliadas do zero a cada track
                // novo — o valor antigo não pode vazar para o track
                // novo e deixar a trava errada (ver checkPlaybackRoute).
                playbackRoutedType = null
                routeNonHeadsetStreak = 0
                val track = buildPlaybackTrack(minBuf, music)
                if (track == null) {
                    try { Thread.sleep(500) } catch (_: InterruptedException) { return }
                    continue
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
                    // Monitoramento do microfone (Parte 9, fix 5):
                    // "Ouvir minha voz" — mistura o último quadro do
                    // microfone (mono -> estéreo, metade do volume)
                    // no áudio do PC, para testar a qualidade da
                    // voz. Desligado por padrão: sem ele, a voz
                    // nunca volta no áudio do celular.
                    if (monitorMic) {
                        val mic = lastMicFrame
                        if (mic != null) {
                            val n = minOf(frame.size / 2, mic.size)
                            for (i in 0 until n) {
                                val m = (mic[i] * MONITOR_GAIN).toInt()
                                frame[i * 2] = (frame[i * 2] + m)
                                    .coerceIn(-32768, 32767).toShort()
                                frame[i * 2 + 1] = (frame[i * 2 + 1] + m)
                                    .coerceIn(-32768, 32767).toShort()
                            }
                        }
                    }
                    // Escrita não-bloqueante (correção da Parte 9): nunca
                    // trava a thread de recepção; o que não coube é
                    // descartado em vez de enfileirar.
                    // Fix 8: escrita parcial — tenta o resto uma vez,
                    // em vez de descartar o fim do quadro: o corte
                    // virava travamento/chiado na música.
                    var written = track.write(frame, 0, frame.size, AudioTrack.WRITE_NON_BLOCKING)
                    if (written >= 0 && written < frame.size) {
                        val retry = track.write(frame, written, frame.size - written, AudioTrack.WRITE_NON_BLOCKING)
                        if (retry > 0) written += retry
                    }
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
                    Log.i(TAG, "Reprodução iniciada (escutando :4051, PC em $host:$pcPort, modo=${if (music) "música (A2DP)" else "voz"})")
                    var lastLog = System.currentTimeMillis()
                    while (running && isMusicMode() == music && !playbackRebuildRequested) {
                        Thread.sleep(200)
                        // Fix 8: o nível da reprodução só era atualizado
                        // quando chegava quadro — se a música parasse,
                        // o nível ficava congelado alto e o ducking do
                        // microfone (e a trava do modo de música)
                        // ficavam errados para sempre. Decai aqui, a
                        // cada 200 ms: sem som, some em ~2 s.
                        playbackLevel *= 0.85f
                        // Correção da Parte 9, fix 7: verifica a rota
                        // REAL da reprodução (ver checkPlaybackRoute).
                        checkPlaybackRoute(track, music)
                        val now = System.currentTimeMillis()
                        if (now - lastLog >= 5000) {
                            Log.i(TAG, "reprodução: rx=${receiver.received} plc=${receiver.plcFrames} descartados_atraso=${receiver.lateDrops} descartados_track=$playbackDroppedFrames")
                            lastLog = now
                        }
                    }
                    if (running) {
                        if (playbackRebuildRequested) {
                            playbackRebuildRequested = false
                            Log.i(TAG, "Recriando a reprodução para resolver a rota (música no alto-falante)")
                        } else {
                            Log.i(TAG, "Modo de saída mudou; recriando a reprodução")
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
        } catch (e: Exception) {
            Log.e(TAG, "Erro na reprodução: ${e.message}", e)
        }
    }

    /** Cria o AudioTrack de reprodução. No modo de música usa o
     * caminho de mídia (USAGE_MEDIA), que cai no A2DP do fone;
     * nos outros modos usa o caminho de voz (ver playbackLoop).
     * Devolve nulo se o track não inicializar. */
    private fun buildPlaybackTrack(minBuf: Int, music: Boolean): AudioTrack? {
        val track = AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    // Correção da Parte 9: no caminho de voz volta
                    // para USAGE_VOICE_COMMUNICATION (antes
                    // USAGE_MEDIA). No modo mídia o AEC do hardware
                    // não tinha a reprodução como referência e o
                    // microfone realimentava o alto-falante (apito
                    // infinito). No caminho de voz o AEC cancela o
                    // eco; o roteamento para o viva-voz é feito pelo
                    // AudioManager (ver routeAudioOutput), então o
                    // som sai no alto-falante, não no ouvido.
                    // No modo de música (fix 4) é USAGE_MEDIA: é o
                    // caminho de mídia, que cai no A2DP do fone.
                    .setUsage(
                        if (music) AudioAttributes.USAGE_MEDIA
                        else AudioAttributes.USAGE_VOICE_COMMUNICATION
                    )
                    .setContentType(
                        if (music) AudioAttributes.CONTENT_TYPE_MUSIC
                        else AudioAttributes.CONTENT_TYPE_SPEECH
                    )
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
            // Fix 8: buffer maior (era minBuf*2): com o buffer curto
            // do modo de baixa latência, a escrita não-bloqueante
            // vivia parcial e o fim dos quadros era descartado —
            // travamentos e chiados na música.
            .setBufferSizeInBytes(minBuf * 4)
            .build()
        if (track.state != AudioTrack.STATE_INITIALIZED) {
            Log.e(TAG, "AudioTrack não inicializou")
            track.release()
            return null
        }
        return track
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
     *
     * Parte 9, fix 4 (Bluetooth só para ouvir): no modo de música
     * a fonte é MIC (microfone embutido, sem processamento de voz
     * e sem acionar o SCO — o canal que apps de gravação de vídeo
     * usam), com fallback para CAMCORDER; o AEC e o ducking ficam
     * desligados, porque o som vai para o fone e não há eco no
     * microfone. Se o modo mudar com o app rodando, o AudioRecord
     * é recriado com a fonte nova.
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
                val music = isMusicMode()
                val record = createCaptureRecord(minBuf, music)
                if (record == null) {
                    Log.e(TAG, "AudioRecord não inicializou (permissão de microfone?)")
                    try { Thread.sleep(500) } catch (_: InterruptedException) { return }
                    continue
                }
                // Efeitos da sessão de captura (só no caminho de
                // voz): AEC ligado, supressão de ruído e ganho
                // automático desligados (ver acima). Cada um pode
                // não existir no aparelho (create nulo). No modo de
                // música não há efeitos: o som vai para o fone,
                // não para o alto-falante, então não há eco para
                // cancelar.
                var aec: AcousticEchoCanceler? = null
                var ns: NoiseSuppressor? = null
                var agc: AutomaticGainControl? = null
                if (!music) {
                    val sessionId = record.audioSessionId
                    aec = AcousticEchoCanceler.create(sessionId)
                    if (aec != null) {
                        runCatching { aec.enabled = true }
                        Log.i(TAG, "Cancelador de eco: disponível, enabled=${aec.enabled}")
                    } else {
                        Log.w(TAG, "Cancelador de eco: não disponível neste aparelho")
                    }
                    ns = NoiseSuppressor.create(sessionId)
                    if (ns != null) {
                        runCatching { ns.enabled = false }
                        Log.i(TAG, "Supressão de ruído: disponível, desligada (enabled=${ns.enabled})")
                    }
                    agc = AutomaticGainControl.create(sessionId)
                    if (agc != null) {
                        runCatching { agc.enabled = false }
                        Log.i(TAG, "Ganho automático: disponível, desligado (enabled=${agc.enabled})")
                    }
                } else {
                    Log.i(TAG, "Modo de música: sem AEC/supressão/ganho automático (som no fone, sem eco)")
                }
                var lastHeartbeat = System.currentTimeMillis() - 1000
                var lastCaptureLog = System.currentTimeMillis() - 5000
                var lastDiag = System.currentTimeMillis() - 1000
                var sendFailures = 0
                var readErrors = 0
                var recordDead = false
                try {
                    record.startRecording()
                    Log.i(TAG, "Captura iniciada (ganho ${MIC_GAIN}x, ${if (music) "sem ducking (música)" else "ducking ativo"})")
                    while (running && !recordDead && isMusicMode() == music) {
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
                        // Ganho de software + ducking contra o retorno
                        // (só no caminho de voz: no modo de música o
                        // som vai para o fone, sem eco no microfone).
                        val gain = if (music) {
                            MIC_GAIN
                        } else {
                            val level = playbackLevel
                            val duck = if (level <= DUCK_THRESHOLD) 1.0f
                                else (DUCK_THRESHOLD / level).coerceIn(DUCK_MIN, 1.0f)
                            MIC_GAIN * duck
                        }
                        // Converte os 240 shorts lidos para bytes s16le.
                        // Se a leitura vier curta, completa com silêncio (não envia quadro parcial).
                        if (read < pcm.size) {
                            for (i in read until pcm.size) pcm[i] = 0
                        }
                        // Diagnóstico (fix 7): RMS da captura crua —
                        // prova se o AudioRecord está captando de
                        // verdade. Se for ~0 com música pausada e
                        // falando, a captura está morta.
                        var sumSqRaw = 0.0
                        for (s in pcm) {
                            val v = s / 32768.0
                            sumSqRaw += v * v
                        }
                        captureRms = captureRms * 0.9f +
                            kotlin.math.sqrt(sumSqRaw / pcm.size.coerceAtLeast(1)).toFloat() * 0.1f
                        // Trava do microfone no modo de música (fix 7):
                        // reprodução de fato no alto-falante = o
                        // microfone só captaria o alto-falante.
                        // Envia silêncio (a sessão continua Alive).
                        val gated = music && musicMicGated
                        // Guarda o quadro com ganho (mono) para o
                        // monitoramento "Ouvir minha voz" (Parte 9,
                        // fix 5): a reprodução mistura ele na saída.
                        val gained = ShortArray(pcm.size)
                        for (i in pcm.indices) {
                            val v = if (gated) 0 else (pcm[i] * gain).toInt()
                                .coerceIn(-32768, 32767)
                            gained[i] = v.toShort()
                            bytes[i * 2] = (v and 0xFF).toByte()
                            bytes[i * 2 + 1] = ((v ushr 8) and 0xFF).toByte()
                        }
                        lastMicFrame = gained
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
                        // Diagnóstico ao vivo do microfone (fix 8):
                        // a tela do app mostra RMS, rota, trava e
                        // modo 1x por segundo — dá para ver na hora
                        // se o microfone está captando, sem logcat.
                        if (now - lastDiag >= 1000) {
                            val routedCap = runCatching { record.routedDevice?.type }.getOrNull()
                            sendBroadcast(Intent(ACTION_MIC_DIAG)
                                .putExtra(EXTRA_DIAG_RMS, captureRms)
                                .putExtra(EXTRA_DIAG_ROUTE, routeTypeName(routedCap))
                                .putExtra(EXTRA_DIAG_GATED, music && musicMicGated)
                                .putExtra(EXTRA_DIAG_MODE, outputModeName()))
                            lastDiag = now
                        }
                        if (now - lastCaptureLog >= 5000) {
                            val routedCap = runCatching { record.routedDevice?.type }.getOrNull()
                            Log.i(TAG, "captura: rms=${"%.4f".format(captureRms)} rota=${routeTypeName(routedCap)} fonte=${if (music) "música" else "voz"} travada=$gated")
                            lastCaptureLog = now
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
                if (running && !recordDead && isMusicMode() != music) {
                    Log.i(TAG, "Modo de saída mudou; recriando a captura")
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

    /**
     * Cria o AudioRecord de captura. No modo de música usa a fonte
     * MIC (microfone embutido, sem processamento de voz e sem
     * acionar o SCO do Bluetooth — é o canal que apps de gravação
     * de vídeo usam, por isso o A2DP continua ativo); se o MIC não
     * inicializar, tenta CAMCORDER, que também não aciona o SCO.
     * Nos outros modos continua VOICE_COMMUNICATION (com o AEC do
     * hardware). Devolve nulo se nenhuma fonte inicializar.
     *
     * Fix 8 — microfone embutido forçado quando não há fone em uso:
     * no modo de música já era assim; agora vale também para o
     * alto-falante e para o automático sem fone. Sem isso, em
     * alguns aparelhos a fonte VOICE_COMMUNICATION pode cair num
     * microfone que não é o do celular (ou na rota errada) e a voz
     * nunca chega, embora o AudioRecord "funcione" — foi o que o
     * Eduardo viu em todos os modos. Com fone (Bluetooth ou com
     * fio) não força: o microfone é o do fone.
     */
    private fun createCaptureRecord(minBuf: Int, music: Boolean): AudioRecord? {
        val sources = if (music) {
            listOf(
                MediaRecorder.AudioSource.MIC,
                MediaRecorder.AudioSource.CAMCORDER
            )
        } else {
            listOf(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
        }
        // Força o microfone embutido quando o usuário fala no
        // celular: modo de música (sempre), alto-falante, e
        // automático sem nenhum fone conectado.
        val forceBuiltin = music || outputMode == OUTPUT_SPEAKER ||
            (outputMode == OUTPUT_AUTO && !isHeadsetOutputConnected())
        for (source in sources) {
            val record = AudioRecord(
                source,
                UdpMicSender.SAMPLE_RATE,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
                minBuf * 2
            )
            if (record.state == AudioRecord.STATE_INITIALIZED) {
                if (forceBuiltin) {
                    runCatching {
                        val am = getSystemService(Context.AUDIO_SERVICE) as AudioManager
                        val builtin = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                            am.getDevices(AudioManager.GET_DEVICES_INPUTS)
                                .firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_MIC }
                        } else null
                        if (builtin != null) {
                            val ok = record.setPreferredDevice(builtin)
                            Log.i(TAG, "Captura: microfone embutido forçado (setPreferredDevice=$ok)")
                        } else {
                            Log.w(TAG, "Captura: microfone embutido não encontrado na lista de entradas")
                        }
                    }
                }
                Log.i(TAG, "Captura: fonte $source (${if (music) "música, sem SCO" else "voz"})")
                return record
            }
            Log.w(TAG, "Captura: fonte $source não inicializou; tentando a próxima")
            record.release()
        }
        return null
    }

    /** Algum fone está conectado como saída (com fio, USB ou
     * Bluetooth)? Sem AudioManager, responde sim (conservador:
     * não força o microfone embutido sem saber). */
    private fun isHeadsetOutputConnected(): Boolean {
        val am = audioManager ?: return true
        return runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                am.getDevices(AudioManager.GET_DEVICES_OUTPUTS).any {
                    it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET
                        || it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES
                        || it.type == AudioDeviceInfo.TYPE_USB_HEADSET
                        || it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO
                        || it.type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP
                }
            } else false
        }.getOrDefault(false)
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
