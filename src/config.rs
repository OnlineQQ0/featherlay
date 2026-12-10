use std::fs;
use std::path::PathBuf;

use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{
    FOLDERID_RoamingAppData, FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};

const DEFAULT_CONFIG: &str = "\
# Featherlay. Всё это можно менять в меню оверлея: Alt+Z → Настройки.
# Горячие клавиши: Ctrl, Alt, Shift, Win + клавиша (A-Z, 0-9, F1-F24, PrintScreen, Insert, Home, End, PageUp, PageDown, `).

menu = Alt+Z
screenshot = Alt+F1
toggle_recording = Alt+F9
save_replay = Alt+F10
toggle_replay = Alt+Shift+F10
toggle_hud = Alt+R

# Длина буфера повтора в секундах.
replay_seconds = 60
# Частота кадров записи.
fps = 60
# Битрейт видео в Мбит/с, 0 = подобрать по разрешению.
bitrate_mbps = 0
# Записывать системный звук.
record_audio = true
# Включать буфер повтора и мониторинг при запуске.
replay_on_start = false
hud_on_start = false
# Папка для скриншотов и видео. Пусто = Видео\\Featherlay.
output_dir =
# Игры, окно которых Featherlay разворачивает без рамки (имена exe через запятую).
borderless_games =

# Мониторинг. Эти параметры меняются и из меню оверлея.
# Стиль: text (только текст), line (одна строка), column (колонка), big-fps (крупный FPS).
hud_style = column
# Угол: top-left, top-right, bottom-left, bottom-right.
hud_position = top-left
# Размер шрифта: small, medium, large.
hud_size = medium
show_fps = true
show_cpu = true
show_gpu = true
show_gpu_temperature = true
show_vram = false
show_ram = true
";

#[derive(Clone)]
pub struct Hotkey {
    pub modifiers: HOT_KEY_MODIFIERS,
    pub vk: u32,
    pub label: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HudStyle {
    Text,
    Line,
    Column,
    BigFps,
}

impl HudStyle {
    const ALL: [HudStyle; 4] = [
        HudStyle::Text,
        HudStyle::Line,
        HudStyle::Column,
        HudStyle::BigFps,
    ];

    pub fn key(self) -> &'static str {
        match self {
            HudStyle::Text => "text",
            HudStyle::Line => "line",
            HudStyle::Column => "column",
            HudStyle::BigFps => "big-fps",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            HudStyle::Text => "Только текст",
            HudStyle::Line => "Одна строка",
            HudStyle::Column => "Колонка",
            HudStyle::BigFps => "Крупный FPS",
        }
    }

    pub fn next(self) -> Self {
        cycle(&Self::ALL, self)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    const ALL: [Corner; 4] = [
        Corner::TopLeft,
        Corner::TopRight,
        Corner::BottomRight,
        Corner::BottomLeft,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Corner::TopLeft => "top-left",
            Corner::TopRight => "top-right",
            Corner::BottomLeft => "bottom-left",
            Corner::BottomRight => "bottom-right",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Corner::TopLeft => "слева сверху",
            Corner::TopRight => "справа сверху",
            Corner::BottomLeft => "слева снизу",
            Corner::BottomRight => "справа снизу",
        }
    }

    pub fn next(self) -> Self {
        cycle(&Self::ALL, self)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HudSize {
    Small,
    Medium,
    Large,
}

impl HudSize {
    const ALL: [HudSize; 3] = [HudSize::Small, HudSize::Medium, HudSize::Large];

    pub fn key(self) -> &'static str {
        match self {
            HudSize::Small => "small",
            HudSize::Medium => "medium",
            HudSize::Large => "large",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            HudSize::Small => "мелкий",
            HudSize::Medium => "средний",
            HudSize::Large => "крупный",
        }
    }

    /// Multiplier on top of the monitor's DPI scale.
    pub fn factor(self) -> f32 {
        match self {
            HudSize::Small => 1.0,
            HudSize::Medium => 1.3,
            HudSize::Large => 1.65,
        }
    }

    pub fn next(self) -> Self {
        cycle(&Self::ALL, self)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Metric {
    Fps,
    Cpu,
    Gpu,
    GpuTemperature,
    Vram,
    Ram,
}

impl Metric {
    pub const ALL: [Metric; 6] = [
        Metric::Fps,
        Metric::Cpu,
        Metric::Gpu,
        Metric::GpuTemperature,
        Metric::Vram,
        Metric::Ram,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Metric::Fps => "show_fps",
            Metric::Cpu => "show_cpu",
            Metric::Gpu => "show_gpu",
            Metric::GpuTemperature => "show_gpu_temperature",
            Metric::Vram => "show_vram",
            Metric::Ram => "show_ram",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Metric::Fps => "FPS",
            Metric::Cpu => "Загрузка CPU",
            Metric::Gpu => "Загрузка GPU",
            Metric::GpuTemperature => "Температура GPU",
            Metric::Vram => "Видеопамять",
            Metric::Ram => "Оперативная память",
        }
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|metric| *metric == self)
            .unwrap_or(0)
    }
}

fn cycle<T: Copy + PartialEq>(all: &[T], current: T) -> T {
    let index = all.iter().position(|item| *item == current).unwrap_or(0);
    all[(index + 1) % all.len()]
}

#[derive(Clone, Copy)]
pub struct HudConfig {
    pub style: HudStyle,
    pub corner: Corner,
    pub size: HudSize,
    shown: [bool; 6],
}

impl HudConfig {
    pub fn shows(&self, metric: Metric) -> bool {
        self.shown[metric.index()]
    }

