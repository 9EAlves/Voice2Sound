# Parte 9 (M3) — Full-duplex e estabilidade

Alvo de teste: **Samsung Galaxy M23 5G (SM-M236B/DS), Android 14, One UI 6.1**.
PC: Linux Mint 22.3, PipeWire 1.0.5, dispositivos virtuais da Parte 1 já criados.
App versão **0.9.10** (a tela principal mostra "Versão 0.9.10").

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
- **Volume baixo corrigido — e o apito (correção pós-teste).** A
  reprodução no celular usava `USAGE_VOICE_COMMUNICATION` e o
  Android roteava o áudio para o alto-falante do ouvido, no volume
  de ligação. A Parte 9 trocou para `USAGE_MEDIA` +
  `CONTENT_TYPE_MUSIC`: o volume ficou bom, mas o teste no s-mint
  mostrou um apito infinito — fora do caminho de voz, o AEC do
  hardware não tem a reprodução como referência, e o microfone
  capta o alto-falante, que volta para o PC, que manda de volta
  para o celular (realimentação). A correção volta a reprodução
  para `USAGE_VOICE_COMMUNICATION` + `CONTENT_TYPE_SPEECH` (o AEC
  cancela o eco) e força o viva-voz pelo AudioManager
  (`setCommunicationDevice` para o alto-falante embutido quando não
  há fone conectado), então o som sai no alto-falante, não mais no
  ouvido. O volume agora é o do canal de voz, controlado pelas
  teclas de volume durante a reprodução.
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
  medido via `/proc/self/stat` e logado (`cpu=...`). Correção
  pós-teste: o RTT só correlaciona ecos vindos da porta de escuta
  do celular (4051) — o microfone também manda heartbeats com seq
  no mesmo espaço, e um heartbeat do microfone não pode virar
  "eco". E o `underruns` do PC só conta fome real (no máximo 1 a
  cada 5 ms de captura vazia): antes, o loop girava mais rápido que
  a cadência de 5 ms e o contador crescia ~1 por quadro enviado.
- **Roteamento de saída no celular (correção pós-teste).** Ao
  iniciar o serviço, o app escolhe o dispositivo de comunicação
  explicitamente (fone com fio com microfone, fone USB, Bluetooth
  e, por último, o alto-falante embutido) e re-roteia quando um
  dispositivo é conectado ou desconectado (`AudioDeviceCallback`).
  Antes, a saída ficava presa no dispositivo do uso anterior e o
  Eduardo teve que trocar manualmente. Ao parar, o modo volta a
  `MODE_NORMAL` e o dispositivo é liberado.
- **Correção pendente incluída.** O `UdpAudioReceiver.kt:136` que o
  Eduardo tinha corrigido localmente no s-mint com sed (o `and` bit
  a bit entre `Byte` não compila em Kotlin) nunca tinha sido
  commitado — o repositório não compilava o app. A linha agora está
  na forma corrigida no repositório. O `build.gradle` em Groovy já
  estava correto desde a Parte 8; nada mais estava pendente.

## Correção pós-teste da Parte 9 (0.9.1): latência crescente, apito e rota presa

Teste no s-mint + Galaxy M23, 2026-12-29, ~3 min de `--full-duplex`:

1. **Latência crescendo sem parar (não passou).** O `rtt` começou
   em 3–20 ms e subiu de forma constante até 765 ms (ida estimada
   de 1,5 ms até 381 ms), contra o critério de < 100 ms por
   direção. Causa: a thread de recepção do celular bloqueava em
   `AudioTrack.write` (modo bloqueante) enquanto o buffer do
   AudioTrack estava cheio. Como o relógio de captura do PC é um
   pouco mais rápido que o relógio de reprodução do celular, a
   thread ficava cada vez mais atrás dos pacotes no socket — e o
   eco do heartbeat, que só sai quando a thread lê o pacote,
   atrasava junto. O RTT media a fila acumulada, não a rede.
   Correção: escrita **não-bloqueante** no AudioTrack
   (`WRITE_NON_BLOCKING`) — o quadro que não cabe é descartado
   (adaptação de taxa; o relógio de reprodução manda) e a thread
   nunca trava, então o eco sai na hora. O jitter buffer (teto de
   12 quadros) e o PLC continuam absorvendo a diferença de
   relógio; a perda esperada é ~0,1–0,4% dos quadros. O log do
   celular (`adb logcat`, tag `Voice2SoundMic`) mostra
   `descartados_track` a cada 5 s. Junto: o PC só correlaciona o
   eco vindo da porta 4051 (ver acima) e o `underruns` só conta
   fome real.
2. **Apito infinito ao conectar.** Com música ou sem música, um
   apito contínuo: o microfone captava o alto-falante (modo mídia,
   alto) e o áudio voltava para o PC e de novo para o celular.
   Causa: fora do caminho de voz, o AEC não tinha a reprodução
   como referência. Correção: reprodução de volta para
   `USAGE_VOICE_COMMUNICATION` + viva-voz forçado pelo
   AudioManager (ver acima). Teste de referência: fone com fio e
   alto-falante — o apito não pode existir em nenhum dos dois.
