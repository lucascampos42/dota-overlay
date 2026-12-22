// Release no Windows sem janela de console.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const GSI_CFG: &str = include_str!("../gamestate_integration_overlay.cfg");

const GSI_SUBDIR: &str = "steamapps/common/dota 2 beta/game/dota/cfg/gamestate_integration";

/// Pastas onde o Steam pode estar instalado.
fn steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(not(target_os = "windows"))]
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for p in [".local/share/Steam", ".steam/steam", ".steam/debian-installation", ".var/app/com.valvesoftware.Steam/.local/share/Steam"] {
            roots.push(home.join(p));
        }
    }
    #[cfg(target_os = "windows")]
    {
        roots.extend(windows_steam_path());
        roots.push(PathBuf::from(r"C:\Program Files (x86)\Steam"));
        roots.push(PathBuf::from(r"C:\Program Files\Steam"));
    }
    roots
}

/// Pasta do Steam gravada no registro pelo instalador.
#[cfg(target_os = "windows")]
fn windows_steam_path() -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    for (key, val) in [
        (r"HKCU\Software\Valve\Steam", "SteamPath"),
        (r"HKLM\SOFTWARE\WOW6432Node\Valve\Steam", "InstallPath"),
    ] {
        let Ok(out) = std::process::Command::new("reg")
            .args(["query", key, "/v", val])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            continue;
        };
        if let Some(p) = parse_reg_sz(&String::from_utf8_lossy(&out.stdout)) {
            return Some(PathBuf::from(p));
        }
    }
    None
}

/// Valor de uma linha "    SteamPath    REG_SZ    c:/program files (x86)/steam".
#[cfg(any(target_os = "windows", test))]
fn parse_reg_sz(out: &str) -> Option<String> {
    let v = out.lines().find_map(|l| l.split_once("REG_SZ"))?.1.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// Bibliotecas listadas no libraryfolders.vdf do Steam (linhas "path" "...").
fn library_paths(vdf: &str) -> Vec<PathBuf> {
    vdf.lines()
        .filter_map(|l| {
            let mut parts = l.split('"').filter(|s| !s.trim().is_empty());
            if parts.next()? != "path" {
                return None;
            }
            Some(PathBuf::from(parts.next()?.replace(r"\\", r"\")))
        })
        .collect()
}

/// Pasta de GSI do Dota em qualquer biblioteca do Steam (outros discos inclusive).
fn find_dota_gsi_dir() -> Option<PathBuf> {
    steam_roots()
        .into_iter()
        .flat_map(|root| {
            let vdf = std::fs::read_to_string(root.join("config/libraryfolders.vdf"))
                .or_else(|_| std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")))
                .unwrap_or_default();
            std::iter::once(root).chain(library_paths(&vdf))
        })
        .map(|lib| lib.join(GSI_SUBDIR))
        .find(|dir| dir.parent().is_some_and(|p| p.exists()))
}

fn is_gsi_installed() -> bool {
    find_dota_gsi_dir()
        .and_then(|d| std::fs::read_to_string(d.join("gamestate_integration_overlay.cfg")).ok())
        .is_some_and(|cfg| cfg.replace("\r\n", "\n") == GSI_CFG.replace("\r\n", "\n"))
}

fn install_gsi() -> Result<PathBuf, String> {
    let Some(dir) = find_dota_gsi_dir() else {
        // Sem o Dota à vista: deixa o arquivo ao lado do executável para cópia manual.
        let manual = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("gamestate_integration_overlay.cfg")))
            .filter(|f| std::fs::write(f, GSI_CFG).is_ok());
        return Err(match manual {
            Some(f) => format!(
                "Dota 2 não encontrado. Copie {} para dota 2 beta/game/dota/cfg/gamestate_integration/",
                f.display()
            ),
            None => "Dota 2 não encontrado. Veja a instalação manual no README.".to_string(),
        });
    };
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("gamestate_integration_overlay.cfg");
    std::fs::write(&file, GSI_CFG).map_err(|e| e.to_string())?;
    Ok(file)
}

#[derive(Clone)]
struct GameState {
    clock_time: i32,
    in_game: bool,
    last_update: Option<Instant>,
    hp_percent: i32,
    gold: i64,
    alive: bool,
    // None = o GSI não informou.
    buyback_ready: Option<bool>,
    has_tp: Option<bool>,
    ult_cooldown: Option<i64>,
    turbo: bool,
    matchid: String,
}

impl Default for GameState {
    fn default() -> Self {
        Self {
            clock_time: 0,
            in_game: false,
            last_update: None,
            hp_percent: 0,
            gold: 0,
            alive: false,
            buyback_ready: None,
            has_tp: None,
            ult_cooldown: None,
            turbo: true,
            matchid: String::new(),
        }
    }
}

impl GameState {
    // O heartbeat do GSI é de 10s; 25s sem dados significa que o Dota fechou.
    fn connected(&self) -> bool {
        self.last_update.is_some_and(|t| t.elapsed() < Duration::from_secs(25))
    }
}

#[derive(Deserialize)]
struct GsiPayload {
    map: Option<GsiMap>,
    hero: Option<GsiHero>,
    // Value: o formato muda ao assistir partidas, e não pode derrubar o relógio.
    #[serde(default)]
    player: Value,
    #[serde(default)]
    items: Value,
    #[serde(default)]
    abilities: Value,
}

/// O slot de TP ou Boots of Travel em qualquer slot do herói, mochila ou stash.
fn has_tp(items: &Value) -> Option<bool> {
    let tp = items["teleport0"]["name"].as_str()?;
    let travel = items.as_object()?.iter().any(|(slot, item)| {
        (slot.starts_with("slot") || slot.starts_with("backpack") || slot == "stash")
            && item["name"].as_str().is_some_and(|n| n.starts_with("item_travel_boots"))
    });
    Some(tp != "empty" || travel)
}

/// Cooldown da ultimate, se já foi aprendida.
fn ult_cooldown(abilities: &Value) -> Option<i64> {
    abilities
        .as_object()?
        .values()
        .find(|a| a["ultimate"] == true && a["passive"] != true && a["level"].as_i64() > Some(0))?["cooldown"]
        .as_i64()
}

#[derive(Deserialize)]
struct GsiMap {
    clock_time: Option<i32>,
    game_state: Option<String>,
    matchid: Option<String>,
}

#[derive(Deserialize)]
struct GsiHero {
    health_percent: Option<i32>,
    alive: Option<bool>,
    buyback_cost: Option<i64>,
    buyback_cooldown: Option<i64>,
}

fn start_gsi_server(state: Arc<Mutex<GameState>>) -> std::io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:4000")?;
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let state = state.clone();
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = Vec::with_capacity(8192);
                let mut tmp = [0u8; 4096];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;

                while let Ok(n) = stream.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            let mut expect_continue = false;
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().ok();
                                    } else if k.trim().eq_ignore_ascii_case("expect")
                                        && v.trim().eq_ignore_ascii_case("100-continue")
                                    {
                                        expect_continue = true;
                                    }
                                }
                            }
                            if expect_continue && content_len.is_some_and(|c| buf.len() < pos + 4 + c) {
                                let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                            }
                        }
                    }
                    if let (Some(hend), Some(clen)) = (header_end, content_len) {
                        if buf.len() >= hend + clen {
                            break;
                        }
                    } else if header_end.is_some() && content_len.is_none() {
                        break;
                    }
                }

                if let Some(hend) = header_end {
                    let body_end = content_len.map_or(buf.len(), |c| (hend + c).min(buf.len()));
                    let body = &buf[hend..body_end];
                    if let Ok(payload) = serde_json::from_slice::<GsiPayload>(body) {
                        if let Ok(mut st) = state.lock() {
                            st.last_update = Some(Instant::now());
                            if let Some(map) = payload.map {
                                if let Some(ct) = map.clock_time {
                                    st.clock_time = ct;
                                }
                                if let Some(id) = map.matchid {
                                    st.matchid = id;
                                }
                                if let Some(gs) = map.game_state {
                                    st.in_game = gs == "DOTA_GAMERULES_STATE_GAME_IN_PROGRESS"
                                        || gs == "DOTA_GAMERULES_STATE_PRE_GAME";
                                }
                            } else {
                                // Sem "map" = voltou ao menu.
                                st.in_game = false;
                            }
                            st.has_tp = has_tp(&payload.items);
                            st.ult_cooldown = ult_cooldown(&payload.abilities);
                            st.buyback_ready = None;
                            if let Some(gold) = payload.player["gold"].as_i64() {
                                st.gold = gold;
                            }
                            if let Some(hero) = payload.hero {
                                if let (Some(gold), Some(cost), Some(cd)) =
                                    (payload.player["gold"].as_i64(), hero.buyback_cost, hero.buyback_cooldown)
                                {
                                    st.buyback_ready = Some(cd == 0 && gold >= cost);
                                }
                                if let Some(hp) = hero.health_percent {
                                    st.hp_percent = hp;
                                }
                                if let Some(alive) = hero.alive {
                                    st.alive = alive;
                                }
                            }
                        }
                    }
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
            });
        }
    });
    Ok(())
}

