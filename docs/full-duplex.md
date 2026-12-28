# Parte 9 (M3) — Full-duplex e estabilidade

Alvo de teste: **Samsung Galaxy M23 5G (SM-M236B/DS), Android 14, One UI 6.1**.
PC: Linux Mint 22.3, PipeWire 1.0.5, dispositivos virtuais da Parte 1 já criados.
App versão **0.9.0** (a tela principal mostra "Versão 0.9.0").

## O que a Parte 9 faz

- **Um único processo, duas direções.** O modo `--full-duplex` do PC
  junta o `--android-mic` (Parte 7) e o `--pc-audio` (Parte 8) num
  só loop, com um único `UdpTransport`: o microfone do celular vai
  para o `voice2sound-mic-sink` (Discord/Meet) e o áudio do PC vai
  para o celular, ao mesmo tempo. Reutiliza o jitter buffer + PLC
  da Parte 6, o emissor de quadros inteiros da correção da Parte 8
  e o `DriftReader` da Parte 4 (ativo na saída do microfone). Os
  modos `--android-mic` e `--pc-audio` continuam existindo, sem
  mudança de comportamento.
- **Volume baixo corrigido.** A reprodução no celular usava
  `USAGE_VOICE_COMMUNICATION` e o Android roteava o áudio para o
  alto-falante do ouvido, no volume de ligação. Agora usa
  `USAGE_MEDIA` + `CONTENT_TYPE_MUSIC`: sai no alto-falante do
  celular, no volume de mídia. O microfone continua
  `VOICE_COMMUNICATION` (AEC do hardware). Troca conhecida: como a
  reprodução não está mais no caminho de voz, a eficácia do AEC
  pode variar conforme o aparelho — se aparecer eco no Discord, é
  esse o motivo a investigar primeiro. Numa ligação telefônica de
  verdade, a mídia pode ser atenuada pelo sistema.
- **Reconexão automática de Wi-Fi.** A sessão UDP (heartbeat 1 s,
  caída após 3 s) nunca encerra o processo: em `Down` o loop
  continua enviando heartbeats para o último endereço conhecido.
  Quando os pacotes voltam, a sessão volta a `Alive`, o jitter
  buffer do microfone é reiniciado (seq antigas não viram PLC em
  rajada) e o áudio volta sozinho, sem reiniciar o app nem o PC.
  Se o celular ganhar um IP novo por DHCP após a queda, o PC
  reaprende o IP a cada pacote (`learn_remote`, em
  `src/audio/udp.rs`) mantendo a porta de escuta 4051 — o áudio do
  PC passa a ir para o IP novo. (Se o IP do *PC* mudar, o IP
  precisa ser digitado de novo no app; a descoberta automática é
  uma feature futura.)
- **Tela apagada.** O serviço já era foreground
  (`microphone|mediaPlayback`, `START_STICKY`, notificação
  permanente). A Parte 9 soma um WakeLock parcial, adquirido ao
  iniciar o serviço e liberado ao parar, para a CPU não dormir no
  Doze e a captura/reprodução não cortarem com a tela apagada.
- **Drift.** Mic → PC: `DriftReader` na saída CPAL (mesma taxa,
  interpolação fracionária), com `drift_ppm` no log. PC → celular:
  o descarte de backlog do emissor limita o atraso e um
  `DriftController` sobre a ocupação do ring de captura mede o
  drift do envio (`drift pc` no log).
- **Latência e CPU (medição real, no PC).** O celular devolve cada
  heartbeat com a mesma seq (eco); o PC mede o RTT e estima a
  latência de ida como RTT/2 (log `rtt=...ms (ida~...ms)`). A essa
  rede somam-se o jitter buffer (~30 ms) e os buffers CPAL — o
  critério é < 100 ms por direção no Wi-Fi. O CPU do processo é
  medido via `/proc/self/stat` e logado (`cpu=...`).
- **Correção pendente incluída.** O `UdpAudioReceiver.kt:136` que o
  Eduardo tinha corrigido localmente no s-mint com sed (o `and` bit
  a bit entre `Byte` não compila em Kotlin) nunca tinha sido
  commitado — o repositório não compilava o app. A linha agora está
  na forma corrigida no repositório. O `build.gradle` em Groovy já
  estava correto desde a Parte 8; nada mais estava pendente.

## 1. Preparar o PC (s-mint)

