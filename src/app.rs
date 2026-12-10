use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{w, Result, HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{Config, Corner, Hotkey, Metric};
use crate::fps::{FpsMonitor, StartError};
use crate::hud::{self, Placement, Reading};
use crate::notify::{Notice, Notifier};
use crate::recorder::{self, Command, Settings};
use crate::stats::{Snapshot, SystemStats};
use crate::ui::{self, Canvas, Font, LayeredWindow, Painter};

pub const WM_APP_MENU_LOST: u32 = WM_APP + 2;
const HUD_TIMER: usize = 1;
const TOAST_DURATION: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Menu = 1,
    Screenshot,
    ToggleRecording,
    SaveReplay,
    ToggleReplay,
    ToggleHud,
}

const HOTKEY_ACTIONS: [Action; 6] = [
    Action::Menu,
    Action::Screenshot,
    Action::ToggleRecording,
    Action::SaveReplay,
    Action::ToggleReplay,
    Action::ToggleHud,
];

#[derive(Clone, Copy, PartialEq)]
enum MenuPage {
    Main,
    Hud,
}

#[derive(Clone, Copy, PartialEq)]
enum MenuItem {
    Screenshot,
    Recording,
    SaveReplay,
    Replay,
    Hud,
    HudSettings,
    Autostart,
    OpenFolder,
    Settings,
    Quit,
    Back,
    Style,
    Position,
    Metric(Metric),
    AllowFps,
}

const MAIN_ITEMS: [MenuItem; 10] = [
    MenuItem::Screenshot,
    MenuItem::Recording,
    MenuItem::SaveReplay,
    MenuItem::Replay,
    MenuItem::Hud,
    MenuItem::HudSettings,
    MenuItem::Autostart,
    MenuItem::OpenFolder,
    MenuItem::Settings,
    MenuItem::Quit,
];

const HUD_ITEMS: [MenuItem; 10] = [
    MenuItem::Back,
    MenuItem::Hud,
    MenuItem::Style,
    MenuItem::Position,
    MenuItem::Metric(Metric::Fps),
    MenuItem::Metric(Metric::Cpu),
    MenuItem::Metric(Metric::Gpu),
    MenuItem::Metric(Metric::GpuTemperature),
    MenuItem::Metric(Metric::Vram),
    MenuItem::Metric(Metric::Ram),
];

const MENU_WIDTH: f32 = 360.0;
const MENU_HEADER: f32 = 56.0;
const MENU_ROW: f32 = 34.0;
const MENU_NOTE: f32 = 18.0;

enum FpsState {
    Off,
    Running(FpsMonitor),
    NeedsAccess,
    Failed,
}

struct MenuState {
    page: MenuPage,
    previous_foreground: HWND,
    hover: usize,
    scale: f32,
}

struct Session {
    id: u64,
    commands: Sender<Command>,
    thread: JoinHandle<()>,
}

pub struct App {
    config: Config,
    notifier: Arc<Notifier>,
    painter: Painter,
    hud: LayeredWindow,
    menu: LayeredWindow,
    notice: LayeredWindow,
    hud_enabled: bool,
    stats: Option<SystemStats>,
    snapshot: Snapshot,
    fps: FpsState,
    menu_state: Option<MenuState>,
    session: Option<Session>,
    finished_sessions: Vec<JoinHandle<()>>,
    next_session_id: u64,
    replay_enabled: bool,
    recording_since: Option<Instant>,
    toast: Option<(String, Instant)>,
    notes: Vec<String>,
    timer_running: bool,
    last_target: HWND,
    autostart: bool,
}