3. **Saída presa no fone antigo.** Ao ligar o app, a saída não
   trocou de canal e ficou no fone anterior. Causa: sem roteamento
   explícito, o Android mantinha a rota do uso anterior. Correção:
   `setCommunicationDevice` na largada do serviço + callback de
   conexão/desconexão (ver acima). O log do celular mostra a saída
   escolhida ("Saída de áudio: ...").

O que conferir no reteste: `rtt` estável e baixo (ida < 100 ms)
por 5 min, sem subir com o tempo; `underruns` perto de zero;
nenhum apito com fone com fio nem no alto-falante; ao conectar e
desconectar o fone com o app rodando, a saída troca sozinha.

## Correção pós-teste da Parte 9 (0.9.2): captação fraca, retorno e reconexão do app

Reteste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.1: a
latência ficou resolvida — a ida quase sempre entre 1 e 37 ms,
sem subir com o tempo. Faltaram três coisas:

1. **Captação caiu muito.** No primeiro teste o microfone pegava
   tudo até 30 cm; com a 0.9.1, bem menos. Causa: a fonte
   `VOICE_COMMUNICATION` aplica AEC + supressão de ruído + ganho
   automático da plataforma, e a supressão abafava a voz próxima.
   Correção: o cancelador de eco continua ligado (é ele que segura
   o apito), mas a supressão de ruído e o ganho automático são
   desligados na sessão de captura (`NoiseSuppressor` e
   `AutomaticGainControl` com `enabled=false`), e o ganho passa a
   ser fixo em software (2x, +6 dB, com limite para não clipar).
   Ressalva: em alguns aparelhos a supressão vive no HAL e não
   desliga por aqui — nesse caso o ganho de software é o que
   compensa. O microfone tem que voltar a captar voz normal a
   30 cm, sem o apito.
2. **Retorno do áudio que está ouvindo.** O som do alto-falante
   volta pelo microfone e faz o loop PC → celular → microfone →
   PC; o AEC sozinho não cancela tudo com o viva-voz alto.
   Correção: além do AEC, o microfone sofre *ducking* ligado ao
   nível da reprodução — quando o alto-falante está alto, o ganho
   do microfone cai (mínimo 0.25x) e o loop perde força; com a
   reprodução baixa, o ganho volta ao normal. Junto, o volume da
   reprodução foi para 0.9, tirando um pouco do ganho do loop sem
   o som ficar baixo. Se ainda houver retorno audível, abaixe o
   volume do celular: o retorno cresce com o volume do viva-voz.
3. **Reconexão: só o lado PC voltava.** No log do PC a sessão
   caía para `Down` e voltava sozinha (`reconexões=1`), mas o
   Eduardo teve que parar e iniciar o app manualmente. Causa
   principal, no receiver Android: o jitter buffer travava após
   o salto de seq — com 10 s fora, o seq pula ~2000 quadros, o
   quadro esperado nunca chega e o `drain()` retornava vazio
   para sempre, mesmo com pacotes chegando (o mesmo travamento
   existia no `JitterBuffer` do PC, que só se salvava porque o
   full-duplex reinicia o buffer na reconexão). Correção: os dois
   lados ressincronizam após salto maior que 32 quadros (pulam
   para o menor seq presente e seguem; buracos pequenos continuam
   virando PLC). Junto: o socket de recepção é recriado se
   quebrar, a captura recria o `AudioRecord` e o socket de envio
   se falharem seguidos, e o host/porta ficam salvos — se o
   sistema matar o serviço, ele retoma sozinho com os dados
   salvos (antes, o restart vinha com intent nulo e o serviço
   morria). O log do celular (`Voice2SoundAudio`) mostra
   "Ressincronizando jitter buffer" quando isso acontece.

O que conferir no reteste: fale a 30 cm do celular e confira no
Discord se a voz chega clara; com música alta no alto-falante,
não pode haver retorno audível do que está tocando; desligue o
Wi-Fi do celular por ~10 s e ligue de novo — o áudio tem que
voltar sozinho nos dois sentidos, sem tocar no app, e a sessão
tem que voltar a `Alive` com `reconexões=1`.

## Fone Bluetooth no celular (0.9.3)

Motivo: com música tocando no alto-falante, o microfone capta o
som, dá retorno e a voz fica difícil de entender. No fone
Bluetooth o som não sai pelo alto-falante, então o retorno some.

