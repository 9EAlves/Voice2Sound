# Parte 7 (M1) — Microfone do celular → PC

Alvo de teste: **Samsung Galaxy M23 5G (SM-M236B/DS), Android 14, One UI 6.1**.
PC: Linux Mint 22.3, PipeWire 1.0.5, dispositivos virtuais da Parte 1 já criados.

## O que a Parte 7 faz

- App Android mínimo (`android/`, Kotlin): captura com `AudioRecord`
  (`VOICE_COMMUNICATION`, mono PCM s16le 48 kHz, quadros de 5 ms) e envia
  por UDP com o cabeçalho de 12 bytes da Parte 6. Foreground service
  (tipo `microphone`) para continuar com a tela apagada.
- PC (Rust): modo `--android-mic` recebe os pacotes com `UdpTransport`
  (jitter buffer adaptativo, PLC, heartbeat), converte para f32 com ganho
  e escreve na saída CPAL — que, com o sink padrão do PipeWire em
  `voice2sound-mic-sink`, aparece para Discord/Meet como `Voice2Sound-Mic`.

## 1. Preparar o PC (s-mint)

```bash
cd ~/Voice2Sound
# Dispositivos virtuais (se ainda não estiverem ativos):
pactl list short sinks | grep voice2sound || {
  M1=$(pactl load-module module-null-sink sink_name=voice2sound-mic-sink sink_properties=device.description=Voice2Sound-Mic-Sink)
  M2=$(pactl load-module module-remap-source master=voice2sound-mic-sink.monitor source_name=voice2sound-mic source_properties=device.description=Voice2Sound-Mic)
  printf '%s\n' "$M1" "$M2" > /tmp/voice2sound-m0.ids
}
# Rota do áudio: o CPAL escreve no sink padrão do PipeWire.
pactl set-default-sink voice2sound-mic-sink
# Descobrir o IP do PC na rede local (para digitar no celular):
hostname -I
```

## 2. Rodar o receptor no PC

Terminal 1, no s-mint:

```bash
cd ~/Voice2Sound
cargo run -- --android-mic --listen-port 4052 --remote-ip <IP-DO-CELULAR> --remote-port 4051
```

O `--remote-ip` é o IP do celular (para os heartbeats de volta); o
`--listen-port 4052` é a porta que o app Android usa como destino
(padrão na tela do app). Sem `--duration`, roda até Ctrl+C.

O log mostra a cada 2 s: `tx/rx/perdidos/fora_de_ordem/descartados/plc`,
quadros reproduzidos, jitter, VU do microfone e a sessão
(`Waiting` → `Alive`).

## 3. Compilar e instalar o app no celular

O APK **não** é compilado nesta VM (sem Android SDK aqui). No s-mint,
com o Android Studio instalado (ou `sdkmanager` + JDK 17):

```bash
cd ~/Voice2Sound/android
./gradlew assembleDebug
# O APK sai em app/build/outputs/apk/debug/app-debug.apk
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

Sem o script `gradlew` no repositório (o wrapper `.jar` não está
incluído), gere-o uma vez com `gradle wrapper` ou abra a pasta
`android/` direto no Android Studio e rode Run.

No celular (Galaxy M23 5G, Android 14):
1. Abra o app **Voice2Sound Mic**.
2. Digite o IP do PC (o de `hostname -I`) e a porta `4052`.
3. Toque em **Iniciar** e permita o microfone quando pedir.
4. Fale normalmente. A notificação "Voice2Sound — microfone ativo"
   confirma que o serviço está rodando; ele continua com a tela apagada.

## 4. Testar no Discord (critério da Parte 7)

1. No Discord (PC): Configurações → Voz e Vídeo → Entrada =
   **Voice2Sound-Mic**.
2. Fale no celular por 5 minutos. A voz deve ser inteligível, sem
   cortes.
3. No log do PC, confira: `rx` crescendo, `perdidos=0` (ou poucos),
   `plc` baixo, sessão `Alive`, VU do mic mexendo quando você fala.

## 5. Teste sem o celular (simulado, no s-mint)

O `--udp-test` envia quadros no mesmo formato do app, então ele
simula o celular:

```bash
# Terminal 1: receptor (saída para o null, só para validar o pipeline)
cargo run -- --android-mic --listen-port 4052 --remote-port 4051 --output alsa:null --duration 10
# Terminal 2: emissor simulado
cargo run -- --udp-test --listen-port 4051 --remote-port 4052 --duration 10
```

No receptor, espere `rx` crescendo, `quadros` crescendo e sessão
`Alive`. Nesta VM de build o UDP é bloqueado (`Operation not
permitted`), então esse teste só vale no s-mint.

## 6. Depois do teste

```bash
# Restaura o sink padrão anterior (troque pelo nome do seu sink):
pactl set-default-sink <sink-anterior>
```

## Warnings da Parte 6 (resolvidos aqui)

Os 6 warnings do build dev foram eliminados pelo uso, sem
`#[allow(dead_code)]`:
- `UdpTransport::send_audio` / `send_heartbeat_if_due` agora são usados
  pelo remetente do `--udp-test` e pelo `--android-mic` (isso também
  passa a usar `remote`, `next_seq`, `next_timestamp` e `last_hb_tx`);
- `SAMPLE_RATE` é a taxa do receptor; `FRAME_BYTES_MONO` valida o
  tamanho do pacote recebido;
- `Packet::is_stereo` decide mono/estéreo na chegada;
- `JitterFrame.seq` / `samples` são lidos ao esvaziar o jitter buffer
  para a saída.
- Bônus: falha de envio UDP repetida agora é logada só 1x (antes, o
  remetente do `--udp-test` e o heartbeat do `--android-mic`
  enchiam o log a cada 5 ms / a cada tentativa).