fn fmt_time(secs: i32) -> String {
    let sign = if secs < 0 { "-" } else { "" };
    let abs = secs.abs();
    format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
}

const WIDTH: f32 = 315.0;
// Modo janela: maior, com detalhes e explicações.
const WINDOW_W: f32 = 620.0;
const WINDOW_H: f32 = 520.0;

// Tempos do patch 7.42.
const RIVER: i32 = 120;
const BOUNTY: i32 = 240;
const XP: i32 = 420;

// Texto do modo janela.
const EXPLAIN: &[&str] = &[
    "Runas de poder nascem em ciclo fixo: rio 2:00, bounty 4:00, lotus 3:00 (1:30 no turbo), XP 7:00. Aviso 10s antes.",
    "Stack: aviso no segundo :45 de cada minuto, de 1:45 a 14:45. Puxe o camp por volta dos :53–:55 para ele sair da área e nascer outro no minuto cheio.",
    "Roshan: nasce 8–11 min após a morte; cada morte encurta 1 min até 5–8 min (metade no turbo). Clique quando morrer; botão direito desfaz.",
    "Buyback: aviso só a partir dos 10 min, quando há ouro suficiente e sem cooldown.",
    "Ultimate: aviso quando uma ult de cooldown ≥ 20s fica pronta (ults de cooldown curto, como as do Invoker, são ignoradas).",
    "Vida baixa: aviso a cada 10s com 15% de vida ou menos.",
    "Modo: o Dota não informa se é Turbo; clique em TURBO/NORMAL para trocar. A escolha fica salva.",
    "O Dota 2 envia os dados por GSI para 127.0.0.1:4000; o app não lê a memória do jogo.",
];

// Paleta gamer: navy escuro + ciano de destaque.
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0, 195, 255);
const GOOD: egui::Color32 = egui::Color32::from_rgb(0, 255, 160);
const BAD: egui::Color32 = egui::Color32::from_rgb(255, 70, 90);
const GOLD: egui::Color32 = egui::Color32::from_rgb(255, 200, 60);
const PURPLE: egui::Color32 = egui::Color32::from_rgb(185, 130, 255);
const BLUE: egui::Color32 = egui::Color32::from_rgb(90, 160, 255);
const CARD_BG: egui::Color32 = egui::Color32::from_rgb(18, 22, 32);
const CARD_STROKE: egui::Color32 = egui::Color32::from_rgb(32, 39, 54);

/// Paleta escura com cantos arredondados e destaque ciano.
fn gamer_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    v.panel_fill = egui::Color32::from_rgb(8, 10, 16);
    v.window_fill = egui::Color32::from_rgb(8, 10, 16);
    v.extreme_bg_color = egui::Color32::from_rgb(4, 6, 10);
    v.faint_bg_color = egui::Color32::from_rgb(18, 22, 32);
    v.selection.bg_fill = ACCENT;
    v.hyperlink_color = ACCENT;
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.rounding = egui::Rounding::same(6.0);
    }
    v.widgets.inactive.bg_fill = egui::Color32::from_rgb(22, 28, 42);
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(50, 62, 90));
    v.widgets.hovered.bg_fill = egui::Color32::from_rgb(0, 55, 80);
    v.widgets.active.bg_fill = egui::Color32::from_rgb(0, 90, 125);
    v.widgets.open.bg_fill = egui::Color32::from_rgb(0, 70, 100);
    v
}