- **Perfil HFP, não A2DP.** Microfone + alto-falante ao mesmo
  tempo forçam o perfil HFP (mãos-livres): som de chamada, mono
  e banda de voz. O A2DP é som de alta qualidade só para ouvir,
  sem microfone — com ele o microfone do celular continuaria
  captando o ambiente. Por isso o app escolhe o dispositivo
  `TYPE_BLUETOOTH_SCO` (HFP) via `setCommunicationDevice`
  (API 31+), com fallback para `startBluetoothSco()` nos
  aparelhos em que o `setCommunicationDevice` devolve false, e
  para os métodos antigos abaixo da API 31. Consequência honesta:
  a música no fone Bluetooth vai soar como numa chamada, não
  como num fone de música — é o preço de falar e ouvir ao mesmo
  tempo sem eco. Para ouvir música com qualidade, use o fone com
  fio ou o alto-falante (com o retorno que eles têm).
- **Escolha na tela.** O seletor "Saída de áudio" tem
  Automático (fone com fio, USB, Bluetooth, alto-falante, nessa
  ordem), Bluetooth (fone), Alto-falante e Fone com fio. A escolha
  é salva e vale na hora, com o app rodando — a tela manda só o
  modo novo para o serviço, sem reiniciar captura nem reprodução.
  A tela mostra a saída em uso ("Saída: Bluetooth (fone)" etc.).
  Sem fone Bluetooth conectado, o modo Bluetooth cai para o
  alto-falante e avisa no log.
- **Troca sozinha.** Conectar/desconectar o fone com o app
  rodando re-roteia pelo `AudioDeviceCallback`, como já fazia o
  fone com fio. Se o Bluetooth cair no meio, a saída volta para
  o alto-falante sem travar. Ao parar, o SCO é desligado e o modo
  volta a `MODE_NORMAL`.
- **Permissão.** Escolher Bluetooth pede a permissão
  `BLUETOOTH_CONNECT` em tempo de execução (Android 12+); sem
  ela, o app usa o alto-falante. A permissão de microfone continua
  pedida no Iniciar, como antes.

O que conferir no teste: pareie o fone, escolha "Bluetooth
(fone)" no app e confira que o som sai no fone e o microfone do
fone capta a voz (fale a 30 cm do fone); com música tocando, não
pode haver retorno; desconecte o fone com o app rodando — a saída
tem que voltar sozinha para o alto-falante.

## Bluetooth só para ouvir (0.9.4, modo extra)

Para quem não tem microfone no fone (ou prefere o microfone do
celular): "Bluetooth (música)" usa o fone só para ouvir, em A2DP
(estéreo, qualidade de música), e o microfone do próprio celular
para falar. O microfone do fone nunca é usado neste modo.

- **O canal do microfone é o truque.** A fonte
  `VOICE_COMMUNICATION` abre o canal de voz do Bluetooth (SCO)
  e o Android troca o perfil de música (A2DP) para o de chamada
  (HFP) — é por isso que o som caía para qualidade de ligação.
  As fontes `MIC` (com fallback para `CAMCORDER`) são as que os
  apps de gravação de vídeo usam: captam o microfone embutido
  sem acionar o SCO, então o A2DP continua ativo. Neste modo o
  `AudioManager` fica em `MODE_NORMAL` (não
  `MODE_IN_COMMUNICATION`), nenhum dispositivo de comunicação é
  escolhido, o SCO é desligado se estava ligado e a reprodução
  usa `USAGE_MEDIA` (caminho de mídia, que cai no A2DP).
- **Sem eco para cancelar.** O som vai para o fone, não para o
  alto-falante, então o AEC e o *ducking* do microfone ficam
  desligados neste modo; o ganho continua fixo em 2x.
- **Troca com o app rodando.** Trocar o modo recria a captura
  (fonte nova) e a reprodução (uso novo) sem parar o serviço.
  Sem fone A2DP conectado, o som vai para o alto-falante e a
  tela mostra isso; quando o fone conectar, ele assume sozinho.
  Se o fone desconectar no meio, a saída volta para o
  alto-falante sem travar.
- **Limite honesto.** Nada no app garante que o A2DP fique
  ativo — a rota de mídia é decisão do sistema. O que o modo
  garante é não pedir o SCO: sem SCO, não há motivo para o
  sistema trocar para o HFP. Se em algum aparelho o A2DP cair
  mesmo assim, o log mostra "A2DP: não" e o som fica no
  alto-falante; o teste no s-mint é o que confirma. Desde a
  0.9.6 (fix 7), a rota REAL é verificada pelo
  `AudioTrack.routedDevice` a cada 200 ms: se a reprodução
  estiver de fato no alto-falante, o microfone é travado
  (envia silêncio, a sessão continua Alive) e a tela avisa
  "alto-falante (música: microfone pausado)", até a rota
  voltar para o fone — porque, com a reprodução no
  alto-falante, o microfone do celular só captaria o
  alto-falante (foi assim que a música chegou como
  "microfone").

O que conferir no teste: pareie o fone, escolha "Bluetooth
(música)" e confira que a música toca no fone com qualidade de
música (estéreo, sem cair para som de chamada) e que a voz
chega no Discord falando perto do celular; desconecte o fone
com o app rodando — a saída tem que voltar sozinha para o
alto-falante.