```bash
cd ~/Voice2Sound
# Dispositivos virtuais (se ainda não estiverem ativos):
pactl list short sinks | grep voice2sound
# O sink padrão é o do microfone: é para ele que o PC escreve a voz
# do celular (o Discord lê a fonte voice2sound-mic, que é o remap
# desse sink). A música NÃO vai para o sink padrão: escolha
# Voice2Sound-Speaker como saída no próprio app de música
# (pavucontrol ou as configurações do app).
pactl set-default-sink voice2sound-mic-sink
pactl set-default-source voice2sound-speaker.monitor
hostname -I   # IP do PC, para digitar no celular
```

## 2. Rodar o full-duplex no PC

Um único terminal no s-mint:

```bash
cd ~/Voice2Sound
cargo run -- --full-duplex --input default --listen-port 4052 --remote-ip 192.168.1.174 --remote-port 4051
```

Sem `--duration`, roda até Ctrl+C. O log, a cada 2 s, mostra as
duas direções juntas:

```text
Full-duplex mic rx=... quadros=... plc=... VU mic=... dBFS | pc tx=... descartados=... underruns=... VU cap=... dBFS | rtt=...ms (ida~...ms) | cpu=... | drift mic=...+ppm pc=...+ppm | sessão=Alive reconexões=0
```

O que conferir no log: `rtt` baixo e estável (ida < 100 ms),
`cpu` baixo (um dígito), `plc` baixo, `descartados` sem explodir,
`drift` dentro de ±2000 ppm, sessão `Alive`.

## 3. Compilar e instalar o app no celular

No s-mint:

```bash
cd ~/Voice2Sound/android
./gradlew assembleDebug
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

No celular (Galaxy M23 5G, Android 14):
1. Abra o app **Voice2Sound Mic** e confira **"Versão 0.9.0"** na tela.
2. Digite o IP do PC e a porta `4052`.
3. Toque em **Iniciar** e permita o microfone quando pedir.
4. Toque música/vídeo no PC com a saída em Voice2Sound-Speaker:
   o som deve sair no **alto-falante do celular, no volume de
   mídia** (não mais baixinho, como ligação).
5. Fale no microfone do celular: o Discord/Meet no PC deve
   receber a voz como "Voice2Sound-Mic".

## 4. Testar (critérios da Parte 9)

1. **As duas direções juntas, 5 min:** música audível no celular
   e voz do celular no Discord, ao mesmo tempo, sem cortes.
2. **Latência:** no log do PC, `ida~` < 100 ms nas duas direções
   (o RTT mede a rede; o jitter buffer de ~30 ms já está dentro
   do orçamento). Se `rtt` estiver alto, confira o Wi-Fi antes
   de culpar o app.
3. **Reconexão:** com tudo rodando, desligue o Wi-Fi do celular
   por ~10 s e ligue de novo. O log deve mostrar
   `Sessão UDP: Alive -> Down` e depois `Down -> Alive` com
   `reconexões=1`, e o áudio volta sozinho em segundos, sem
   reiniciar o app nem o PC. Repita desligando o Wi-Fi do PC
   (ou o roteador) se quiser testar o outro lado.
4. **Tela apagada:** apague a tela do celular por 5 min com o
   áudio rodando; o som e o microfone não podem cortar. A
   notificação "Voice2Sound — microfone + áudio ativos" continua
   visível.
5. **30 minutos sem degradação:** deixe rodando 30 min com música
   e voz. Ao final, `plc`, `descartados` e `perdidos` não podem
   ter crescido de forma contínua, o `rtt` não pode ter subido
   e o `cpu` não pode ter subido. (Teste longo, só no s-mint.)
6. **Estabilidade dos streams:** desconecte e reconecte o fone/
   dispositivo de áudio do PC no meio do teste; o lado afetado
   reinicia sozinho (log "reiniciada") e o outro lado continua.

## 5. Teste sem o celular (simulado, no s-mint)

O `--udp-test` continua igual (dois processos com as portas
trocadas). O `--full-duplex` precisa dos dispositivos de áudio
do PC, então o simulado válido é o `--pc-audio` + `--udp-test`
da Parte 8. Nesta VM de build o UDP é bloqueado
(`Operation not permitted`), então testes de rede só valem no
s-mint; aqui foram rodados `cargo check --tests` (0 warnings) e
`cargo test` (31 passando, 6 novos: `learn_remote` × 3,
`RttEstimator` × 2, `cpu_usage_percent` × 1).

## Fora do escopo (próximas partes)

- Descoberta automática de IP/porta (o celular encontrar o PC
  sozinho ao abrir o app) — feature futura pedida pelo Eduardo.
- Controle do microfone (mudo/ganho) — feature futura pedida pelo
  Eduardo.
- Fone Bluetooth no celular — feature futura; hoje o áudio sai no
  alto-falante/fone com fio do celular.
- UI do PC (Parte 10) e Windows (Parte 11).
