# Dota 2 Overlay (Linux & Windows)

Overlay leve em Rust (`eframe`/`egui`) usando **Game State Integration (GSI)** oficial da Valve (o próprio jogo envia os dados; nada é lido da memória).

| Overlay compacto | Modo janela |
|---|---|
| ![Overlay compacto sobre o jogo, com relógio, modo, Roshan e os timers de Rio, Bounty e Lotus](docs/overlay.png) | ![Modo janela com preferências, herói e os quatro timers](docs/modo-janela.png) |

## Funcionalidades
- **Modo TURBO / NORMAL** com 1 clique, lembrado entre aberturas. O GSI não informa o modo (o campo `customgamename` vem vazio também no Turbo), então, no começo de cada partida, o botão fica amarelo com "TURBO?"/"NORMAL?" por 30s para você conferir
- **Runa do Rio (2m)**, **Bounty (4m)**, **Lotus (3m / 1m30 Turbo)**, **XP (7m)**, com aviso sonoro 10s antes das runas e do Lotus (o overlay mostra Rio, Bounty e Lotus; o XP aparece no modo janela)
- **Roshan Timer**: clique quando ele morrer, botão direito desfaz. Janela de 8–11m, 1m a menos por morte até 5–8m (metade em Turbo)
- **Aviso de vida baixa** (15% ou menos)
- **Stack**: aviso no segundo :45 de cada minuto, de 1:45 a 14:45 (liga e desliga nas preferências do modo janela)
- **Sem TP** (voz a partir de 4:00 no Turbo e 5:00 no Normal), **buyback disponível** (ouro suficiente e sem cooldown; voz a partir dos 10 min) e **ultimate pronta** (cooldown de 20s ou mais)
- **Overlay compacto**: a largura se ajusta ao que está na tela, e o tamanho vai de 70% a 160% ("Escala do overlay", no modo janela)
- **Modo Janela (Cyberpunk HUD)**: painel completo com chaves individuais para cada um dos 9 avisos sonoros, 3 opções de voz (**Masculina**, **Feminina** e **Mineirinho**), botão de testar som, escala do overlay, barra de vida segmentada, ouro, timers em tempo absoluto, controle de Roshan e explicações

Os áudios de `sounds/` (masculina), `sounds/f/` (feminina) e `sounds/m/` (mineirinho) vão **dentro do executável**: dá para mover o `.exe`/binário para qualquer pasta. Para trocar um áudio, substitua o `.wav` e recompile.

Modo (Turbo/Normal), som, voz, stack, tamanho do overlay, modo janela e a **posição da janela** ficam salvos em `~/.config/dota-overlay.json` (Windows: `%APPDATA%\dota-overlay.json`). Se a janela abrir fora da tela (ex.: trocou de monitor), apague a linha `pos` desse arquivo.

Tempos conferidos no patch 7.42.

## Instalação do GSI no Dota 2

Clique em **Instalar GSI** no overlay (o botão também aparece quando a configuração mudou) e reinicie o Dota 2. Ou copie o arquivo `gamestate_integration_overlay.cfg` para a pasta de GSI do Dota 2:
- **Linux:** `~/.local/share/Steam/steamapps/common/dota 2 beta/game/dota/cfg/gamestate_integration/`
- **Windows:** `C:\Program Files (x86)\Steam\steamapps\common\dota 2 beta\game\dota\cfg\gamestate_integration\`

*(Crie a pasta `gamestate_integration` se não existir e reinicie o Dota 2.)*

## Compilar e rodar
```bash
cargo run --release
```
O executável fica em `target/release/` (`dota-overlay.exe` no Windows) e não depende da pasta do projeto. No Linux, compilar o som precisa dos headers do ALSA (`alsa-lib`).