## Correção pós-teste da Parte 9 (0.9.5): microfone voltando no áudio do PC

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.4: o som do
microfone estava saindo no áudio do celular. Não era retorno
acústico (alto-falante → microfone) — era roteamento dentro do
PC: o `--full-duplex` escreve o microfone do celular no sink
**padrão** (`alsa:pipewire`), e o sink padrão no s-mint era o
`voice2sound-speaker`. A voz entrava no mesmo sink de onde o PC
captura o áudio para mandar de volta ao celular — a voz voltava
no fone.

- **Roteamento explícito, sem depender do padrão.** Depois de
  abrir os streams, o PC move os **seus próprios** streams com
  `pactl` (`src/audio/routing.rs`): a reprodução do microfone
  vai para o `voice2sound-mic-sink` e a captura vem do
  `voice2sound-speaker.monitor`. Só streams do próprio processo
  (mesmo PID, com fallback no nome do binário) são movidos — o
  player de música e os outros apps não são tocados. O
  roteamento é revalidado a cada relatório (2 s), para cobrir
  streams recriados após falha. Vale para `--full-duplex`,
  `--android-mic` (só a saída) e `--pc-audio` (só a captura).
  Se o `pactl` não existir ou os dispositivos virtuais não
  estiverem criados, o app avisa no log e continua rodando como
  antes — aí a rota tem que ser acertada à mão (ver seção 1).
- **Proteção contra o loopback.** Se um stream nosso estiver no
  speaker (ou a captura no monitor do mic-sink), o log avisa
  que a voz estava voltando no áudio do celular e move na hora.
- **Monitoramento como opção (não some).** O Eduardo quer ouvir
  a própria voz para testar a qualidade dela — então o
  comportamento não some, vira opção, desligada por padrão:
  - No PC: flag `--monitor-mic` no `--full-duplex` — mistura o
    microfone (metade do volume) no áudio do PC enviado ao
    celular. O log mostra `monitor=on/off` a cada 2 s.
  - No celular: botão "Ouvir minha voz" na tela do app — mistura
    o microfone na reprodução do celular, valendo na hora, com o
    app rodando. Desligado por padrão.
  - Sem a opção, a voz **nunca** aparece no áudio do celular.

O que conferir no teste: com música tocando, fale no microfone
— a voz tem que chegar no Discord e **não** pode aparecer no
áudio do fone; ligue o "Ouvir minha voz" (ou rode o PC com
`--monitor-mic`) e confira que a sua voz passa a sair no fone,
junto com a música; desligue e confira que ela some de novo.
No log do PC, o roteamento tem que aparecer como "Roteamento
explícito ativo" e nenhum aviso de loopback.

## Correção pós-teste da Parte 9 (0.9.6, só PC): o roteamento não movia o stream

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.5: a voz
continuava voltando no fone, mesmo com `monitor=off`. A prova
estava no `pactl`: o stream `application.name = "PipeWire ALSA
[voice2sound]"` (o áudio do microfone) estava no sink 162, o
`voice2sound-speaker` (RUNNING), e o `voice2sound-mic-sink`
(143) estava SUSPENDED — nada escrevendo nele. Ou seja, o
`routing.rs` da 0.9.5 não tinha movido nada.

- **Causa.** A 0.9.5 identificava "nosso" stream só por
  `application.process.id` (PID próprio, com fallback no nome do
  binário). Mas o stream que o PipeWire mostra para a saída ALSA
  do CPAL é `application.name = "PipeWire ALSA [voice2sound]"`,
  com `media.name = "ALSA Playback"` — sem PID nem binário no
  bloco para casar. E quando achava zero streams nossos, o
  roteador não logava nada: a falha era invisível.
- **Correção.** A identificação agora usa todos os sinais que o
  PipeWire dá: PID, binário, o cliente dono do stream (via
  `pactl list clients`) e `application.name` contendo
  `voice2sound`. Depois de mover, o app relê as listas e confere
  se o stream ficou no lugar certo — movimento que não pega vira
  aviso no log. E se nenhum stream nosso for encontrado, o log
  avisa alto, mostrando os streams que existem (nunca mais
  silencioso). O PID presente continua decidindo sozinho: outro
  PID é outro processo, mesmo com o nome parecido.
- **RTT sem medição.** No mesmo teste, o `rtt` ficou travado em
  1862,7 ms por ~1 min e depois voltou sozinho para ~8 ms. A
  causa é o eco de heartbeat: quando ele para de chegar na porta
  4051, o último valor ficava congelado no log como se fosse
  atual. Agora a amostra expira: sem eco novo por 3 s, o log
  mostra `rtt=-` e avisa uma vez ("sem eco de heartbeat"),
  avisando de novo quando o eco volta. O áudio não depende do
  eco — só a medição de latência para.
- **Underruns.** No mesmo log, os underruns subiam ~1 por quadro
  enviado, mesmo com o áudio fluindo normal. Era o contador, não
  o áudio: a versão anterior zerava a cadência a cada quadro
  enviado, então a primeira sondagem vazia do loop (ainda dentro
  do intervalo do próximo quadro de 5 ms) contava como underrun.
  Agora só conta quando passou um período inteiro de quadro
  (10 ms) desde o último quadro enviado sem nada para enviar, e
  antes do primeiro quadro não conta.
