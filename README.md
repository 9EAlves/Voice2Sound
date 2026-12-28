# Voice2Sound

Headset virtual bidirecional entre Android e PC (Linux primeiro, Windows depois) via rede local (Wi-Fi) ou USB tethering.

## Status
- **Parte 0:** Estrutura base do projeto (CLI, logging e configuração TOML). Sem áudio, rede ou UI ainda.

## Verificação
```bash
cargo check
cargo run -- --help
```

O nível de log respeita a variável `RUST_LOG` (padrão `info` quando não definida).
