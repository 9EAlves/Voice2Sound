# Parte 8 (M2) — Áudio do PC → celular

Alvo de teste: **Samsung Galaxy M23 5G (SM-M236B/DS), Android 14, One UI 6.1**.
PC: Linux Mint 22.3, PipeWire 1.0.5, dispositivos virtuais da Parte 1 já criados.

## O que a Parte 8 faz

- PC (Rust): modo `--pc-audio` captura o monitor de
  `voice2sound-speaker` com CPAL (48 kHz estéreo) e envia por UDP com
  o cabeçalho de 12 bytes da Parte 6 (quadros de 5 ms, 960 bytes),
  usando `UdpTransport` (heartbeat 1 s, sessão caída após 3 s).
  Sem áudio tocando no PC, envia silêncio — o pipeline continua
  válido e a sessão fica Alive.
- App Android (Kotlin, mesmo app da Parte 7): `UdpAudioReceiver`
  escuta na porta 4051, com jitter buffer (~30 ms) e PLC, e reproduz
  com `AudioTrack` (`PERFORMANCE_MODE_LOW_LATENCY`, uso
  `VOICE_COMMUNICATION`). O serviço agora faz as duas coisas juntas
  (microfone + reprodução); a validação do full-duplex completo é a
  Parte 9.
- Bônus: o `android/app/build.gradle` estava com sintaxe Kotlin num
  arquivo Groovy e quebrava o build — corrigido aqui para Groovy
  (o mesmo fix que o Eduardo aplicou localmente na Parte 7).

## 1. Preparar o PC (s-mint)

```bash
cd ~/Voice2Sound
# Dispositivos virtuais (se ainda não estiverem ativos):
pactl list short sinks | grep voice2sound || {
  M1=$(pactl load-module module-null-sink sink_name=voice2sound-mic-sink sink_properties=device.description=Voice2Sound-Mic-Sink)
  M2=$(pactl load-module module-remap-source master=voice2sound-mic-sink.monitor source_name=voice2sound-mic source_properties=device.description=Voice2Sound-Mic)
  M3=$(pactl load-module module-null-sink sink_name=voice2sound-speaker sink_properties=device.description=Voice2Sound-Speaker)
  printf '%s\n' "$M1" "$M2" "$M3" > /tmp/voice2sound-m0.ids
}
# Toque o áudio no sink virtual: defina-o como saída padrão...
pactl set-default-sink voice2sound-speaker
# ...ou, por app, escolha Voice2Sound-Speaker como saída no app.
# Descobrir os IPs (para digitar no celular e no comando do PC):
hostname -I
```

## 2. Rodar o emissor no PC

Terminal 1, no s-mint:

```bash
cd ~/Voice2Sound
cargo run -- --pc-audio --listen-port 4052 --remote-ip <IP-DO-CELULAR> --remote-port 4051
```

O `--remote-ip` é o IP do celular (para os pacotes de áudio); o
`--listen-port 4052` é onde o PC escuta os heartbeats do celular.
Sem `--duration`, roda até Ctrl+C.

O log mostra a cada 2 s: `tx/rx/perdidos/fora_de_ordem/descartados/plc`,
quadros enviados, VU da captura e a sessão (`Waiting` → `Alive`).

Se o CPAL não listar o monitor por nome, o comando falha com uma
dica. Alternativa: torne o monitor a fonte padrão e use `--input default`:

```bash
pactl set-default-source voice2sound-speaker.monitor
cargo run -- --pc-audio --input default --listen-port 4052 --remote-ip <IP-DO-CELULAR> --remote-port 4051
```

## 3. Compilar e instalar o app no celular

O APK **não** é compilado nesta VM (sem Android SDK aqui). No s-mint,
com `sdkmanager` + JDK 17 (mesmo setup da Parte 7):

```bash
cd ~/Voice2Sound/android
gradle wrapper --gradle-version 8.5   # só na primeira vez, se não houver gradlew
./gradlew assembleDebug
# O APK sai em app/build/outputs/apk/debug/app-debug.apk
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

No celular (Galaxy M23 5G, Android 14):
1. Abra o app **Voice2Sound Mic**.
2. Digite o IP do PC (o de `hostname -I`) e a porta `4052`.
3. Toque em **Iniciar** e permita o microfone quando pedir.
4. Toque música ou vídeo no PC com a saída em Voice2Sound-Speaker.
   O som deve sair no celular. A notificação
   "Voice2Sound — microfone + áudio ativos" confirma que o serviço
   está rodando; ele continua com a tela apagada.

## 4. Testar (critério da Parte 8)

1. Toque música/vídeo no PC por 5 minutos.
2. O áudio deve ser audível no celular, sem cortes.
3. No log do PC, confira: `tx` crescendo, `perdidos=0` (ou poucos),
   sessão `Alive`, VU da captura mexendo quando há som.
4. No `adb logcat`, confira `Voice2SoundAudio`: `rx` crescendo e
   `plc` baixo.

## 5. Teste sem o celular (simulado, no s-mint)

O `--udp-test` envia quadros no mesmo formato e escuta na porta
dada, então ele simula o celular como receptor:

```bash
# Terminal 1: emissor (captura do null, só para validar o pipeline)
cargo run -- --pc-audio --input alsa:null --listen-port 4052 --remote-port 4051 --duration 10
# Terminal 2: receptor simulado (o "celular")
cargo run -- --udp-test --listen-port 4051 --remote-port 4052 --duration 10
```

No emissor, espere `tx` crescendo e sessão `Alive`; no receptor,
`rx` crescendo. Nesta VM de build o UDP é bloqueado
(`Operation not permitted`), então esse teste só vale no s-mint.

## 6. Depois do teste

```bash
# Restaura o sink padrão anterior (troque pelo nome do seu sink):
pactl set-default-sink <sink-anterior>
pactl set-default-source <source-anterior>
```

## Correção (pós-Parte 8): o emissor não enviava

Sintoma no s-mint: `tx` travava em ~100 quadros, `descartados`
subia para centenas de milhares, `buf=99-100%`, e o VU da captura
mexia — o PC ouvia a música, mas não enviava nada. Causa: a
captura empurra 1 amostra por vez no ring buffer, mas o emissor
retirava só 2 amostras por "quadro" enviado e empacotava 480 —
o buffer enchia em ~50 ms e o laço passava a só descartar.
Corrigido: o emissor agora retira quadros inteiros de 5 ms
(480 amostras) e envia até 2 por iteração (~200 quadros/s).
Segundo bug corrigido junto: o PC aprendia o endereço remoto de
qualquer pacote, e o celular manda de duas portas (o microfone
sai de uma porta efêmera, a recepção escuta na 4051) — agora só
pacotes vindos da porta configurada (4051) mudam o destino.
No teste simulado, espere `tx` crescendo (~2000 em 10 s) e
`rx` crescendo no receptor, sem `descartados` explodindo.

## Versão do app

A tela principal do app mostra a versão instalada (ex.:
"Versão 0.8.0"), lida do `versionName` — confira-a depois de
cada atualização para ter certeza de que o APK novo foi instalado.


## Fora do escopo (próximas partes)

- Full-duplex validado junto (Parte 9).
- Descoberta automática de IP/porta (o celular encontrar o PC
  sozinho ao abrir o app) — feature futura pedida pelo Eduardo.
- Controle do microfone (mudo/ganho) — feature futura pedida pelo
  Eduardo.
- Fone Bluetooth no celular — feature futura; hoje o áudio sai no
  alto-falante/fone com fio do celular.