- **Versão do app.** Só mudou o PC (roteamento, RTT, contador),
  então o app continua na 0.9.5.

O que conferir no teste: com o app rodando, `pactl list
sink-inputs` tem que mostrar o stream do voice2sound no
`voice2sound-mic-sink`, não no speaker; com música tocando,
fale no microfone — a voz chega no Discord e **não** aparece no
fone. No log do PC tem que aparecer "Roteamento explícito
ativo" com a lista dos streams; se aparecer "ROTEAMENTO:
nenhum stream do voice2sound encontrado", copie as linhas de
streams do log e o `pactl list sink-inputs` completo.

## Correção pós-teste da Parte 9 (0.9.6): música chegando como "microfone"

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.5 e o
roteamento do fix 6 verificado certo (`pactl`: reprodução no
mic-sink 143, captura no monitor 162): o gravador no
`voice2sound-mic` gravou a música do PC, não a voz — e com a
música pausada, o microfone não captava nada, nem a voz. Duas
causas juntas:

- **No PC, os medidores VU do log estavam cruzados.** O
  `bridge_stats` é compartilhado com os callbacks CPAL: o
  callback da captura alimenta o `input_meter` com a música do
  PC e o callback da reprodução alimenta o `output_meter` com o
  microfone. No full-duplex, o "VU mic" do log misturava a
  música e andava junto com o "VU cap", parecendo que a saída
  do microfone tocava a música. A fiação dos buffers estava
  certa (verificado no código: o microfone toca só o jitter
  buffer do celular, a captura só vai para o envio UDP) — o
  que estava cruzado era o medidor. Agora o full-duplex usa
  medidores próprios por direção: o do mic só recebe os quadros
  recebidos do celular, o da captura só os quadros enviados ao
  celular. O monitoramento "Ouvir minha voz" também foi
  verificado: ele só mistura na reprodução do celular, nunca no
  envio do microfone.
- **No celular, a rota pedida não era a rota real.** A
  reprodução podia cair para o alto-falante mesmo com o fone
  A2DP conectado — e o microfone do celular captava o
  alto-falante. Agora a rota real é verificada pelo
  `AudioTrack.routedDevice` a cada 200 ms e registrada no log
  ("Reprodução roteada para: ..."). No modo "Bluetooth
  (música)", se a reprodução estiver de fato no alto-falante, o
  microfone é travado (envia silêncio, a sessão continua Alive)
  e a tela avisa; quando a rota volta para o fone, o microfone
  retoma sozinho. A captura no modo de música força o
  microfone embutido (`setPreferredDevice`) e registra RMS +
  rota a cada 5 s no log, para provar se o `AudioRecord` capta
  de verdade.

O que conferir no teste: grave o `voice2sound-mic` — tem que
sair a voz, não a música; fale com música tocando sem se ouvir
no fone; com a música pausada, fale — a voz tem que chegar. No
log do celular (`adb logcat -s Voice2SoundMic`), confira
"Reprodução roteada para: Bluetooth (A2DP)" e "captura: rms=..."
se mexendo quando você fala. Se aparecer "microfone pausado",
a reprodução caiu para o alto-falante: conecte o fone de novo.

## Correção pós-teste da Parte 9 (0.9.7): microfone não captava a voz em nenhum modo, e a música chiava/travava

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.6: nos 4
modos (automático, fone, música e alto-falante), sem música, o
microfone não reproduzia nada; com a música ligada, o microfone
recebia ela (audível nas gravações). A voz não chegava em nenhum
modo, e a música chegava em todos. A música ainda tinha chiados
leves parecidos com handshake de modem discado e travamentos.

- **A trava do microfone do fix 7 podia ficar errada.** Ela só
  era avaliada quando a rota mudava, e o valor da rota
  sobrevivia à recriação do track — a trava podia ficar ligada
  sem motivo (microfone mudo) ou desligada com a reprodução no
  alto-falante. Agora ela é avaliada a cada 200 ms, só trava
  com a rota confirmada fora do fone (2 leituras seguidas) E
  reprodução audível — com a música pausada, a voz passa — e é
  reavaliada do zero a cada track novo.
- **O nível da reprodução ficava congelado.** Ele só era
  atualizado quando chegava quadro; se a música parasse, o
  nível ficava alto para sempre e o ducking do microfone (e a
  trava) ficavam errados. Agora ele decai a cada 200 ms.
- **O microfone embutido agora é forçado sempre que não há fone
  em uso** (alto-falante e automático sem fone, além do modo de
  música): sem isso, a fonte VOICE_COMMUNICATION podia cair num
  microfone que não é o do celular e a voz nunca chegava.