const MUTED: egui::Color32 = egui::Color32::from_rgb(130, 140, 160);
const WINDOW_BG: egui::Color32 = egui::Color32::from_rgb(11, 14, 21);

/// Card do modo janela: cantos bem arredondados, borda discreta.
fn card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::none()
        .fill(CARD_BG)
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(egui::vec2(14.0, 12.0))
        .stroke(egui::Stroke::new(1.0_f32, CARD_STROKE))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui)
        })
        .inner
}

/// Título de seção: pequeno, em maiúsculas e apagado, como em apps atuais.
fn section_header(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(egui::RichText::new(title.to_uppercase()).size(11.0).strong().color(MUTED));
    ui.add_space(2.0);
}

/// Etiqueta de status: fundo da cor bem suave, texto na cor.
fn pill(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.16))
        .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.45)))
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(egui::vec2(10.0, 3.0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).strong().size(12.0).color(color));
        });
}

/// Interruptor liga/desliga com o texto ao lado; clicar em qualquer um alterna.
fn switch(ui: &mut egui::Ui, on: &mut bool, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (rect, knob) = ui.allocate_exact_size(egui::vec2(32.0, 18.0), egui::Sense::click());
        let label = ui.add(egui::Label::new(egui::RichText::new(text).color(egui::Color32::from_rgb(220, 226, 238))).sense(egui::Sense::click()));
        if knob.clicked() || label.clicked() {
            *on = !*on;
        }
        let t = ui.ctx().animate_bool(knob.id, *on);
        let track = if *on { ACCENT.gamma_multiply(0.85) } else { egui::Color32::from_rgb(48, 56, 74) };
        let p = ui.painter();
        p.rect_filled(rect, egui::Rounding::same(9.0), track);
        let x = egui::lerp(rect.left() + 9.0..=rect.right() - 9.0, t);
        p.circle_filled(egui::pos2(x, rect.center().y), 7.0, egui::Color32::WHITE);
    });
}

/// Barra fina de progresso (0..=1).
fn progress(ui: &mut egui::Ui, frac: f32, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, egui::Rounding::same(2.0), egui::Color32::from_rgb(30, 36, 50));
    let w = rect.width() * frac.clamp(0.0, 1.0);
    if w > 0.0 {
        p.rect_filled(egui::Rect::from_min_size(rect.min, egui::vec2(w, rect.height())), egui::Rounding::same(2.0), color);
    }
}

/// Cor da vida: verde > 40%, amarelo > 15%, vermelho no resto.
fn hp_color(hp: i32) -> egui::Color32 {
    if hp <= LOW_HP_MAX {
        BAD
    } else if hp <= 40 {
        GOLD
    } else {
        GOOD
    }
}

/// Cor de urgência de um timer: vermelho ≤ 10s, amarelo ≤ 25s.
fn urgency_color(secs: i32) -> egui::Color32 {
    if secs <= 10 {
        BAD
    } else if secs <= 25 {
        egui::Color32::YELLOW
    } else {
        egui::Color32::from_rgb(210, 230, 255)
    }
}

fn lotus_interval(turbo: bool) -> i32 {
    if turbo { 90 } else { 180 }
}

/// Segundos até o próximo spawn de algo que nasce em `first` e depois a cada `interval`.
fn next_spawn(clock: i32, first: i32, interval: i32) -> i32 {
    if clock < first {
        first - clock
    } else {
        (first - clock).rem_euclid(interval)
    }
}

/// Avisos cujo marco de 10s antes do spawn foi cruzado entre `prev` e `clock`.
fn rune_alerts(prev: i32, clock: i32, turbo: bool) -> Vec<(&'static str, &'static str)> {
    let lotus = lotus_interval(turbo);
    [
        ("xp", "Runa XP", XP, XP),
        ("rio", "Runa Rio", RIVER, RIVER),
        ("bounty", "Bounty", 0, BOUNTY),
        ("lotus", "Lotus", lotus, lotus),
    ]
    .into_iter()
    .filter(|&(_, _, first, iv)| {
        let before = next_spawn(prev, first, iv);
        let now = next_spawn(clock, first, iv);
        clock > prev && before > 10 && (1..=10).contains(&now)
    })
    .map(|(clip, text, _, _)| (clip, text))
    .collect()
}

// Tempo que o botão de modo fica em destaque no começo de cada partida.
const MODE_CHECK: Duration = Duration::from_secs(30);

const NEVER: i32 = i32::MIN / 2;
// Intervalo mínimo entre repetições dos avisos de TP e buyback.
const REPEAT: i32 = 120;
// Antes dos 10 min o buyback é barato e o aviso só distrai.
const BUYBACK_FROM: i32 = 600;
// Início do aviso de falta de TP: Turbo 4:00, Normal 5:00.
fn tp_from(turbo: bool) -> i32 {
    if turbo { 240 } else { 300 }
}
const LOW_HP_MAX: i32 = 15;
const HEAL_ALERT_SECS: i32 = 10;

/// Memória dos avisos de TP, buyback e ultimate, para não repetir sem parar.
struct HeroAlerts {
    last_tp: i32,
    last_buyback: i32,
    buyback_was_ready: bool,
    ult_peak: i64,
}

impl Default for HeroAlerts {
    fn default() -> Self {
        Self { last_tp: NEVER, last_buyback: NEVER, buyback_was_ready: false, ult_peak: 0 }
    }
}