    pub fn toggle(&mut self, metric: Metric) -> bool {
        let shown = &mut self.shown[metric.index()];
        *shown = !*shown;
        *shown
    }
}

pub struct Config {
    pub menu: Hotkey,
    pub screenshot: Hotkey,
    pub toggle_recording: Hotkey,
    pub save_replay: Hotkey,
    pub toggle_replay: Hotkey,
    pub toggle_hud: Hotkey,
    pub replay_seconds: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub record_audio: bool,
    pub replay_on_start: bool,
    pub hud_on_start: bool,
    /// Lowercase exe names without extension.
    pub borderless_games: Vec<String>,
    pub hud: HudConfig,
    pub output_dir: PathBuf,
    pub path: PathBuf,
    pub problems: Vec<String>,
}

impl Config {
    pub fn load() -> Config {
        let path = known_folder(&FOLDERID_RoamingAppData)
            .join("Featherlay")
            .join("config.ini");
        if !path.exists() {
            let _ = fs::create_dir_all(path.parent().unwrap());
            let _ = fs::write(&path, DEFAULT_CONFIG);
        }
        let text = fs::read_to_string(&path).unwrap_or_default();

        let mut config = Config::parse(DEFAULT_CONFIG, &mut Vec::new());
        let mut problems = Vec::new();
        config.apply(&text, &mut problems);
        config.problems = problems;
        config.path = path;
        config
    }

    fn parse(text: &str, problems: &mut Vec<String>) -> Config {
        let placeholder = Hotkey {
            modifiers: MOD_ALT,
            vk: 0,
            label: String::new(),
        };
        let mut config = Config {
            menu: placeholder.clone(),
            screenshot: placeholder.clone(),
            toggle_recording: placeholder.clone(),
            save_replay: placeholder.clone(),
            toggle_replay: placeholder.clone(),
            toggle_hud: placeholder,
            replay_seconds: 60,
            fps: 60,
            bitrate_mbps: 0,
            record_audio: true,
            replay_on_start: false,
            hud_on_start: false,
            borderless_games: Vec::new(),
            hud: HudConfig {
                style: HudStyle::Column,
                corner: Corner::TopLeft,
                size: HudSize::Medium,
                shown: [true; 6],
            },
            output_dir: known_folder(&FOLDERID_Videos).join("Featherlay"),
            path: PathBuf::new(),
            problems: Vec::new(),
        };
        config.apply(text, problems);
        config
    }

    fn apply(&mut self, text: &str, problems: &mut Vec<String>) {
        // Notepad and PowerShell may save UTF-8 with a byte order mark.
        let text = text.trim_start_matches('\u{feff}');
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                problems.push(format!("Непонятная строка в config.ini: {line}"));
                continue;
            };
            let (key, value) = (key.trim(), value.trim());

            let hotkey_slot = match key {
                "menu" => Some(&mut self.menu),
                "screenshot" => Some(&mut self.screenshot),
                "toggle_recording" => Some(&mut self.toggle_recording),
                "save_replay" => Some(&mut self.save_replay),
                "toggle_replay" => Some(&mut self.toggle_replay),
                "toggle_hud" => Some(&mut self.toggle_hud),
                _ => None,
            };
            if let Some(slot) = hotkey_slot {
                match parse_hotkey(value) {
                    Some(hotkey) => *slot = hotkey,
                    None => problems.push(format!(
                        "Не удалось разобрать сочетание «{value}» для {key}"
                    )),
                }
                continue;
            }

            if let Some(metric) = Metric::ALL.into_iter().find(|metric| metric.key() == key) {
                match parse_bool(value) {
                    Some(shown) => self.hud.shown[metric.index()] = shown,
                    None => problems.push(format!("Неверное значение «{value}» для {key}")),
                }
                continue;
            }