- **Diagnóstico ao vivo na tela do app:** uma linha "Mic: RMS
  ... · rota: ... · travado: ... · modo: ..." mostra 1x por
  segundo se o microfone está captando — RMS ~0 falando = a
  captura está morta; RMS alto sem falar = vazamento.
- **Heartbeat com seq própria (PC e celular):** o heartbeat não
  consome mais seq de áudio — sumiu 1 PLC por segundo nos dois
  sentidos. O log do PC agora mostra também a saúde do caminho
  do mic (`mic jb=... und_saída=... over=...`).
- **Música suavizada:** jitter do receiver de 30 ms para 40 ms,
  buffer do AudioTrack dobrado e retentativa de escrita parcial
  — somem os cortes que viravam travamento e chiado.

O que conferir no teste: na tela do app, a linha "Mic: RMS ..."
tem que subir quando você fala e ficar perto de zero em
silêncio; grave o `voice2sound-mic` com a música pausada — tem
que sair a voz; com música tocando, a voz tem que chegar sem a
música dominar, e a música não pode chiar nem travar.

## Correção pós-teste da Parte 9 (0.9.8): trava do microfone e microfone forçado removidos

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.7: o
problema se manteve — o microfone não captava a voz em nenhum
modo. A análise do que mudou da 0.9.4 (onde o microfone
funcionava) para a 0.9.7 mostrou só três mudanças no caminho do
microfone no celular (o botão de monitoramento, a trava do
microfone e o microfone embutido forçado) e, no PC, o roteador
que só passou a mover os streams no fix 6. A tela do app
mostrava "Mic: ---" — nenhum diagnóstico chegava, ou seja, a
captura não entregava nada.

- **A trava do microfone foi removida por completo.** Ela mutava
  a captura quando a rota caía no alto-falante e podia ficar
  errada para sempre. Agora, se a reprodução estiver de fato no
  alto-falante no modo "Bluetooth (música)", a tela só avisa
  ("alto-falante (música: som no alto-falante)") — a captura
  nunca é tocada, nada de enviar silêncio no lugar da voz.
- **O microfone embutido forçado foi removido.** O
  `setPreferredDevice` podia cair num dispositivo que não capta
  (ou deixar a captura presa no microfone do fone). A captura
  volta ao padrão do sistema em todos os modos.
- **O diagnóstico ao vivo agora é enviado mesmo quando a leitura
  não traz quadro.** Antes, se o `AudioRecord` não devolvesse
  nada, a tela ficava em "Mic: ---" para sempre; agora mostra
  RMS 0.0000 — dá para distinguir "captura viva mas em
  silêncio" de "captura sem entregar nada".
- **No PC, o stream de saída é movido antes do primeiro quadro
  de áudio.** O `Router::ensure_before_first_frame` espera (até
  2 s) o stream aparecer no PipeWire e ser movido para o
  `voice2sound-mic-sink`; antes, uma única chamada na largada
  podia não achar o stream e o primeiro quadro ia para o
  sink padrão. Se o tempo esgotar, o app segue e o ciclo de 2 s
  continua tentando.

O que conferir no teste: aplique o patch, rebuild o APK e
confirme "Versão 0.9.8" na tela; rode o full-duplex; com a
música pausada, fale — o "Mic: RMS" tem que subir na tela e a
voz tem que sair no `voice2sound-mic`; com música tocando, a
voz tem que chegar sem a música dominar e sem chiado nem
travamento; repita nos 4 modos (automático, fone, música e
alto-falante).

## Correção pós-teste da Parte 9 (0.9.9): diagnóstico da captura do microfone

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.8: o
microfone continuou sem captar a voz em nenhum modo — e a tela
continuou em "Mic: --", mesmo com a correção da 0.9.8 que devia
mostrar 0.0000. O gravador de voz do próprio celular funciona
(o microfone do celular está bom), então o problema é no app —
mas a prova nunca foi observada: o log de 5 s do celular nunca
foi coletado e o mostrador da tela não funciona. A comparação
desde a Parte 7 (quando o microfone funcionava perfeitamente)
até hoje mostrou que o caminho de captura cresceu muito
(roteamento de saída, efeitos, ganho + ducking, monitoramento,
verificação de rota, medidores) sem que nenhum dos passos
quebrasse a fiação por si só — por isso o diagnóstico virou
prova, em vez de outra correção no escuro:

- **Logcat de 1 s na captura.** A cada segundo, uma linha
  `diag mic 1s:` com fonte em uso, estado do AudioRecord,
  amostras lidas, quadros e quadros em silêncio no segundo, RMS
  cru e pico cru, RMS com ganho, ganho e ducking, nível da
  reprodução, rota de captura (tipo + nome do dispositivo) e
  envios falhados. Com a música pausada e falando, o RMS cru
  tem que subir; se ficar ~0, a captura está morta; se subir e
  a voz não chegar no PC, a perda está depois da captura.