impl App {
    pub fn new(config: Config, hud_hwnd: HWND, menu_hwnd: HWND, notice_hwnd: HWND) -> Result<Self> {
        let painter = Painter::new()?;
        let hud = painter.window(hud_hwnd)?;
        let menu = painter.window(menu_hwnd)?;
        let notice = painter.window(notice_hwnd)?;
        let mut app = Self {
            notifier: Arc::new(Notifier::new(hud_hwnd)),
            painter,
            hud,
            menu,
            notice,
            hud_enabled: false,
            stats: None,
            snapshot: Snapshot::default(),
            fps: FpsState::Off,
            menu_state: None,
            session: None,
            finished_sessions: Vec::new(),
            next_session_id: 1,
            replay_enabled: false,
            recording_since: None,
            toast: None,
            notes: config.problems.clone(),
            timer_running: false,
            last_target: HWND::default(),
            autostart: crate::autostart::is_enabled(),
            config,
        };

        app.register_hotkeys(hud_hwnd);
        if let Some(first_note) = app.notes.first() {
            app.show_toast(first_note.clone());
        } else {
            app.show_toast(format!(
                "Featherlay запущен — меню: {}",
                app.config.menu.label
            ));
        }
        if app.config.hud_on_start {
            app.toggle_hud();
        }
        if app.config.replay_on_start {
            app.toggle_replay();
        }
        Ok(app)
    }

    fn register_hotkeys(&mut self, hwnd: HWND) {
        for action in HOTKEY_ACTIONS {
            let hotkey = self.hotkey(action).clone();
            if unsafe { RegisterHotKey(Some(hwnd), action as i32, hotkey.modifiers, hotkey.vk) }
                .is_err()
            {
                self.notes.push(format!(
                    "{} занято другой программой (NVIDIA, Discord…) — смените в настройках",
                    hotkey.label
                ));
            }
        }
    }

    fn hotkey(&self, action: Action) -> &Hotkey {
        match action {
            Action::Menu => &self.config.menu,
            Action::Screenshot => &self.config.screenshot,
            Action::ToggleRecording => &self.config.toggle_recording,
            Action::SaveReplay => &self.config.save_replay,
            Action::ToggleReplay => &self.config.toggle_replay,
            Action::ToggleHud => &self.config.toggle_hud,
        }
    }

    pub fn on_hotkey(&mut self, id: i32) {
        let Some(action) = HOTKEY_ACTIONS
            .into_iter()
            .find(|action| *action as i32 == id)
        else {
            return;
        };
        match action {
            Action::Menu => {
                if self.menu_state.is_some() {
                    self.close_menu(true);
                } else {
                    self.open_menu();
                }
            }
            Action::Screenshot => self.take_screenshot(),
            Action::ToggleRecording => self.toggle_recording(),
            Action::SaveReplay => self.save_replay(),
            Action::ToggleReplay => self.toggle_replay(),
            Action::ToggleHud => self.toggle_hud(),
        }
    }