impl HeroAlerts {
    fn check(&mut self, gs: &GameState) -> Vec<(&'static str, &'static str)> {
        let clock = gs.clock_time;
        let mut out = Vec::new();
        if gs.has_tp == Some(false) && clock >= tp_from(gs.turbo) && clock - self.last_tp >= REPEAT {
            self.last_tp = clock;
            out.push(("tp", "Sem TP"));
        }
        if let Some(ready) = gs.buyback_ready {
            let ready = ready && clock >= BUYBACK_FROM;
            if ready && !self.buyback_was_ready && clock - self.last_buyback >= REPEAT {
                self.last_buyback = clock;
                out.push(("buyback", "Buyback disponível"));
            }
            self.buyback_was_ready = ready;
        }
        if let Some(cd) = gs.ult_cooldown {
            if cd > 0 {
                self.ult_peak = self.ult_peak.max(cd);
            } else {
                // Ultimates de cooldown curto (Invoke etc.) não merecem aviso.
                if self.ult_peak >= 20 {
                    out.push(("ult", "Ultimate pronta"));
                }
                self.ult_peak = 0;
            }
        }
        out
    }
}

/// Aviso de stack no segundo :45, de 1:45 (primeiro stack possível) até os 15 min.
fn stack_alert(prev: i32, clock: i32) -> Option<(&'static str, &'static str)> {
    let mark = clock - clock.rem_euclid(60) + 45;
    // Até :50 ainda dá tempo de chegar no camp.
    ((105..900).contains(&clock) && prev < mark && (mark..=mark + 5).contains(&clock)).then_some(("stack", "Stack"))
}

/// Janela de respawn (mín, máx) após a n-ésima morte: 8–11 min, 1 min a menos
/// por morte até 5–8 min; metade em Turbo.
fn roshan_window(kills: usize, turbo: bool) -> (i32, i32) {
    let min = 480 - 60 * kills.saturating_sub(1).min(3) as i32;
    let div = if turbo { 2 } else { 1 };
    (min / div, (min + 180) / div)
}

/// Escolhas do usuário, guardadas entre aberturas.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    // O GSI não informa o modo (customgamename vem vazio no Turbo): o usuário escolhe.
    turbo: bool,
    sound: bool,
    stack: bool,
    voice_female: bool,
    window_mode: bool,
    // Canto superior esquerdo da janela, em pontos (sem a escala do overlay).
    pos: Option<[f32; 2]>,
    // Tamanho do overlay compacto (1.0 = 100%).
    scale: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { turbo: true, sound: true, stack: true, voice_female: false, window_mode: false, pos: None, scale: 1.0 }
    }
}

impl Settings {
    fn path() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        let dir = std::env::var_os("APPDATA").map(PathBuf::from);
        #[cfg(not(target_os = "windows"))]
        let dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
        Some(dir?.join("dota-overlay.json"))
    }

    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::path() else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_vec(self)?)
    }
}

struct DotaOverlayApp {
    state: Arc<Mutex<GameState>>,
    settings: Settings,
    window_mode_applied: bool,
    // Último tamanho pedido ao sistema (zero = pedir de novo).
    sent_size: egui::Vec2,
    last_clock: Option<i32>,
    last_heal_alert: i32,
    hero_alerts: HeroAlerts,
    roshan_deaths: Vec<i32>,
    // Partida já vista e até quando destacar o botão de modo.
    seen_match: String,
    mode_check_until: Option<Instant>,
    gsi_installed: bool,
    gsi_msg: Option<String>,
    audio_msg: Option<String>,
    scroll_to_explain: bool,
}

// Áudios embutidos no executável (voz masculina em sounds/, feminina em sounds/f/).
macro_rules! clips {
    ($($name:literal),*) => {
        #[cfg(test)]
        const CLIPS: &[&str] = &[$($name),*];
        fn clip_bytes(clip: &str, female: bool) -> Option<&'static [u8]> {
            match (clip, female) {
                $(
                    ($name, false) => Some(include_bytes!(concat!("../sounds/", $name, ".wav"))),
                    ($name, true) => Some(include_bytes!(concat!("../sounds/f/", $name, ".wav"))),
                )*
                _ => None,
            }
        }
    };
}
clips!("xp", "rio", "bounty", "lotus", "cura", "tp", "buyback", "ult", "stack");

// Último erro de áudio, mostrado na tela (no Windows não há console para ver).
static AUDIO_ERR: Mutex<Option<String>> = Mutex::new(None);

fn audio_error(msg: String) {
    eprintln!("{msg}");
    if let Ok(mut e) = AUDIO_ERR.lock() {
        *e = Some(msg);
    }
}

// Uma thread de áudio com fila: os avisos tocam em sequência, sem se sobrepor.
fn speak(alerts: Vec<(&'static str, &'static str)>, voice_female: bool) {
    static AUDIO: OnceLock<mpsc::Sender<&'static [u8]>> = OnceLock::new();
    let tx = AUDIO.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<&'static [u8]>();
        thread::spawn(move || {
            let sink = match rodio::DeviceSinkBuilder::open_default_sink() {
                Ok(s) => s,
                Err(e) => return audio_error(format!("Som: sem saída de áudio ({e})")),
            };
            let player = rodio::Player::connect_new(sink.mixer());
            for bytes in rx {
                match rodio::Decoder::new(std::io::Cursor::new(bytes)) {
                    Ok(src) => player.append(src),
                    Err(e) => audio_error(format!("Som: áudio inválido ({e})")),
                }
            }
        });
        tx
    });
    for (clip, _) in alerts {
        if let Some(bytes) = clip_bytes(clip, voice_female) {
            // A thread de áudio só termina se não abriu a saída de som.
            if tx.send(bytes).is_err() {
                audio_error("Som: sem saída de áudio. Confira o dispositivo e reabra o app.".to_string());
                break;
            }
        }
    }
}

impl DotaOverlayApp {
    fn new(state: Arc<Mutex<GameState>>, gsi_msg: Option<String>) -> Self {
        Self {
            state,
            settings: Settings::load(),
            window_mode_applied: false,
            sent_size: egui::Vec2::ZERO,
            last_clock: None,
            last_heal_alert: NEVER,
            hero_alerts: HeroAlerts::default(),
            roshan_deaths: Vec::new(),
            seen_match: String::new(),
            mode_check_until: None,
            gsi_installed: is_gsi_installed(),
            gsi_msg,
            audio_msg: None,
            scroll_to_explain: false,
        }
    }