- **A tela "Mic:" agora mostra o RMS real sem depender do
  broadcast.** O broadcast do diagnóstico é explícito e o valor
  fica salvo em preferências; a tela lê as preferências 1x por
  segundo e mostra o RMS medido no celular. "Mic: --" só aparece
  se nenhum diagnóstico chegou ainda.

O que conferir no teste: aplique o patch, rebuild o APK e
confirme "Versão 0.9.9" na tela; rode o full-duplex com a música
pausada e fale — o "Mic: RMS" tem que subir na tela; num segundo
terminal, rode `adb logcat -s Voice2SoundMic` e procure as linhas
`diag mic 1s:` — com a música pausada e falando, `rmsCru` tem
que subir e `rotaCap` tem que mostrar o microfone embutido (e
não o do fone Bluetooth); se `rmsCru` ficar ~0 falando, a
captura está morta no celular; se subir e a voz não sair no
`voice2sound-mic`, a perda está depois da captura.

## Correção pós-teste da Parte 9 (0.9.10): nível da voz em todos os modos

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.9 e o
logcat coletado (`adb logcat -s Voice2SoundMic`, 14:25–15:04).
O Eduardo falou durante todo o teste, inclusive com a música
pausada, e a voz não chegou. O diagnóstico provou três coisas:

- **Modo música (fonte MIC): a captura funciona, mas a voz
  chega muito baixa** — rmsCru ~0.021–0.030 com a música
  pausada e falando (celular longe da boca, sem AGC na fonte
  MIC) — e some sob a música, que chega a 0 dBFS. Agora há um
  AGC de software em todos os modos (ganho total de 2x a 8x,
  subindo devagar e com limitador rápido no pico para não
  clipar).
- **Modos de voz (fonte VOICE_COMMUNICATION): o nível desaba
  para ~0.003–0.005** mesmo com ducking em 1.00 e reprodução
  em zero — o AEC (e o processamento do HAL no caminho de voz)
  suprime a voz sem nada para cancelar. Agora o AEC só fica
  ligado com o microfone embutido E reprodução audível; com o
  microfone no fone, ou sem som para cancelar, ele fica
  desligado e a voz passa inteira. O ducking continua como
  antes (só atenua com reprodução audível).
- **Microfone do fone Bluetooth (QCY-T13 ANC, no ouvido):
  rmsCru ~0.0003–0.0005** — silêncio quase total, 50 a 100x
  abaixo do microfone embutido, embora o fone estivesse no
  ouvido: o canal SCO não entrega áudio. Com a rota no fone e
  o RMS abaixo de 0.001 por mais de 2 s, o SCO é reaberto uma
  vez (e a captura recriada no SCO novo); se continuar mudo, a
  captura volta para o microfone embutido e a tela avisa
  ("microfone do fone sem som — usando o do celular"). O
  diagnóstico de 1 s ganhou os campos `aec`, `agc`, `sco` e o
  aviso, e a tela mostra o aviso junto com o RMS.
- **A reprodução travava por minutos** (taxa de recepção em
  ~50 quadros/5 s, todos descartados como atrasados, PLC
  congelado): o jitter buffer ficava travado com o seq esperado
  à frente do fluxo, e os pacotes que revelariam o salto eram
  descartados antes de entrar no mapa. Agora um vigia
  ressincroniza para o quadro mais recente após 20 descartes
  seguidos como atrasado (o travamento de minutos vira um corte
  de ~100 ms) e o log mostra `ressinc`.

O que conferir no teste: aplique o patch, rebuild o APK e
confirme "Versão 0.9.10" na tela; no modo Bluetooth (fone),
fale com o fone no ouvido — a voz tem que chegar (se a tela
mostrar o aviso do fone sem som, a voz tem que chegar pelo
microfone do celular); no modo voz (automático, fone e
alto-falante), fale com a música pausada — o nível tem que ser
parecido com o do modo música (ver o `rmsCru` e o `agc` no
logcat); com música tocando, a voz tem que chegar sem a música
dominar e a música não pode travar por minutos (ver o `ressinc`
no log da reprodução).

## Correção pós-teste da Parte 9 (0.9.11): AEC desligado de vez

Teste no s-mint + Galaxy M23, 2026-12-29, com a 0.9.10 e o
logcat coletado (`adb logcat -s Voice2SoundMic`, 15:22–15:32,
328 linhas `diag mic 1s:`). O Eduardo falou durante todo o
teste e a voz continuou sem chegar, mesmo com o AGC levantando
o nível (VU mic com picos em 0 dBFS no PC). O logcat provou
onde a voz morre:

- **O microfone do fone Bluetooth (QCY-T13 ANC) está morto.**
  rmsCru ~0.0003–0.0005 por minutos no modo voz (HFP), com o
  SCO ligado e disponível. A reabertura do SCO da 0.9.10
  falhou, mas o fallback para o microfone embutido funcionou
  (a rota virou tipo 15, microfone do celular) e o aviso
  apareceu na tela. Esse mecanismo continua igual.
