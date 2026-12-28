# Voice2Sound

Headset virtual bidirecional entre Android e PC (Linux primeiro, Windows depois) via rede local (Wi-Fi) ou USB tethering.

## Status
- **Parte 0:** Estrutura base do projeto (CLI, logging e configuração TOML). Sem áudio, rede ou UI ainda.
- **Parte 6:** Transporte UDP (cabeçalho de 12 bytes, heartbeat, jitter buffer, PLC). Verificado no s-mint com dois processos.
- **Parte 7:** Microfone do celular → PC. App Android mínimo em `android/` (Kotlin, AudioRecord `VOICE_COMMUNICATION`, 48 kHz mono, UDP) e modo `--android-mic` no PC, que escreve no sink `voice2sound-mic-sink` (ver `docs/android-mic.md`). Warnings da Parte 6 resolvidos (0 warnings em `cargo check` e `cargo check --tests`).
- **Parte 8:** Áudio do PC → celular. Modo `--pc-audio` no PC, que captura o monitor de `voice2sound-speaker` e envia UDP estéreo (ver `docs/pc-audio.md`); o app Android agora também reproduz com `AudioTrack` (`PERFORMANCE_MODE_LOW_LATENCY`, uso `VOICE_COMMUNICATION`).

## Verificação
```bash
cargo check
cargo run -- --help
```

O nível de log respeita a variável `RUST_LOG` (padrão `info` quando não definida).