    /// Overlay: transparente, sem decoração, sempre no topo.
    /// Janela: com decoração, nível normal e redimensionável.
    fn apply_window_mode(&self, ctx: &egui::Context) {
        let wm = self.settings.window_mode;
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(wm));
        ctx.send_viewport_cmd(egui::ViewportCommand::Transparent(!wm));
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if wm {
            egui::WindowLevel::Normal
        } else {
            egui::WindowLevel::AlwaysOnTop
        }));
        if wm {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(WINDOW_W, WINDOW_H)));
        }
    }

    /// Modo janela: detalhes do herói, timers com tempo absoluto, Roshan e explicações.
    fn window_details(&mut self, ui: &mut egui::Ui, gs: &GameState, playing: bool, clock: i32) {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            section_header(ui, "Preferências");
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    switch(ui, &mut self.settings.sound, "Som");
                    switch(ui, &mut self.settings.voice_female, "Voz feminina");
                    switch(ui, &mut self.settings.stack, "Aviso de stack");
                    // Toca mesmo com o som desligado: é para conferir a saída de áudio.
                    if ui.button("Testar som").clicked() {
                        self.audio_msg = None;
                        speak(vec![("rio", "")], self.settings.voice_female);
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Tamanho do overlay").color(egui::Color32::from_rgb(220, 226, 238)));
                    ui.add(
                        egui::Slider::new(&mut self.settings.scale, 0.7..=1.6)
                            .step_by(0.1)
                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                    );
                });
            });

            section_header(ui, "Herói");
            card(ui, |ui| {
                if !playing {
                    ui.label(egui::RichText::new("Sem partida em jogo.").color(MUTED));
                    return;
                }
                // Barra de vida larga com o número dentro; borda vermelha quando crítica.
                let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 24.0), egui::Sense::hover());
                let p = ui.painter();
                p.rect_filled(rect, egui::Rounding::same(8.0), egui::Color32::from_rgb(28, 33, 46));
                let frac = gs.hp_percent.clamp(0, 100) as f32 / 100.0;
                if frac > 0.0 {
                    let fill = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * frac, rect.height()));
                    p.rect_filled(fill, egui::Rounding::same(8.0), hp_color(gs.hp_percent).gamma_multiply(0.85));
                }
                if gs.hp_percent <= LOW_HP_MAX {
                    p.rect_stroke(rect, egui::Rounding::same(8.0), egui::Stroke::new(1.5_f32, BAD));
                }
                p.text(
                    rect.left_center() + egui::vec2(10.0, 0.0),
                    egui::Align2::LEFT_CENTER,
                    format!("Vida {}%", gs.hp_percent),
                    egui::FontId::proportional(13.0),
                    egui::Color32::WHITE,
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    pill(ui, &format!("Ouro {}", gs.gold), GOLD);
                    if gs.alive { pill(ui, "Vivo", GOOD) } else { pill(ui, "Morto", BAD) }
                    match gs.has_tp {
                        Some(false) => pill(ui, "Sem TP", BAD),
                        Some(true) => pill(ui, "TP ok", GOOD),
                        None => {}
                    }
                    match gs.buyback_ready {
                        Some(true) => pill(ui, "Buyback", GOOD),
                        Some(false) => pill(ui, "Sem buyback", MUTED),
                        None => {}
                    }
                    match gs.ult_cooldown {
                        Some(0) => pill(ui, "Ultimate pronta", GOOD),
                        Some(cd) => pill(ui, &format!("Ultimate {cd}s"), MUTED),
                        None => {}
                    }
                });
            });

            section_header(ui, "Timers");
            let lotus = lotus_interval(gs.turbo);
            let rows: [(&str, egui::Color32, i32, i32); 4] = [
                ("Runa do rio", BLUE, RIVER, RIVER),
                ("Bounty", GOLD, 0, BOUNTY),
                ("Lotus", PURPLE, lotus, lotus),
                ("XP", GOOD, XP, XP),
            ];
            ui.columns(4, |cols| {
                for (ui, (name, color, first, iv)) in cols.iter_mut().zip(rows) {
                    card(ui, |ui| {
                        let secs = next_spawn(clock, first, iv);
                        ui.label(egui::RichText::new(name).size(12.0).color(color));
                        ui.label(egui::RichText::new(fmt_time(secs)).size(24.0).strong().monospace().color(urgency_color(secs)));
                        ui.label(egui::RichText::new(format!("às {}", fmt_time(clock + secs))).size(11.0).color(MUTED));
                        // Antes do primeiro spawn a barra conta desde o início da partida.
                        let span = if clock < first { first.max(1) } else { iv };
                        progress(ui, 1.0 - secs as f32 / span as f32, color);
                    });
                }
            });

            if let Some(&death) = self.roshan_deaths.last() {
                section_header(ui, "Roshan");
                card(ui, |ui| {
                    let (min_r, max_r) = roshan_window(self.roshan_deaths.len(), gs.turbo);
                    let (left_min, left_max) = (death + min_r - clock, death + max_r - clock);
                    let (status, color) = if left_max <= 0 {
                        ("Vivo".to_string(), GOOD)
                    } else if left_min <= 0 {
                        (format!("Pode estar vivo · certeza em {}", fmt_time(left_max)), GOLD)
                    } else {
                        (format!("Respawn em {}–{}", fmt_time(left_min), fmt_time(left_max)), egui::Color32::WHITE)
                    };
                    ui.label(egui::RichText::new(status).size(16.0).strong().color(color));
                    let deaths = self.roshan_deaths.iter().map(|d| fmt_time(*d)).collect::<Vec<_>>().join(" · ");
                    ui.label(egui::RichText::new(format!("Mortes: {deaths}")).size(11.0).color(MUTED));
                });
            }

            ui.add_space(10.0);
            let scroll = self.scroll_to_explain;
            let explain = egui::CollapsingHeader::new(egui::RichText::new("COMO FUNCIONA").size(11.0).strong().color(MUTED))
                .default_open(false)
                .show(ui, |ui| {
                    card(ui, |ui| {
                        for &line in EXPLAIN {
                            ui.label(egui::RichText::new(line).size(14.0).color(egui::Color32::from_rgb(190, 198, 214)));
                        }
                    });
                    // Fica abaixo da área visível: rola até o fim enquanto abre.
                    if scroll {
                        ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                    }
                });
            if explain.header_response.clicked() {
                self.scroll_to_explain = true;
            } else if explain.openness >= 1.0 || explain.openness <= 0.0 {
                self.scroll_to_explain = false;
            }
        });
    }
}