            let parsed = match key {
                "hud_style" => HudStyle::ALL
                    .into_iter()
                    .find(|style| style.key() == value)
                    .map(|style| self.hud.style = style)
                    .is_some(),
                "hud_position" => Corner::ALL
                    .into_iter()
                    .find(|corner| corner.key() == value)
                    .map(|corner| self.hud.corner = corner)
                    .is_some(),
                "hud_size" => HudSize::ALL
                    .into_iter()
                    .find(|size| size.key() == value)
                    .map(|size| self.hud.size = size)
                    .is_some(),
                "replay_seconds" => value
                    .parse()
                    .map(|v: u32| self.replay_seconds = v.clamp(10, 1200))
                    .is_ok(),
                "fps" => value
                    .parse()
                    .map(|v: u32| self.fps = v.clamp(15, 120))
                    .is_ok(),
                "bitrate_mbps" => value
                    .parse()
                    .map(|v: u32| self.bitrate_mbps = v.min(200))
                    .is_ok(),
                "record_audio" => parse_bool(value).map(|v| self.record_audio = v).is_some(),
                "replay_on_start" => parse_bool(value)
                    .map(|v| self.replay_on_start = v)
                    .is_some(),
                "hud_on_start" => parse_bool(value).map(|v| self.hud_on_start = v).is_some(),
                "borderless_games" => {
                    self.borderless_games = value
                        .split(',')
                        .map(|game| game.trim().to_lowercase())
                        .filter(|game| !game.is_empty())
                        .collect();
                    true
                }
                "output_dir" => {
                    if !value.is_empty() {
                        self.output_dir = PathBuf::from(value);
                    }
                    true
                }
                _ => {
                    problems.push(format!("Неизвестный параметр в config.ini: {key}"));
                    true
                }
            };
            if !parsed {
                problems.push(format!("Неверное значение «{value}» для {key}"));
            }
        }
    }
}

impl Config {
    /// Writes one setting back to config.ini, keeping the user's comments and ordering.
    pub fn save_setting(&self, key: &str, value: &str) {
        let text = fs::read_to_string(&self.path).unwrap_or_else(|_| DEFAULT_CONFIG.to_string());
        if let Err(error) = fs::write(&self.path, set_value(&text, key, value)) {
            crate::notify::log(&format!("Не удалось сохранить {key} в config.ini: {error}"));
        }
    }
}

fn set_value(text: &str, key: &str, value: &str) -> String {
    let text = text.trim_start_matches('\u{feff}');
    let mut replaced = false;
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| {
            let is_target = line
                .split_once('=')
                .is_some_and(|(name, _)| name.trim() == key)
                && !line.trim_start().starts_with('#');
            if is_target && !replaced {
                replaced = true;
                format!("{key} = {value}")
            } else {
                line.to_string()
            }
        })
        .collect();
    if !replaced {
        lines.push(format!("{key} = {value}"));
    }
    lines.join("\n") + "\n"
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Some(true),
        "false" | "no" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// A hotkey from a key press caught in the menu. `None` for keys the config format cannot
/// spell, or for a bare letter or digit, which would fire while typing in a game chat.
pub fn hotkey_from_press(modifiers: HOT_KEY_MODIFIERS, vk: u32) -> Option<Hotkey> {
    let key = key_name(vk)?;
    if modifiers.0 & !MOD_NOREPEAT.0 == 0 && key.len() == 1 {
        return None;
    }
    let mut parts = Vec::new();
    for (flag, name) in [
        (MOD_CONTROL, "Ctrl"),
        (MOD_ALT, "Alt"),
        (MOD_SHIFT, "Shift"),
        (MOD_WIN, "Win"),
    ] {
        if modifiers.0 & flag.0 != 0 {
            parts.push(name.to_string());
        }
    }
    parts.push(key);
    parse_hotkey(&parts.join("+"))
}

fn key_name(vk: u32) -> Option<String> {
    let code = u8::try_from(vk).ok()?;
    if code.is_ascii_uppercase() || code.is_ascii_digit() {
        return Some((code as char).to_string());
    }
    if (VK_F1.0 as u32..=VK_F24.0 as u32).contains(&vk) {
        return Some(format!("F{}", vk - VK_F1.0 as u32 + 1));
    }
    let name = match VIRTUAL_KEY(vk as u16) {
        VK_OEM_3 => "`",
        VK_SNAPSHOT => "PrintScreen",
        VK_INSERT => "Insert",
        VK_HOME => "Home",
        VK_END => "End",
        VK_PRIOR => "PageUp",
        VK_NEXT => "PageDown",
        VK_PAUSE => "Pause",
        _ => return None,
    };
    Some(name.to_string())
}