    pub fn on_timer(&mut self) {
        if let Some(stats) = &mut self.stats {
            self.snapshot = stats.sample();
        }
        let target = self.target_window();
        if let FpsState::Running(monitor) = &self.fps {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(target, Some(&mut pid)) };
            monitor.set_target(pid);
        }
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() > TOAST_DURATION)
        {
            self.toast = None;
        }
        self.refresh();
    }

    pub fn on_notices(&mut self) {
        for notice in self.notifier.drain() {
            match notice {
                Notice::Toast(text) => self.show_toast(text),
                Notice::SessionEnded { id, error } => {
                    if self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.id == id)
                    {
                        if let Some(session) = self.session.take() {
                            self.finished_sessions.push(session.thread);
                        }
                        self.replay_enabled = false;
                        self.recording_since = None;
                    }
                    if let Some(error) = error {
                        self.show_toast(format!("Захват остановлен: {error}"));
                    }
                }
            }
        }
        self.finished_sessions
            .retain(|thread| !thread.is_finished());
        self.refresh();
    }

    fn show_toast(&mut self, text: String) {
        crate::notify::log(&text);
        self.toast = Some((text, Instant::now()));
        self.refresh();
    }

    // ---------- capture ----------

    fn settings(&self) -> Settings {
        Settings {
            fps: self.config.fps,
            bitrate_mbps: self.config.bitrate_mbps,
            replay_seconds: self.config.replay_seconds,
            audio: self.config.record_audio,
        }
    }

    /// Sends to the running session, or starts a new one with this as its first command.
    fn send(&mut self, command: Command) {
        let command = match &self.session {
            Some(session) => match session.commands.send(command) {
                Ok(()) => return,
                Err(failed) => failed.0,
            },
            None => command,
        };
        if let Some(stale) = self.session.take() {
            self.finished_sessions.push(stale.thread);
        }
        let id = self.next_session_id;
        self.next_session_id += 1;
        let monitor = monitor_of(self.target_window());
        let (commands, thread) =
            recorder::spawn(id, monitor, self.settings(), command, self.notifier.clone());
        self.session = Some(Session {
            id,
            commands,
            thread,
        });
    }

    /// The session thread shuts itself down once it sees the channel closed, finalizing any recording.
    fn release_session_if_idle(&mut self) {
        if self.replay_enabled || self.recording_since.is_some() {
            return;
        }
        if let Some(session) = self.session.take() {
            self.finished_sessions.push(session.thread);
        }
    }

    fn toggle_replay(&mut self) {
        self.replay_enabled = !self.replay_enabled;
        if self.replay_enabled {
            self.send(Command::StartReplay);
            self.show_toast(format!(
                "Буфер повтора включён: последние {} с",
                self.config.replay_seconds
            ));
        } else {
            if let Some(session) = &self.session {
                let _ = session.commands.send(Command::StopReplay);
            }
            self.release_session_if_idle();
            self.show_toast("Буфер повтора выключен".into());
        }
    }

    fn toggle_recording(&mut self) {
        if self.recording_since.take().is_some() {
            if let Some(session) = &self.session {
                let _ = session.commands.send(Command::StopRecording);
            }
            self.release_session_if_idle();
            return;
        }
        let Some(path) = self.output_path("mp4") else {
            return;
        };
        self.recording_since = Some(Instant::now());
        self.send(Command::StartRecording(path));
        self.show_toast("Запись началась".into());
    }

    fn save_replay(&mut self) {
        if !self.replay_enabled {
            self.show_toast(format!(
                "Буфер повтора выключен — включите его ({})",
                self.config.toggle_replay.label
            ));
            return;
        }
        let Some(path) = self.output_path("mp4") else {
            return;
        };
        self.send(Command::SaveReplay(path));
    }

    fn take_screenshot(&mut self) {
        let Some(path) = self.output_path("png") else {
            return;
        };
        match &self.session {
            Some(_) => self.send(Command::Screenshot(path)),
            None => recorder::screenshot_without_session(
                monitor_of(self.target_window()),
                path,
                self.notifier.clone(),
            ),
        }
    }

    fn output_path(&mut self, extension: &str) -> Option<PathBuf> {
        if let Err(error) = std::fs::create_dir_all(&self.config.output_dir) {
            self.show_toast(format!(
                "Не удалось создать папку {}: {error}",
                self.config.output_dir.display()
            ));
            return None;
        }
        let time = unsafe { GetLocalTime() };
        let stamp = format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
        );
        let name = format!("{} {stamp}", app_name(self.target_window()));
        let mut path = self.config.output_dir.join(format!("{name}.{extension}"));
        let mut copy = 2;
        while path.exists() {
            path = self
                .config
                .output_dir
                .join(format!("{name} ({copy}).{extension}"));
            copy += 1;
        }
        Some(path)
    }

    // ---------- HUD ----------

    fn toggle_hud(&mut self) {
        self.hud_enabled = !self.hud_enabled;
        if self.hud_enabled {
            let mut stats = SystemStats::new();
            self.snapshot = stats.sample();
            self.stats = Some(stats);
        } else {
            self.stats = None;
        }
        self.sync_fps();
        self.refresh();
    }

    /// The ETW session costs a little CPU on every present, so it runs only while FPS is shown.
    fn sync_fps(&mut self) {
        let wanted = self.hud_enabled && self.config.hud.shows(Metric::Fps);
        match (&self.fps, wanted) {
            (FpsState::Off, true) => {
                self.fps = match FpsMonitor::start() {
                    Ok(monitor) => FpsState::Running(monitor),
                    Err(StartError::NeedsAdmin) => FpsState::NeedsAccess,
                    Err(StartError::Failed) => FpsState::Failed,
                };
            }
            (FpsState::Running(_) | FpsState::NeedsAccess | FpsState::Failed, false) => {
                self.fps = FpsState::Off
            }
            _ => {}
        }
    }

    /// The window whose monitor and process the overlay reports on: the game, not the menu.
    fn target_window(&mut self) -> HWND {
        if let Some(menu) = &self.menu_state {
            return menu.previous_foreground;
        }
        let foreground = unsafe { GetForegroundWindow() };
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(foreground, Some(&mut pid)) };
        if !foreground.is_invalid() && pid != unsafe { GetCurrentProcessId() } {
            self.last_target = foreground;
        }
        self.last_target
    }

    fn refresh(&mut self) {
        self.update_timer();
        if let Err(error) = self.render_hud() {
            crate::notify::log(&format!("HUD: {error}"));
        }
        if let Err(error) = self.render_notice() {
            crate::notify::log(&format!("Уведомление: {error}"));
        }
        if self.menu_state.is_some() {
            let _ = self.render_menu();
        }
    }

    fn update_timer(&mut self) {
        let needed = self.hud_enabled || self.toast.is_some() || self.recording_since.is_some();
        if needed == self.timer_running {
            return;
        }
        unsafe {
            if needed {
                SetTimer(Some(self.hud.hwnd), HUD_TIMER, 1000, None);
            } else {
                let _ = KillTimer(Some(self.hud.hwnd), HUD_TIMER);
            }
        }
        self.timer_running = needed;
    }

    fn readings(&self) -> Vec<Reading> {
        let hud = &self.config.hud;
        let snapshot = &self.snapshot;
        let dash = || "—".to_string();
        let mut readings = Vec::new();
        let mut add = |metric: Metric, label: &'static str, value: String| {
            if hud.shows(metric) {
                readings.push(Reading { label, value });
            }
        };
        let fps = match &self.fps {
            FpsState::Running(monitor) => monitor
                .current()
                .map_or_else(dash, |fps| format!("{fps:.0}")),
            FpsState::NeedsAccess | FpsState::Failed | FpsState::Off => dash(),
        };
        add(Metric::Fps, "FPS", fps);
        add(
            Metric::Cpu,
            "CPU",
            snapshot
                .cpu_percent
                .map_or_else(dash, |load| format!("{load:.0}%")),
        );
        add(
            Metric::Gpu,
            "GPU",
            snapshot
                .gpu_percent
                .map_or_else(dash, |load| format!("{load:.0}%")),
        );
        add(
            Metric::GpuTemperature,
            "TEMP",
            snapshot
                .gpu_temperature
                .map_or_else(dash, |degrees| format!("{degrees}°")),
        );
        let vram = match (snapshot.vram_used_gb, snapshot.vram_total_gb) {
            (Some(used), Some(total)) => format!("{used:.1}/{total:.0}G"),
            _ => dash(),
        };
        add(Metric::Vram, "VRAM", vram);
        add(
            Metric::Ram,
            "RAM",
            format!("{:.1}/{:.0}G", snapshot.ram_used_gb, snapshot.ram_total_gb),
        );
        readings
    }

    fn render_hud(&mut self) -> Result<()> {
        let readings = if self.hud_enabled {
            self.readings()
        } else {
            Vec::new()
        };
        if readings.is_empty() {
            hide(self.hud.hwnd);
            return Ok(());
        }
        let (monitor, scale) = monitor_geometry(monitor_of(self.target_window()));
        let placement = Placement {
            monitor,
            scale,
            corner: self.config.hud.corner,
        };
        hud::draw_hud(
            &mut self.painter,
            &mut self.hud,
            placement,
            self.config.hud.style,
            &readings,
        )?;
        show_on_top(self.hud.hwnd);
        Ok(())
    }

    fn render_notice(&mut self) -> Result<()> {
        let recording = self
            .recording_since
            .map(|since| format!("REC {}", clock(since.elapsed())));
        let toast = self.toast.as_ref().map(|(text, _)| text.clone());
        if recording.is_none() && toast.is_none() {
            hide(self.notice.hwnd);
            return Ok(());
        }
        let (monitor, scale) = monitor_geometry(monitor_of(self.target_window()));
        let corner = if self.hud_enabled && self.config.hud.corner == Corner::TopRight {
            Corner::TopLeft
        } else {
            Corner::TopRight
        };
        let placement = Placement {
            monitor,
            scale,
            corner,
        };
        hud::draw_notice(
            &mut self.painter,
            &mut self.notice,
            placement,
            recording.as_deref(),
            toast.as_deref(),
        )?;
        show_on_top(self.notice.hwnd);
        Ok(())
    }

    // ---------- menu ----------

    fn open_menu(&mut self) {
        let previous_foreground = self.target_window();
        let (_, scale) = monitor_geometry(monitor_of(previous_foreground));
        self.menu_state = Some(MenuState {
            page: MenuPage::Main,
            previous_foreground,
            hover: 0,
            scale,
        });
        if let Err(error) = self.render_menu() {
            crate::notify::log(&format!("Меню: {error}"));
            self.menu_state = None;
            return;
        }
        unsafe {
            let _ = ShowWindow(self.menu.hwnd, SW_SHOW);
            let _ = SetWindowPos(
                self.menu.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            // Allowed without flashing: a hotkey press grants this process foreground rights.
            let _ = SetForegroundWindow(self.menu.hwnd);
        }
        self.update_timer();
    }

    fn close_menu(&mut self, restore_focus: bool) {
        let Some(state) = self.menu_state.take() else {
            return;
        };
        unsafe {
            let _ = ShowWindow(self.menu.hwnd, SW_HIDE);
            if restore_focus && !state.previous_foreground.is_invalid() {
                let _ = SetForegroundWindow(state.previous_foreground);
            }
        }
    }

    pub fn on_menu_lost_focus(&mut self) {
        let menu_is_foreground = unsafe { GetForegroundWindow() } == self.menu.hwnd;
        if !menu_is_foreground {
            self.close_menu(false);
        }
    }

    fn menu_items(&self) -> Vec<MenuItem> {
        let page = self.menu_state.as_ref().map(|state| state.page);
        if page != Some(MenuPage::Hud) {
            return MAIN_ITEMS.to_vec();
        }
        let mut items = HUD_ITEMS.to_vec();
        if matches!(self.fps, FpsState::NeedsAccess) {
            let fps_row = items
                .iter()
                .position(|item| *item == MenuItem::Metric(Metric::Fps))
                .unwrap_or(items.len() - 1);
            items.insert(fps_row + 1, MenuItem::AllowFps);
        }
        items
    }

    fn menu_notes(&self) -> &[String] {
        match self.menu_state.as_ref().map(|state| state.page) {
            Some(MenuPage::Main) => &self.notes,
            _ => &[],
        }
    }

    fn item_text(&self, item: MenuItem) -> (String, String, D2D1_COLOR_F, bool) {
        let switch = |enabled: bool| {
            if enabled {
                ("вкл".to_string(), ui::ON)
            } else {
                ("выкл".to_string(), ui::MUTED)
            }
        };
        let with_hotkey = |enabled: bool, hotkey: &Hotkey| {
            let (state, color) = switch(enabled);
            (format!("{state} · {}", hotkey.label), color)
        };
        match item {
            MenuItem::Screenshot => (
                "Скриншот".into(),
                self.config.screenshot.label.clone(),
                ui::MUTED,
                true,
            ),
            MenuItem::Recording => match self.recording_since {
                Some(since) => (
                    "Остановить запись".into(),
                    format!("● {}", clock(since.elapsed())),
                    ui::RECORDING,
                    true,
                ),
                None => (
                    "Начать запись".into(),
                    self.config.toggle_recording.label.clone(),
                    ui::MUTED,
                    true,
                ),
            },
            MenuItem::SaveReplay if self.replay_enabled => (
                format!("Сохранить последние {} с", self.config.replay_seconds),
                self.config.save_replay.label.clone(),
                ui::MUTED,
                true,
            ),
            MenuItem::SaveReplay => (
                "Сохранить повтор".into(),
                "буфер выключен".into(),
                ui::MUTED,
                false,
            ),
            MenuItem::Replay => {
                let (hint, color) = with_hotkey(self.replay_enabled, &self.config.toggle_replay);
                ("Буфер повтора".into(), hint, color, true)
            }
            MenuItem::Hud => {
                let (hint, color) = with_hotkey(self.hud_enabled, &self.config.toggle_hud);
                ("Мониторинг".into(), hint, color, true)
            }
            MenuItem::HudSettings => ("Настроить мониторинг".into(), "›".into(), ui::MUTED, true),
            MenuItem::OpenFolder => (
                "Открыть папку с записями".into(),
                String::new(),
                ui::MUTED,
                true,
            ),
            MenuItem::Settings => ("Все настройки".into(), "config.ini".into(), ui::MUTED, true),
            MenuItem::Quit => ("Выход".into(), String::new(), ui::MUTED, true),
            MenuItem::Back => ("‹ Назад".into(), String::new(), ui::MUTED, true),
            MenuItem::Style => (
                "Стиль".into(),
                self.config.hud.style.title().into(),
                ui::TEXT,
                true,
            ),
            MenuItem::Position => (
                "Положение".into(),
                self.config.hud.corner.title().into(),
                ui::TEXT,
                true,
            ),
            MenuItem::Metric(Metric::Fps) if self.config.hud.shows(Metric::Fps) => {
                let (hint, color) = match &self.fps {
                    FpsState::NeedsAccess => ("нет доступа", ui::WARNING),
                    FpsState::Failed => ("ETW недоступен", ui::WARNING),
                    FpsState::Running(_) | FpsState::Off => ("вкл", ui::ON),
                };
                (Metric::Fps.title().into(), hint.into(), color, true)
            }
            MenuItem::Metric(metric) => {
                let (hint, color) = switch(self.config.hud.shows(metric));
                (metric.title().into(), hint, color, true)
            }
            MenuItem::AllowFps => (
                "Разрешить FPS без администратора".into(),
                "один раз".into(),
                ui::WARNING,
                true,
            ),
            MenuItem::Autostart => {
                let (hint, color) = switch(self.autostart);
                ("Запускать вместе с Windows".into(), hint, color, true)
            }
        }
    }

    fn render_menu(&mut self) -> Result<()> {
        let Some(state) = &self.menu_state else {
            return Ok(());
        };
        let (scale, hover, page) = (state.scale, state.hover, state.page);
        let ((left, top, right, bottom), _) =
            monitor_geometry(monitor_of(state.previous_foreground));
        let items: Vec<_> = self
            .menu_items()
            .iter()
            .map(|item| self.item_text(*item))
            .collect();
        let notes = self.menu_notes().to_vec();
        let (heading, subtitle) = match page {
            MenuPage::Main => (
                "Featherlay".to_string(),
                format!("{} или Esc — закрыть", self.config.menu.label),
            ),
            MenuPage::Hud => (
                "Мониторинг".to_string(),
                "Enter — переключить, Esc — назад".to_string(),
            ),
        };
        let width = (MENU_WIDTH * scale).ceil();
        let notes_height = if notes.is_empty() {
            0.0
        } else {
            8.0 + MENU_NOTE * notes.len() as f32
        };
        let height =
            ((MENU_HEADER + MENU_ROW * items.len() as f32 + 10.0 + notes_height) * scale).ceil();

        let title = self.painter.font(Font::ui(14.0).bold(), scale)?;
        let body = self.painter.font(Font::ui(13.0), scale)?;
        let small = self.painter.font(Font::ui(11.0), scale)?;
        let small_right = self.painter.font(Font::ui(12.0).right(), scale)?;
        let x = left + ((right - left) - width as i32) / 2;
        let y = top + ((bottom - top) - height as i32) / 2;
        let pad = 16.0 * scale;

        self.menu
            .present(x, y, width as i32, height as i32, |canvas: &Canvas| {
                canvas.rounded(0.0, 0.0, width, height, 10.0 * scale, ui::PANEL);
                canvas.outline(0.0, 0.0, width, height, 10.0 * scale, ui::PANEL_BORDER);
                canvas.text(
                    &heading,
                    &title,
                    [pad, 10.0 * scale, width - pad, 32.0 * scale],
                    ui::TEXT,
                );
                canvas.text(
                    &subtitle,
                    &small,
                    [pad, 30.0 * scale, width - pad, 48.0 * scale],
                    ui::MUTED,
                );

                let mut row_top = MENU_HEADER * scale;
                for (index, (label, hint, hint_color, enabled)) in items.iter().enumerate() {
                    let row_bottom = row_top + MENU_ROW * scale;
                    if index == hover && *enabled {
                        canvas.rounded(
                            6.0 * scale,
                            row_top + 1.0 * scale,
                            width - 6.0 * scale,
                            row_bottom - 1.0 * scale,
                            5.0 * scale,
                            ui::HOVER,
                        );
                    }
                    let label_color = if *enabled { ui::TEXT } else { ui::MUTED };
                    canvas.text(
                        label,
                        &body,
                        [pad, row_top, width - pad, row_bottom],
                        label_color,
                    );
                    canvas.text(
                        hint,
                        &small_right,
                        [pad, row_top, width - pad, row_bottom],
                        *hint_color,
                    );
                    row_top = row_bottom;
                }

                let mut note_top = row_top + 8.0 * scale;
                for note in &notes {
                    canvas.text(
                        note,
                        &small,
                        [pad, note_top, width - pad, note_top + MENU_NOTE * scale],
                        ui::WARNING,
                    );
                    note_top += MENU_NOTE * scale;
                }
            })
    }

    fn item_at(&self, y: i32) -> Option<usize> {
        let scale = self.menu_state.as_ref()?.scale;
        let offset = y as f32 / scale - MENU_HEADER;
        if offset < 0.0 {
            return None;
        }
        let index = (offset / MENU_ROW) as usize;
        (index < self.menu_items().len()).then_some(index)
    }

    pub fn on_menu_mouse_move(&mut self, y: i32) {
        let Some(index) = self.item_at(y) else { return };
        let Some(state) = &mut self.menu_state else {
            return;
        };
        if state.hover != index {
            state.hover = index;
            let _ = self.render_menu();
        }
    }

    pub fn on_menu_click(&mut self, y: i32) {
        if let Some(index) = self.item_at(y) {
            self.activate(self.menu_items()[index]);
        }
    }

    pub fn on_menu_key(&mut self, key: VIRTUAL_KEY) {
        let count = self.menu_items().len();
        let Some(state) = &mut self.menu_state else {
            return;
        };
        match key {
            VK_ESCAPE if state.page == MenuPage::Hud => self.activate(MenuItem::Back),
            VK_ESCAPE => self.close_menu(true),
            VK_UP => {
                state.hover = (state.hover + count - 1) % count;
                let _ = self.render_menu();
            }
            VK_DOWN => {
                state.hover = (state.hover + 1) % count;
                let _ = self.render_menu();
            }
            VK_RETURN | VK_SPACE => {
                let hover = state.hover;
                self.activate(self.menu_items()[hover]);
            }
            _ => {}
        }
    }

    fn open_page(&mut self, page: MenuPage, hover: usize) {
        if let Some(state) = &mut self.menu_state {
            state.page = page;
            state.hover = hover;
        }
    }

    fn activate(&mut self, item: MenuItem) {
        match item {
            MenuItem::Screenshot => {
                self.close_menu(true);
                self.take_screenshot();
            }
            MenuItem::Recording => self.toggle_recording(),
            MenuItem::SaveReplay => {
                if self.replay_enabled {
                    self.close_menu(true);
                    self.save_replay();
                }
            }
            MenuItem::Replay => self.toggle_replay(),
            MenuItem::Hud => self.toggle_hud(),
            MenuItem::HudSettings => self.open_page(MenuPage::Hud, 0),
            MenuItem::AllowFps => {
                self.close_menu(true);
                self.show_toast("Подтвердите запрос Windows на права администратора".into());
                crate::access::request(self.notifier.clone());
            }
            MenuItem::Autostart => match crate::autostart::set(!self.autostart) {
                Ok(()) => self.autostart = !self.autostart,
                Err(error) => self.show_toast(format!("Не удалось изменить автозапуск: {error}")),
            },
            MenuItem::Back => {
                let hover = MAIN_ITEMS
                    .iter()
                    .position(|item| *item == MenuItem::HudSettings)
                    .unwrap_or(0);
                self.open_page(MenuPage::Main, hover);
            }
            MenuItem::Style => {
                self.config.hud.style = self.config.hud.style.next();
                self.config
                    .save_setting("hud_style", self.config.hud.style.key());
            }
            MenuItem::Position => {
                self.config.hud.corner = self.config.hud.corner.next();
                self.config
                    .save_setting("hud_position", self.config.hud.corner.key());
            }
            MenuItem::Metric(metric) => {
                let shown = self.config.hud.toggle(metric);
                self.config
                    .save_setting(metric.key(), if shown { "true" } else { "false" });
                self.sync_fps();
            }
            MenuItem::OpenFolder => {
                self.close_menu(false);
                let _ = std::fs::create_dir_all(&self.config.output_dir);
                shell_open(&HSTRING::from(self.config.output_dir.as_path()));
            }
            MenuItem::Settings => {
                self.close_menu(false);
                shell_open(&HSTRING::from(self.config.path.as_path()));
            }
            MenuItem::Quit => {
                self.close_menu(true);
                unsafe { PostQuitMessage(0) };
            }
        }
        self.refresh();
    }

    /// Closes the capture channel and waits so an active recording is finalized into a playable file.
    pub fn shutdown(&mut self) {
        self.menu_state = None;
        self.fps = FpsState::Off;
        if let Some(session) = self.session.take() {
            drop(session.commands);
            let _ = session.thread.join();
        }
        for thread in self.finished_sessions.drain(..) {
            let _ = thread.join();
        }
    }
}

