# Voice2Sound

Headset virtual bidirecional entre Android e PC (Linux primeiro, Windows depois) via rede local (Wi-Fi) ou USB tethering.

## Status
- **Parte 0:** Estrutura base do projeto (CLI, logging e configuração TOML). Sem áudio, rede ou UI ainda.
- **Parte 6:** Transporte UDP (cabeçalho de 12 bytes, heartbeat, jitter buffer, PLC). Verificado no s-mint com dois processos.
- **Parte 7:** Microfone do celular → PC. App Android mínimo em `android/` (Kotlin, AudioRecord `VOICE_COMMUNICATION`, 48 kHz mono, UDP) e modo `--android-mic` no PC, que escreve no sink `voice2sound-mic-sink` (ver `docs/android-mic.md`). Warnings da Parte 6 resolvidos (0 warnings em `cargo check` e `cargo check --tests`).
- **Parte 8:** Áudio do PC → celular. Modo `--pc-audio` no PC, que captura o monitor de `voice2sound-speaker` e envia UDP estéreo (ver `docs/pc-audio.md`); o app Android agora também reproduz com `AudioTrack` (`PERFORMANCE_MODE_LOW_LATENCY`, uso `VOICE_COMMUNICATION`).
- **Parte 9:** Full-duplex e estabilidade (M3). Modo `--full-duplex` no PC: microfone do celular → PC E áudio do PC → celular num único processo, com medição de latência (RTT por eco de heartbeat), reconexão automática de Wi-Fi e reinício independente de cada direção (ver `docs/full-duplex.md`). Reprodução no celular no caminho de voz com viva-voz forçado (AEC cancela o eco) e roteamento explícito de saída. App versão 0.9.8 (correção pós-teste 5: roteamento explícito no PC — o microfone vai sempre para o `voice2sound-mic-sink` e nunca volta no áudio do celular — e monitoramento opcional: flag `--monitor-mic` no PC e botão "Ouvir minha voz" no app, desligados por padrão; correção pós-teste 6, só PC: a 0.9.5 não movia o stream porque identificava o stream só por PID — agora usa também o nome da aplicação e o cliente dono, verifica depois de mover e avisa alto quando não encontra o stream; RTT expira sem eco novo e o contador de underruns só conta fome real; correção pós-teste 7: os medidores VU do log estavam cruzados no full-duplex (o callback da captura alimentava o "VU mic" com a música) — agora cada direção tem seu medidor; no celular, a rota real de reprodução é verificada (`routedDevice`) e, no modo "Bluetooth (música)", se a reprodução cair para o alto-falante o microfone é travado até a rota voltar ao fone, e a captura força o microfone embutido; correção pós-teste 8: a trava do microfone do fix 7 só era avaliada quando a rota mudava e podia ficar errada para sempre — agora é avaliada a cada 200 ms, só trava com rota confirmada fora do fone e reprodução audível; o nível da reprodução decai quando o som para; o microfone embutido é forçado sempre que não há fone em uso; a tela mostra o diagnóstico ao vivo do microfone; heartbeat com seq própria nos dois sentidos; música suavizada com jitter maior e buffer maior do AudioTrack; correção pós-teste 9: a trava do microfone e o microfone embutido forçado foram removidos — a captura volta ao padrão do sistema em todos os modos e, se a reprodução cair no alto-falante no modo "Bluetooth (música)", a tela só avisa, sem tocar na captura; o diagnóstico ao vivo agora é enviado mesmo quando a leitura não traz quadro (a tela mostra RMS 0.0000 em vez de "---"); no PC, o stream de saída é movido para o voice2sound-mic-sink antes do primeiro quadro de áudio).

## Verificação
```bash
cargo check
cargo run -- --help
```

O nível de log respeita a variável `RUST_LOG` (padrão `info` quando não definida).