fn parse_hotkey(text: &str) -> Option<Hotkey> {
    let mut modifiers = MOD_NOREPEAT;
    let mut vk = None;
    let mut parts = Vec::new();
    for part in text.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "alt" => {
                modifiers |= MOD_ALT;
                parts.push("Alt".to_string());
            }
            "ctrl" | "control" => {
                modifiers |= MOD_CONTROL;
                parts.push("Ctrl".to_string());
            }
            "shift" => {
                modifiers |= MOD_SHIFT;
                parts.push("Shift".to_string());
            }
            "win" => {
                modifiers |= MOD_WIN;
                parts.push("Win".to_string());
            }
            key => {
                if vk.is_some() {
                    return None;
                }
                vk = Some(parse_key(key)?);
                parts.push(if key.len() == 1 {
                    key.to_ascii_uppercase()
                } else {
                    capitalize(key)
                });
            }
        }
    }
    Some(Hotkey {
        modifiers,
        vk: vk?,
        label: parts.join("+"),
    })
}

fn parse_key(key: &str) -> Option<u32> {
    if let [c] = key.as_bytes() {
        let c = c.to_ascii_uppercase();
        if c.is_ascii_alphanumeric() {
            return Some(c as u32);
        }
        if c == b'`' {
            return Some(VK_OEM_3.0 as u32);
        }
    }
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(VK_F1.0 as u32 + n - 1);
        }
    }
    let vk = match key {
        "printscreen" | "prtsc" => VK_SNAPSHOT,
        "insert" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "pause" => VK_PAUSE,
        _ => return None,
    };
    Some(vk.0 as u32)
}

fn capitalize(word: &str) -> String {
    match word {
        "printscreen" | "prtsc" => "PrintScreen".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        _ => {
            let mut chars = word.chars();
            chars
                .next()
                .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        }
    }
}

pub fn known_folder(id: &windows::core::GUID) -> PathBuf {
    unsafe {
        let Ok(raw) = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) else {
            return std::env::temp_dir();
        };
        let path = PathBuf::from(raw.to_string().unwrap_or_default());
        windows::Win32::System::Com::CoTaskMemFree(Some(raw.0 as _));
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hotkeys_with_modifiers() {
        let hotkey = parse_hotkey("ctrl + alt + f10").unwrap();
        assert_eq!(hotkey.label, "Ctrl+Alt+F10");
        assert_eq!(hotkey.vk, VK_F10.0 as u32);
        assert_eq!(hotkey.modifiers, MOD_NOREPEAT | MOD_CONTROL | MOD_ALT);
    }

    #[test]
    fn rejects_two_keys_in_one_hotkey() {
        assert!(parse_hotkey("Alt+Z+X").is_none());
    }

    #[test]
    fn set_value_replaces_line_and_keeps_comments() {
        let text = "# comment\nhud_style = column\nshow_fps = true\n";
        assert_eq!(
            set_value(text, "hud_style", "line"),
            "# comment\nhud_style = line\nshow_fps = true\n"
        );
        assert_eq!(
            set_value(text, "show_ram", "false"),
            "# comment\nhud_style = column\nshow_fps = true\nshow_ram = false\n"
        );
    }

    #[test]
    fn parses_hud_settings() {
        let mut problems = Vec::new();
        let config = Config::parse(
            "hud_style = big-fps\nhud_position = bottom-right\nshow_vram = false",
            &mut problems,
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config.hud.style, HudStyle::BigFps);
        assert_eq!(config.hud.corner, Corner::BottomRight);
        assert!(!config.hud.shows(Metric::Vram));
        assert!(config.hud.shows(Metric::Fps));
    }

    #[test]
    fn builds_hotkeys_from_key_presses() {
        let hotkey = hotkey_from_press(MOD_ALT | MOD_SHIFT, VK_F10.0 as u32).expect("hotkey");
        assert_eq!(hotkey.label, "Alt+Shift+F10");
        assert_eq!(hotkey.vk, VK_F10.0 as u32);
        assert_eq!(
            hotkey_from_press(MOD_CONTROL, 'Z' as u32)
                .expect("hotkey")
                .label,
            "Ctrl+Z"
        );
        assert_eq!(
            hotkey_from_press(HOT_KEY_MODIFIERS(0), VK_F9.0 as u32)
                .expect("hotkey")
                .label,
            "F9"
        );
        assert!(hotkey_from_press(HOT_KEY_MODIFIERS(0), 'Z' as u32).is_none());
        assert!(hotkey_from_press(MOD_ALT, VK_TAB.0 as u32).is_none());
    }

    #[test]
    fn ignores_byte_order_mark() {
        let mut problems = Vec::new();
        let config = Config::parse(
            "\u{feff}menu = Ctrl+Alt+Z\nreplay_seconds = 30",
            &mut problems,
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config.menu.label, "Ctrl+Alt+Z");
        assert_eq!(config.replay_seconds, 30);
    }
}