fn hide(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn show_on_top(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // Fullscreen games put themselves on top; reclaim the spot on every refresh.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

fn shell_open(target: &HSTRING) {
    unsafe {
        ShellExecuteW(None, w!("open"), target, None, None, SW_SHOWNORMAL);
    }
}

fn clock(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

fn monitor_of(hwnd: HWND) -> HMONITOR {
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
}

/// Monitor bounds in physical pixels and the UI scale for its DPI.
fn monitor_geometry(monitor: HMONITOR) -> ((i32, i32, i32, i32), f32) {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut info);
    }
    let (mut dpi_x, mut dpi_y) = (96, 96);
    unsafe {
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
    }
    let rect = info.rcMonitor;
    (
        (rect.left, rect.top, rect.right, rect.bottom),
        dpi_x as f32 / 96.0,
    )
}

/// File name prefix from the foreground program, e.g. "eldenring 2026-12-10 21-04-33.mp4".
fn app_name(hwnd: HWND) -> String {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return "Desktop".into();
    };
    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as u32;
    let queried = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    };
    unsafe {
        let _ = CloseHandle(process);
    }
    if queried.is_err() {
        return "Desktop".into();
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize]));
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    if stem.is_empty() || stem.eq_ignore_ascii_case("explorer") {
        return "Desktop".into();
    }
    stem.chars()
        .map(|c| if r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .collect()
}

pub fn wparam_to_hotkey(wparam: WPARAM) -> i32 {
    wparam.0 as i32
}

pub fn lparam_y(lparam: LPARAM) -> i32 {
    ((lparam.0 >> 16) & 0xffff) as i16 as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_switches_to_hours_after_an_hour() {
        assert_eq!(clock(Duration::from_secs(83)), "01:23");
        assert_eq!(clock(Duration::from_secs(3723)), "1:02:03");
    }
}
