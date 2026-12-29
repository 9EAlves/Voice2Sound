package com.voice2sound.mic

import android.Manifest
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.View
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.EditText
import android.widget.Spinner
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat

/**
 * Tela mínima da Parte 7: IP/porta do PC, iniciar/parar.
 * Sem UI bonita — só o necessário para testar o M1.
 *
 * Parte 9, fix 3 (fone Bluetooth): escolha da saída de áudio
 * (automático / Bluetooth / alto-falante / fone com fio) e
 * indicação da saída em uso. A escolha é salva em preferências
 * e o serviço a aplica na hora, com o app rodando — a tela manda
 * só o modo novo para o serviço, sem reiniciar captura nem
 * reprodução.
 *
 * Parte 9, fix 4 (Bluetooth só para ouvir — modo extra, para quem
 * não tem microfone no fone): "Bluetooth (música)" usa o A2DP só
 * para ouvir e o microfone do celular para falar; a tela avisa
 * que o celular precisa ficar perto da boca.
 *
 * Parte 9, fix 5 (microfone voltando no áudio do PC): o botão
 * "Ouvir minha voz" liga o monitoramento do microfone — a própria
 * voz é misturada na reprodução do celular, para testar a
 * qualidade dela. Desligado por padrão: sem ele, a voz nunca
 * aparece no áudio do celular.
 */
class MainActivity : AppCompatActivity() {

    companion object {
        private const val REQUEST_RECORD_AUDIO = 1
        private const val REQUEST_BLUETOOTH_CONNECT = 2
        // Nome das preferências compartilhadas com o MicService
        // (tem que ser igual a MicService.PREFS_NAME).
        private const val PREFS_NAME = "voice2sound"
        private const val PREF_OUTPUT_MODE = "output_mode"
        private const val PREF_LAST_OUTPUT = "last_output"
        // Monitoramento do microfone (Parte 9, fix 5): "Ouvir minha
        // voz" — salvo em preferências, como o modo de saída.
        private const val PREF_MONITOR = "monitor_mic"
        // Diagnóstico persistido (fix 10): as chaves têm que ser
        // iguais às do MicService.
        private const val PREF_DIAG_RMS = "diag_rms"
        private const val PREF_DIAG_ROUTE = "diag_route"
        private const val PREF_DIAG_MODE = "diag_mode"
        private const val PREF_DIAG_TS = "diag_ts"
        // Aviso do microfone (fix 11): igual à do MicService.
        private const val PREF_DIAG_WARNING = "diag_aviso"
    }

    private lateinit var hostInput: EditText
    private lateinit var portInput: EditText
    private lateinit var statusText: TextView
    private lateinit var outputText: TextView
    private lateinit var micDiagText: TextView
    private lateinit var outputSpinner: Spinner
    private lateinit var monitorSwitch: Switch
    private var running = false
    // Leitura do diagnóstico salvo (fix 10): a tela não depende
    // só do broadcast chegar — lê as preferências 1x por segundo.
    private val diagHandler = Handler(Looper.getMainLooper())
    private var diagPolling = false
    private val diagPollRunnable = object : Runnable {
        override fun run() {
            if (!diagPolling) return
            showMicDiagFromPrefs()
            diagHandler.postDelayed(this, 1000)
        }
    }

