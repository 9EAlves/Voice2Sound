package com.voice2sound.mic

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.widget.Button
import android.widget.EditText
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat

/**
 * Tela mínima da Parte 7: IP/porta do PC, iniciar/parar.
 * Sem UI bonita — só o necessário para testar o M1.
 */
class MainActivity : AppCompatActivity() {

    companion object {
        private const val REQUEST_RECORD_AUDIO = 1
    }

    private lateinit var hostInput: EditText
    private lateinit var portInput: EditText
    private lateinit var statusText: TextView
    private var running = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        hostInput = findViewById(R.id.input_host)
        portInput = findViewById(R.id.input_port)
        statusText = findViewById(R.id.text_status)
        // Versão visível na tela principal (a partir da Parte 8):
        // o usuário confere na hora se o APK instalado é o novo.
        findViewById<TextView>(R.id.text_version).text = "Versão ${appVersionName()}"
        val toggleButton: Button = findViewById(R.id.button_toggle)

        // Padrão: porta de escuta do PC no modo --android-mic (config
        // audio_in_port = 4052). O IP é o do PC na rede local — veja no
        // PC com `hostname -I` ou nas configurações de Wi-Fi.
        portInput.setText("4052")

        toggleButton.setOnClickListener {
            if (running) stopMic() else startMic()
        }
        updateUi()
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
        val host = hostInput.text.toString().trim()
        val port = portInput.text.toString().trim().toIntOrNull()
        if (host.isEmpty() || port == null || port !in 1..65535) {
            Toast.makeText(this, "Informe o IP do PC e uma porta válida.", Toast.LENGTH_LONG).show()
            return
        }
        val intent = Intent(this, MicService::class.java).apply {
            putExtra(MicService.EXTRA_HOST, host)
            putExtra(MicService.EXTRA_PORT, port)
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
        if (requestCode == REQUEST_RECORD_AUDIO &&
            grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED
        ) {
            startMic()
        } else if (requestCode == REQUEST_RECORD_AUDIO) {
            Toast.makeText(this, "Sem permissão de microfone não dá para testar.", Toast.LENGTH_LONG).show()
        }
    }
}