impl eframe::App for DotaOverlayApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(250));
        let old_settings = self.settings;

        // Escala só no overlay compacto; o modo janela fica em 100%.
        let zoom = if self.settings.window_mode { 1.0 } else { self.settings.scale.clamp(0.5, 2.0) };
        if (ctx.zoom_factor() - zoom).abs() > 0.001 {
            ctx.set_zoom_factor(zoom);
            self.sent_size = egui::Vec2::ZERO; // pede o tamanho de novo com a escala nova
        }

        // Troca de modo (overlay ↔ janela) muda decoração/nível da janela.
        if self.settings.window_mode != self.window_mode_applied {
            self.window_mode_applied = self.settings.window_mode;
            self.sent_size = egui::Vec2::ZERO;
            self.apply_window_mode(ctx);
        }

        // O X11 ignora o "sempre no topo" pedido antes de a janela aparecer; repete no início.
        if !self.settings.window_mode && ctx.cumulative_pass_nr() < 10 {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }

        // Guarda a posição para reabrir no mesmo lugar.
        // Multiplica pelo zoom: a janela reabre sem ele, e a posição precisa bater.
        if let Some(r) = ctx.input(|i| i.viewport().outer_rect) {
            let z = ctx.zoom_factor();
            self.settings.pos = Some([r.min.x * z, r.min.y * z]);
        }

        let mut gs = self.state.lock().map(|g| g.clone()).unwrap_or_default();
        gs.turbo = self.settings.turbo;
        let clock = gs.clock_time;
        let connected = gs.connected();
        let playing = connected && gs.in_game;
        let low_hp = playing && gs.alive && (1..=LOW_HP_MAX).contains(&gs.hp_percent);

        // Partida nova: destaca o botão de modo, que o GSI não informa.
        if !gs.matchid.is_empty() && gs.matchid != "0" && gs.matchid != self.seen_match {
            self.seen_match = gs.matchid.clone();
            self.mode_check_until = Some(Instant::now() + MODE_CHECK);
        }
        let check_mode = self.mode_check_until.is_some_and(|t| Instant::now() < t);

        let prev = self.last_clock.replace(clock).unwrap_or(clock);
        if clock < prev - 30 {
            // Relógio voltou: partida nova.
            self.roshan_deaths.clear();
            self.last_heal_alert = NEVER;
            self.hero_alerts = HeroAlerts::default();
        }
        if playing {
            let mut alerts = rune_alerts(prev, clock, gs.turbo);
            if self.settings.stack {
                alerts.extend(stack_alert(prev, clock));
            }
            alerts.extend(self.hero_alerts.check(&gs));
            if low_hp && clock - self.last_heal_alert >= HEAL_ALERT_SECS {
                self.last_heal_alert = clock;
                alerts.insert(0, ("cura", "Cura"));
            }
            if self.settings.sound && !alerts.is_empty() {
                speak(alerts, self.settings.voice_female);
            }
        }
        // Dados de itens chegando = a cfg nova já está em uso.
        if gs.has_tp.is_some() {
            self.gsi_msg = None;
        }

        let panel_frame = if self.settings.window_mode {
            egui::Frame::none().fill(WINDOW_BG).inner_margin(egui::vec2(16.0, 12.0))
        } else {
            egui::Frame::none()
                .fill(egui::Color32::from_rgba_unmultiplied(10, 14, 22, 220))
                .rounding(8.0)
                .inner_margin(6.0)
                .stroke(egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(0, 195, 255)))
        };

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0, 2.0);
                // Arrasta por qualquer ponto. click_and_drag só inicia depois de mover;
                // com drag() puro o arrasto começava ao apertar e engolia os cliques.
                // No modo janela a barra de título já arrasta; o arrasto aqui brigaria com o scroll.
                ui.style_mut().interaction.selectable_labels = false;
                if !self.settings.window_mode
                    && ui.interact(ui.max_rect(), ui.id().with("drag"), egui::Sense::click_and_drag()).drag_started()
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if let Some(e) = AUDIO_ERR.lock().ok().and_then(|mut e| e.take()) {
                    self.audio_msg = Some(e);
                }
                if let Some(msg) = &self.audio_msg {
                    ui.colored_label(egui::Color32::YELLOW, msg);
                }
                if !self.gsi_installed || self.gsi_msg.is_some() {
                    ui.horizontal(|ui| {
                        if !self.gsi_installed && ui.button("Instalar GSI").clicked() {
                            match install_gsi() {
                                Ok(path) => {
                                    self.gsi_installed = true;
                                    self.gsi_msg = Some(format!("GSI instalado em {}! Reabra o Dota.", path.display()));
                                }
                                Err(e) => self.gsi_msg = Some(e),
                            }
                        }
                        if let Some(msg) = &self.gsi_msg {
                            ui.colored_label(egui::Color32::YELLOW, msg);
                        }
                    });
                }

                // Linha 1: Status, Relógio, Modo, Roshan, Janela
                let header = ui.horizontal(|ui| {
                    let status_color = if connected { GOOD } else { GOLD };
                    ui.colored_label(status_color, if connected { "⏺" } else { "○" });
                    ui.colored_label(ACCENT, fmt_time(clock));
                    let mode = if gs.turbo { "TURBO" } else { "NORMAL" };
                    let mode_btn = if check_mode {
                        egui::Button::new(egui::RichText::new(format!("{mode}?")).color(egui::Color32::BLACK).strong()).fill(GOLD)
                    } else {
                        egui::Button::new(egui::RichText::new(mode).color(ACCENT))
                    };
                    if ui.add(mode_btn).on_hover_text("Modo da partida: clique para trocar").clicked() {
                        self.settings.turbo = !self.settings.turbo;
                        self.mode_check_until = None;
                    }
                    ui.separator();
                    let rosh = ui
                        .button("Roshan")
                        .on_hover_text("Clique: Roshan morreu\nBotão direito: desfazer");
                    if rosh.clicked() {
                        self.roshan_deaths.push(clock);
                    }
                    if rosh.secondary_clicked() {
                        self.roshan_deaths.pop();
                    }
                    if let Some(&death) = self.roshan_deaths.last() {
                        let (min_r, max_r) = roshan_window(self.roshan_deaths.len(), gs.turbo);
                        let left_min = (death + min_r) - clock;
                        let left_max = (death + max_r) - clock;
                        if left_max <= 0 {
                            ui.colored_label(GOOD, "VIVO");
                        } else if left_min <= 0 {
                            ui.colored_label(GOLD, fmt_time(left_max));
                        } else {
                            ui.label(format!("{}-{}", fmt_time(left_min), fmt_time(left_max)));
                        }
                    }
                    if playing {
                        let green = egui::Color32::from_rgb(0, 255, 160);
                        if gs.has_tp == Some(false) {
                            ui.colored_label(egui::Color32::from_rgb(255, 70, 90), "SEM TP");
                        }
                        if gs.buyback_ready == Some(true) {
                            ui.colored_label(green, "BB");
                        }
                        if gs.ult_cooldown == Some(0) {
                            ui.colored_label(green, "ULT");
                        }
                    }
                    if low_hp {
                        ui.colored_label(egui::Color32::from_rgb(255, 60, 80), format!("❤ {}%", gs.hp_percent));
                    }
                    // Preferências ficam só no modo janela, para o overlay ficar enxuto.
                    if ui
                        .button(if self.settings.window_mode { "◧ Overlay" } else { "◨ Janela" })
                        .on_hover_text(if self.settings.window_mode {
                            "Voltar ao overlay compacto"
                        } else {
                            "Abrir janela maior, com preferências, mais informação e explicações"
                        })
                        .clicked()
                    {
                        self.settings.window_mode = !self.settings.window_mode;
                    }
                });
                ui.separator();

                // Linha 2: Timers horizontais compactos (só no overlay; o modo janela tem o grid).
                let mut row2_right = 0.0_f32;
                if !self.settings.window_mode {
                    let chip = |ui: &mut egui::Ui, label: &str, secs: i32| {
                        ui.colored_label(urgency_color(secs), format!("{label} {}", fmt_time(secs)));
                    };

                    row2_right = ui.horizontal(|ui| {
                        chip(ui, "Rio", next_spawn(clock, RIVER, RIVER));
                        ui.separator();
                        chip(ui, "Bounty", next_spawn(clock, 0, BOUNTY));
                        ui.separator();
                        chip(ui, "Lotus", next_spawn(clock, lotus_interval(gs.turbo), lotus_interval(gs.turbo)));
                    })
                    .response
                    .rect
                    .right();
                }

                if self.settings.window_mode {
                    self.window_details(ui, &gs, playing, clock);
                } else {
                    // Ajusta a janela ao conteúdo: largura pelas duas linhas de timers
                    // (mudam com Roshan, TP, BB...), altura pela linha do GSI que aparece e some.
                    let size = egui::vec2(
                        (header.response.rect.right().max(row2_right) + 8.0).ceil(),
                        (ui.cursor().top() + 6.0).ceil(),
                    );
                    // Só pede quando o conteúdo muda. Comparar com o tamanho real brigava com o
                    // Windows, que redimensiona a janela ao passar para um monitor de outra escala.
                    if (size - self.sent_size).length() > 1.0 {
                        self.sent_size = size;
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                    }
                }
            });

        if self.settings != old_settings {
            if let Err(e) = self.settings.save() {
                self.gsi_msg = Some(format!("Preferências não salvas: {e}"));
            }
        }
    }
}