    /** Recebe do serviço a saída em uso e mostra na tela. */
    private val outputReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            val name = intent?.getStringExtra(MicService.EXTRA_OUTPUT_DEVICE) ?: return
            outputText.text = "Saída: $name"
        }
    }

    /** Diagnóstico ao vivo do microfone (Parte 9, fix 8): RMS,
     * rota e modo, 1x por segundo — dá para ver na tela se o
     * microfone está captando, sem logcat. RMS ~0 falando = a
     * captura está morta; RMS alto sem falar = vazamento. O campo
     * "travado" mostra sempre "não" desde o fix 9 (a trava do
     * microfone foi removida). Fix 11: o aviso (ex.: microfone do
     * fone sem som — usando o do celular) aparece junto. */
    private val micDiagReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            intent ?: return
            val rms = intent.getFloatExtra(MicService.EXTRA_DIAG_RMS, 0f)
            val route = intent.getStringExtra(MicService.EXTRA_DIAG_ROUTE) ?: "?"
            val gated = intent.getBooleanExtra(MicService.EXTRA_DIAG_GATED, false)
            val mode = intent.getStringExtra(MicService.EXTRA_DIAG_MODE) ?: "?"
            val warning = intent.getStringExtra(MicService.EXTRA_DIAG_WARNING) ?: ""
            Log.d("Voice2SoundMic", "diag recebido: rms=$rms rota=$route modo=$mode aviso=$warning")
            micDiagText.text = micDiagLine(rms, route, gated, mode, warning)
        }
    }

    /** Linha do diagnóstico do microfone (fix 11): o aviso (ex.:
     * microfone do fone sem som) aparece junto com o RMS. */
    private fun micDiagLine(rms: Float, route: String, gated: Boolean, mode: String, warning: String): String {
        val base = "Mic: RMS %.4f · rota: %s · travado: %s · modo: %s".format(
            rms, route, if (gated) "sim" else "não", mode
        )
        return if (warning.isEmpty()) base else "$base\n$warning"
    }

    /** Mostra o RMS medido no celular (fix 10): lê o último
     * diagnóstico salvo pelo serviço — a tela não depende mais só
     * do broadcast chegar. Sem dado recente, mantém o texto. */
    private fun showMicDiagFromPrefs() {
        val prefs = prefs()
        val ts = prefs.getLong(PREF_DIAG_TS, 0)
        if (ts == 0L || System.currentTimeMillis() - ts > 5000) return
        val rms = prefs.getFloat(PREF_DIAG_RMS, 0f)
        val route = prefs.getString(PREF_DIAG_ROUTE, "?") ?: "?"
        val mode = prefs.getString(PREF_DIAG_MODE, "?") ?: "?"
        val warning = prefs.getString(PREF_DIAG_WARNING, "") ?: ""
        micDiagText.text = micDiagLine(rms, route, false, mode, warning)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        hostInput = findViewById(R.id.input_host)
        portInput = findViewById(R.id.input_port)
        statusText = findViewById(R.id.text_status)
        outputText = findViewById(R.id.text_output)
        micDiagText = findViewById(R.id.text_mic_diag)
        outputSpinner = findViewById(R.id.spinner_output)
        // Versão visível na tela principal (a partir da Parte 8):
        // o usuário confere na hora se o APK instalado é o novo.
        findViewById<TextView>(R.id.text_version).text = "Versão ${appVersionName()}"
        val toggleButton: Button = findViewById(R.id.button_toggle)

        // Padrão: porta de escuta do PC no modo --android-mic (config
        // audio_in_port = 4052). O IP é o do PC na rede local — veja no
        // PC com `hostname -I` ou nas configurações de Wi-Fi.
        portInput.setText("4052")

        // Escolha da saída (Parte 9, fix 3 e fix 4): a ordem das
        // opções tem que ser a mesma das constantes do MicService
        // (OUTPUT_AUTO=0, BLUETOOTH=1, SPEAKER=2, WIRED=3, MUSIC=4).
        val modes = resources.getStringArray(R.array.output_modes)
        outputSpinner.adapter =
            ArrayAdapter(this, android.R.layout.simple_spinner_dropdown_item, modes)
        outputSpinner.setSelection(outputMode())
        outputSpinner.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(
                parent: AdapterView<*>?, view: View?, position: Int, id: Long
            ) {
                // A largada dispara onItemSelected com o modo salvo:
                // sem mudança, não há nada a aplicar.
                if (position == outputMode()) return
                saveOutputMode(position)
                // O modo Bluetooth (fone ou música) precisa da
                // permissão para ver os dispositivos Bluetooth.
                if ((position == MicService.OUTPUT_BLUETOOTH || position == MicService.OUTPUT_MUSIC) && !hasBluetoothPermission()) {
                    requestBluetoothPermission()
                    return
                }
                if (running) sendOutputMode(position)
            }

            override fun onNothingSelected(parent: AdapterView<*>?) {}
        }
        updateOutputText()

        // Monitoramento do microfone (Parte 9, fix 5): "Ouvir minha
        // voz" — desligado por padrão. Com o serviço rodando, a
        // troca vale na hora; parado, vale no próximo Iniciar.
        monitorSwitch = findViewById(R.id.switch_monitor)
        monitorSwitch.isChecked = monitorMic()
        monitorSwitch.setOnCheckedChangeListener { _, checked ->
            saveMonitorMic(checked)
            if (running) sendMonitor(checked)
        }

        toggleButton.setOnClickListener {
            if (running) stopMic() else startMic()
        }
        updateUi()
    }

    override fun onResume() {
        super.onResume()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(
                outputReceiver,
                IntentFilter(MicService.ACTION_OUTPUT_CHANGED),
                Context.RECEIVER_NOT_EXPORTED
            )
            registerReceiver(
                micDiagReceiver,
                IntentFilter(MicService.ACTION_MIC_DIAG),
                Context.RECEIVER_NOT_EXPORTED
            )
        } else {
            registerReceiver(outputReceiver, IntentFilter(MicService.ACTION_OUTPUT_CHANGED))
            registerReceiver(micDiagReceiver, IntentFilter(MicService.ACTION_MIC_DIAG))
        }
        updateOutputText()
        showMicDiagFromPrefs()
        diagPolling = true
        diagHandler.post(diagPollRunnable)
    }

    override fun onPause() {
        super.onPause()
        diagPolling = false
        diagHandler.removeCallbacks(diagPollRunnable)
        runCatching { unregisterReceiver(outputReceiver) }
        runCatching { unregisterReceiver(micDiagReceiver) }
    }

    /** Nome da versão do APK (versionName do build.gradle), para
     * mostrar na tela principal. */
    private fun appVersionName(): String {
        return try {
            @Suppress("DEPRECATION")
            packageManager.getPackageInfo(packageName, 0).versionName ?: "?"
        } catch (_: Exception) {
            "?"
        }
    }

    private fun prefs() = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    private fun outputMode(): Int =
        prefs().getInt(PREF_OUTPUT_MODE, MicService.OUTPUT_AUTO)

    private fun saveOutputMode(mode: Int) {
        prefs().edit().putInt(PREF_OUTPUT_MODE, mode).apply()
    }

    private fun monitorMic(): Boolean =
        prefs().getBoolean(PREF_MONITOR, false)

    private fun saveMonitorMic(enabled: Boolean) {
        prefs().edit().putBoolean(PREF_MONITOR, enabled).apply()
    }

    /** Manda só o monitoramento novo para o serviço, que aplica na
     * hora, sem reiniciar captura nem reprodução. */
    private fun sendMonitor(enabled: Boolean) {
        val intent = Intent(this, MicService::class.java).apply {
            putExtra(MicService.EXTRA_MONITOR, enabled)
        }
        startForegroundService(intent)
    }

    private fun updateOutputText() {
        val last = prefs().getString(PREF_LAST_OUTPUT, null)
        outputText.text = if (last != null) "Saída: $last" else "Saída: —"
    }

    private fun hasBluetoothPermission(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        return ContextCompat.checkSelfPermission(
            this, Manifest.permission.BLUETOOTH_CONNECT
        ) == PackageManager.PERMISSION_GRANTED
    }

    private fun requestBluetoothPermission() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            ActivityCompat.requestPermissions(
                this,
                arrayOf(Manifest.permission.BLUETOOTH_CONNECT),
                REQUEST_BLUETOOTH_CONNECT
            )
        }
    }

    /** Manda só o modo novo para o serviço, que re-roteia sem
     * reiniciar captura nem reprodução. */
    private fun sendOutputMode(mode: Int) {
        val intent = Intent(this, MicService::class.java).apply {
            putExtra(MicService.EXTRA_OUTPUT_MODE, mode)
        }
        startForegroundService(intent)
    }

    private fun startMic() {
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            ActivityCompat.requestPermissions(
                this,
                arrayOf(Manifest.permission.RECORD_AUDIO),
                REQUEST_RECORD_AUDIO
            )
            return
        }
        if ((outputMode() == MicService.OUTPUT_BLUETOOTH || outputMode() == MicService.OUTPUT_MUSIC) && !hasBluetoothPermission()) {
            requestBluetoothPermission()
            return
        }
        val host = hostInput.text.toString().trim()
        val port = portInput.text.toString().trim().toIntOrNull()
        if (host.isEmpty() || port == null || port !in 1..65535) {
            Toast.makeText(this, "Informe o IP do PC e uma porta válida.", Toast.LENGTH_LONG).show()
            return
        }
        val intent = Intent(this, MicService::class.java).apply {
            putExtra(MicService.EXTRA_HOST, host)
            putExtra(MicService.EXTRA_PORT, port)
            putExtra(MicService.EXTRA_OUTPUT_MODE, outputMode())
            putExtra(MicService.EXTRA_MONITOR, monitorMic())
        }
        startForegroundService(intent)
        running = true
        updateUi()
    }

    private fun stopMic() {
        stopService(Intent(this, MicService::class.java))
        running = false
        updateUi()
    }

    private fun updateUi() {
        statusText.text = if (running) {
            "Enviando microfone para ${hostInput.text}:${portInput.text} e recebendo áudio do PC na porta 4051"
        } else {
            "Parado. Informe o IP do PC e toque em Iniciar."
        }
        findViewById<Button>(R.id.button_toggle).text =
            if (running) "Parar" else "Iniciar"
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_RECORD_AUDIO) {
            if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
                startMic()
            } else {
                Toast.makeText(this, "Sem permissão de microfone não dá para testar.", Toast.LENGTH_LONG).show()
            }
        } else if (requestCode == REQUEST_BLUETOOTH_CONNECT) {
            if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
                // Com a permissão, o modo Bluetooth passa a valer:
                // se o serviço já roda, re-roteia na hora; se não,
                // vale no próximo Iniciar.
                if (running) sendOutputMode(outputMode())
            } else {
                Toast.makeText(
                    this,
                    "Sem a permissão de Bluetooth o app usa o alto-falante.",
                    Toast.LENGTH_LONG
                ).show()
            }
        }
    }
}
