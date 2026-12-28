# Parte 1 (M0) — Dispositivos virtuais no Linux (`s-mint`)

Ambiente alvo: Linux Mint 22.3 (Zena / Ubuntu 24.04 Noble), kernel `7.0.0-56-generic`, x86-64.
Padrão esperado: PipeWire + `pipewire-pulse` (funciona também em PulseAudio puro).

## 1. Confirmar servidor de áudio
```bash
pactl info | grep -E "Server Name|Server Version"
pw-cli info 0 2>/dev/null | head -n 5 || echo "pw-cli ausente (PulseAudio puro)"
```
Se `Server Name` mostrar `PulseAudio (on PipeWire ...)`, é PipeWire com `pipewire-pulse`.

## 2. Criar dispositivos virtuais
```bash
M1=$(pactl load-module module-null-sink sink_name=voice2sound-mic-sink sink_properties=device.description=Voice2Sound-Mic-Sink)
M2=$(pactl load-module module-remap-source master=voice2sound-mic-sink.monitor source_name=voice2sound-mic source_properties=device.description=Voice2Sound-Mic)
M3=$(pactl load-module module-null-sink sink_name=voice2sound-speaker sink_properties=device.description=Voice2Sound-Speaker)
printf '%s\n' "$M1" "$M2" "$M3" > /tmp/voice2sound-m0.ids
```
> Se for PulseAudio puro e `module-remap-source` ignorar a descrição, adicione aspas: `source_properties='device.description="Voice2Sound-Mic"'`.

## 3. Confirmar criação
```bash
pactl list short sinks | grep voice2sound
pactl list short sources | grep voice2sound
```
Confirmar visualmente:
- **Linux Mint (Som):** aba *Entrada* → `Voice2Sound-Mic`; aba *Saída* → `Voice2Sound-Speaker`.
- **Discord:** Configurações → Voz e Vídeo → Entrada `Voice2Sound-Mic` / Saída `Voice2Sound-Speaker`.
- **Google Meet:** Configurações → Áudio → Microfone `Voice2Sound-Mic` / Alto-falantes `Voice2Sound-Speaker`.

## 4. Remover os módulos após o teste
```bash
tac /tmp/voice2sound-m0.ids | xargs -r -n1 pactl unload-module && rm -f /tmp/voice2sound-m0.ids
```
Se perder o arquivo de IDs, liste e remova apenas os módulos do Voice2Sound:
```bash
pactl list short modules | grep -E "voice2sound-(mic|speaker)"
pactl unload-module <ID>
```

## Se não aparecerem
- Rode `systemctl --user status pipewire pipewire-pulse` (ou `pulseaudio`).
- Rode `pactl list short modules | grep voice2sound` e verifique a saída de erro de cada `load-module`.
- Em `pipewire-pulse`, confirme que `voice2sound-mic-sink.monitor` já aparece em `pactl list short sources` antes de carregar `M2`.