- **Depois do fallback, o AEC matou a voz.** Com o microfone
  embutido e reprodução audível (nívelRepr ~0.02), o AEC ligou
  e a voz ficou suprimida em rmsCru ~0.0004 falando direto.
  Mesmo celular, mesmo microfone, mesmo alto-falante: no modo
  Bluetooth (música), fonte MIC sem AEC, o mesmo microfone
  capta rmsCru 0.02–0.43 com picos até 0.96, e o PC recebe
  (VU mic com picos em 0 dBFS). Conclusão: o
  AcousticEchoCanceler da sessão de captura suprime a voz —
  ele não é mais criado em modo nenhum, e o campo `aec=` do
  diagnóstico lê sempre `off`. O AGC (2x–8x, com limitador),
  o ducking, a reabertura do SCO + fallback e o vigia do
  jitter buffer continuam iguais.
- **Risco honesto:** sem AEC, o eco pode voltar quando a
  reprodução estiver no alto-falante do celular. A proteção
  que fica é o ducking do microfone (atenua com a reprodução
  audível) e o volume da reprodução em 0.9. O uso principal é
  a reprodução no fone Bluetooth, que vaza pouco para o
  microfone embutido.

O que conferir no teste: aplique o patch, rebuild o APK e
confirme "Versão 0.9.11" na tela; no modo Bluetooth (fone),
depois do fallback para o microfone embutido, fale com a
música pausada — o `rmsCru` do `diag mic 1s:` tem que subir
acima de 0.01 falando (antes ficava ~0.0004) e o `aec=` tem
que ler sempre `off`; grave com `parecord
--device=voice2sound-mic /tmp/teste-mic.wav`, fale 5 s e
ouça com `paplay` — a voz tem que estar inteligível.

## 1. Preparar o PC (s-mint)

```bash
cd ~/Voice2Sound
# Dispositivos virtuais (se ainda não estiverem ativos):
pactl list short sinks | grep voice2sound
# A música vai para o voice2sound-speaker: escolha
# Voice2Sound-Speaker como saída no próprio app de música
# (pavucontrol ou as configurações do app). O roteamento dos
# streams do Voice2Sound agora é automático (correção 0.9.5):
# o microfone do celular vai para o voice2sound-mic-sink e a
# captura vem do voice2sound-speaker.monitor, sem depender do
# sink/fonte padrão. Confira no log do PC a linha "Roteamento
# explícito ativo". Se o pactl não estiver disponível, o manual
# continua valendo:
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
1. Abra o app **Voice2Sound Mic** e confira **"Versão 0.9.5"** na tela.
2. Digite o IP do PC e a porta `4052`.
3. Toque em **Iniciar** e permita o microfone quando pedir. Para usar
   o fone Bluetooth, pareie o fone antes, escolha "Bluetooth (fone)"
   no seletor "Saída de áudio" e permita o Bluetooth quando pedir —
   o som sai no fone e o microfone do fone capta a voz.
4. Toque música/vídeo no PC com a saída em Voice2Sound-Speaker:
   o som deve sair no **alto-falante do celular** (viva-voz, canal
   de voz), sem apito, com ou sem música tocando.
5. Fale no microfone do celular: o Discord/Meet no PC deve
   receber a voz como "Voice2Sound-Mic".

## 4. Testar (critérios da Parte 9)

1. **As duas direções juntas, 5 min:** música audível no celular
   e voz do celular no Discord, ao mesmo tempo, sem cortes e sem
   apito — com fone com fio e no alto-falante. **A voz não pode
   aparecer no áudio do celular** (era o bug da 0.9.5): com música
   tocando, fale no microfone e confira que você não se ouve no
   fone; ligue o "Ouvir minha voz" (ou rode o PC com
   `--monitor-mic`) e confira que a voz passa a sair no fone;
   desligue e confira que ela some de novo.
2. **Latência:** no log do PC, `ida~` < 100 ms nas duas direções
   e **estável** (não pode subir com o tempo: era esse o bug — o
   `rtt` foi de 3 ms a 765 ms em 3 min). Se `rtt` estiver alto,
   confira o Wi-Fi antes de culpar o app.
3. **Roteamento:** com o app rodando, conecte e desconecte o fone
   com fio e o fone Bluetooth: a saída tem que trocar sozinha (o
   log do celular mostra a troca, e a tela mostra a saída em uso).
   Ao iniciar, a saída já tem que estar no dispositivo certo, sem
   troca manual.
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
`cargo test` (47 passando, 6 novos: 5 de `routing` e 1 de
expiração do RTT; o teste do contador de underruns foi
reescrito para a nova regra). O Kotlin só compila no s-mint (sem SDK
Android nesta VM) — a sintaxe foi revisada com cuidado.

## Fora do escopo (próximas partes)

- Descoberta automática de IP/porta (o celular encontrar o PC
  sozinho ao abrir o app) — feature futura pedida pelo Eduardo.
- Controle do microfone (mudo/ganho) — feature futura pedida pelo
  Eduardo.
- UI do PC (Parte 10) e Windows (Parte 11).