fn main() -> eframe::Result<()> {
    // O Wayland não permite "sempre no topo"; via XWayland funciona.
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some() {
        std::env::remove_var("WAYLAND_DISPLAY");
    }

    let state = Arc::new(Mutex::new(GameState::default()));
    let gsi_msg = start_gsi_server(state.clone())
        .err()
        .map(|e| format!("Porta 4000 indisponível: {e}"));

    let mut viewport = egui::ViewportBuilder::default();
    // shortcut: se o monitor mudar, a posição salva pode cair fora da tela; apague "pos" no json.
    if let Some(pos) = Settings::load().pos {
        viewport = viewport.with_position(pos);
    }
    let options = eframe::NativeOptions {
        viewport: viewport
            .with_inner_size([WIDTH, 62.0])
            .with_always_on_top()
            .with_decorations(false)
            .with_transparent(true),
        ..Default::default()
    };

    eframe::run_native(
        "Dota 2 Overlay",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_visuals(gamer_visuals());
            Ok(Box::new(DotaOverlayApp::new(state, gsi_msg)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clips(prev: i32, clock: i32) -> Vec<&'static str> {
        rune_alerts(prev, clock, false).into_iter().map(|a| a.0).collect()
    }

    #[test]
    fn spawns() {
        assert_eq!(next_spawn(-30, 0, BOUNTY), 30);
        assert_eq!(next_spawn(-30, RIVER, RIVER), 150);
        assert_eq!(next_spawn(0, 0, BOUNTY), 0);
        assert_eq!(next_spawn(1, 0, BOUNTY), 239);
        assert_eq!(next_spawn(420, XP, XP), 0);
    }

    #[test]
    fn alerts() {
        assert_eq!(clips(-11, -10), ["bounty"]);
        assert_eq!(clips(229, 230), ["rio", "bounty"]); // simultâneos
        assert_eq!(clips(109, 112), ["rio"]); // pulou o segundo exato
        assert!(clips(110, 111).is_empty()); // não repete
        assert!(clips(110, 110).is_empty());
    }

    #[test]
    fn embedded_clips_decode() {
        for &clip in CLIPS {
            for female in [false, true] {
                let bytes = clip_bytes(clip, female).unwrap();
                assert!(rodio::Decoder::new(std::io::Cursor::new(bytes)).is_ok(), "{clip} female={female}");
            }
        }
        assert!(clip_bytes("nada", false).is_none());
    }

    #[test]
    fn steam_libraries() {
        let linux = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"/home/x/.local/share/Steam\"\n\t\t\"label\"\t\t\"\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"/mnt/jogos/SteamLibrary\"\n";
        assert_eq!(library_paths(linux), [PathBuf::from("/home/x/.local/share/Steam"), PathBuf::from("/mnt/jogos/SteamLibrary")]);
        let windows = r#"		"path"		"E:\\Jogos\\SteamLibrary""#;
        assert_eq!(library_paths(windows), [PathBuf::from(r"E:\Jogos\SteamLibrary")]);
        assert!(library_paths("").is_empty());
        let reg = "\r\nHKEY_CURRENT_USER\\Software\\Valve\\Steam\r\n    SteamPath    REG_SZ    c:/program files (x86)/steam\r\n";
        assert_eq!(parse_reg_sz(reg).as_deref(), Some("c:/program files (x86)/steam"));
        assert_eq!(parse_reg_sz("ERRO: nada"), None);
    }

    #[test]
    fn settings() {
        let s = Settings { turbo: false, sound: true, stack: false, voice_female: false, window_mode: false, pos: Some([120.0, 40.0]), scale: 1.3 };
        let roundtrip = serde_json::from_slice::<Settings>(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(roundtrip.sound);
        assert!(!roundtrip.stack);
        assert!(!roundtrip.turbo);
        assert_eq!(roundtrip.pos, Some([120.0, 40.0]));
        assert_eq!(roundtrip.scale, 1.3);
        // Config antiga, sem "scale", abre em 100%.
        assert_eq!(serde_json::from_str::<Settings>(r#"{"sound":false}"#).unwrap().scale, 1.0);
        // Arquivo antigo com turbo ainda carrega.
        assert!(!serde_json::from_str::<Settings>(r#"{"turbo":false,"sound":true,"stack":false,"voice_female":false,"window_mode":false}"#).unwrap().sound == false);
        assert!(serde_json::from_str::<Settings>(r#"{"sound":false}"#).unwrap().stack);
    }

    #[test]
    fn stack() {
        assert!(stack_alert(44, 45).is_none()); // camps ainda não nasceram
        assert!(stack_alert(104, 105).is_some());
        assert!(stack_alert(105, 106).is_none()); // não repete
        assert!(stack_alert(103, 107).is_some()); // pulou o segundo exato
        assert!(stack_alert(100, 118).is_none()); // tarde demais
        assert!(stack_alert(884, 885).is_some()); // 14:45, o último
        assert!(stack_alert(944, 945).is_none());
    }

    #[test]
    fn lotus_turbo() {
        assert_eq!(rune_alerts(79, 80, true), [("lotus", "Lotus")]);
        assert!(rune_alerts(79, 80, false).is_empty());
    }

    #[test]
    fn gsi_fields() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(has_tp(&v(r#"{"teleport0":{"name":"empty"}}"#)), Some(false));
        assert_eq!(has_tp(&v(r#"{"teleport0":{"name":"item_tpscroll"}}"#)), Some(true));
        assert_eq!(has_tp(&v(r#"{"teleport0":{"name":"empty"},"slot1":{"name":"item_travel_boots_2"}}"#)), Some(true));
        assert_eq!(has_tp(&v(r#"{"teleport0":{"name":"empty"},"backpack0":{"name":"item_travel_boots_2"}}"#)), Some(true));
        assert_eq!(has_tp(&v(r#"{"team2":{"player0":{}}}"#)), None); // assistindo
        assert_eq!(has_tp(&Value::Null), None);
        let ult = |lvl| v(&format!(r#"{{"ability0":{{"ultimate":false,"level":4,"cooldown":3}},"ability3":{{"ultimate":true,"passive":false,"level":{lvl},"cooldown":42}}}}"#));
        assert_eq!(ult_cooldown(&ult(1)), Some(42));
        assert_eq!(ult_cooldown(&ult(0)), None);
    }

    #[test]
    fn hero_alerts() {
        let mut h = HeroAlerts::default();
        let mut at = |clock_time, tp, bb, ult| {
            let gs = GameState { clock_time, has_tp: Some(tp), buyback_ready: Some(bb), ult_cooldown: Some(ult), ..Default::default() };
            h.check(&gs).into_iter().map(|a| a.0).collect::<Vec<_>>()
        };
        assert!(at(590, true, true, 0).is_empty());
        assert_eq!(at(600, false, true, 60), ["tp", "buyback"]);
        assert!(at(601, false, false, 59).is_empty());
        assert_eq!(at(660, false, true, 0), ["ult"]); // buyback oscilando não repete
        assert_eq!(at(720, false, true, 5), ["tp"]);
        assert!(at(725, true, true, 0).is_empty()); // ultimate de cooldown curto
    }

    #[test]
    fn tp_start() {
        let sem_tp = |turbo, clock_time| {
            let gs = GameState { clock_time, turbo, has_tp: Some(false), ..Default::default() };
            HeroAlerts::default().check(&gs).into_iter().map(|a| a.0).collect::<Vec<_>>()
        };
        assert!(sem_tp(true, 239).is_empty());
        assert_eq!(sem_tp(true, 240), ["tp"]);
        assert!(sem_tp(false, 299).is_empty());
        assert_eq!(sem_tp(false, 300), ["tp"]);
    }

    #[test]
    fn roshan() {
        assert_eq!(roshan_window(1, false), (480, 660));
        assert_eq!(roshan_window(9, false), (300, 480));
        assert_eq!(roshan_window(1, true), (240, 330));
        assert_eq!(roshan_window(4, true), (150, 240));
    }
}
