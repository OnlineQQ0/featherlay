use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{w, Result, HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, ShellExecuteW,
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{Config, Corner, Hotkey, Metric};
use crate::fps::{FpsMonitor, StartError};
use crate::hud::{self, Placement, Reading};
use crate::notify::{Notice, Notifier};
use crate::recorder::{self, Command, Settings};
use crate::stats::{Snapshot, SystemStats};
use crate::ui::{self, Canvas, Font, LayeredWindow, Painter};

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
    Settings,
    Hotkeys,
}

#[derive(Clone, Copy, PartialEq)]
enum MenuItem {
    Screenshot,
    Recording,
    SaveReplay,
    Replay,
    Hud,
    HudSettings,
    Borderless,
    OpenFolder,
    SettingsPage,
    Quit,
    Back,
    Style,
    Position,
    HudSize,
    Metric(Metric),
    AllowFps,
    ReplayLength,
    RecordingFps,
    Bitrate,
    RecordAudio,
    ReplayOnStart,
    HudOnStart,
    Autostart,
    OutputFolder,
    HotkeysPage,
    Hotkey(Action),
    Uninstall,
}

const MAIN_ITEMS: [MenuItem; 10] = [
    MenuItem::Screenshot,
    MenuItem::Recording,
    MenuItem::SaveReplay,
    MenuItem::Replay,
    MenuItem::Hud,
    MenuItem::HudSettings,
    MenuItem::Borderless,
    MenuItem::OpenFolder,
    MenuItem::SettingsPage,
    MenuItem::Quit,
];

const HUD_ITEMS: [MenuItem; 11] = [
    MenuItem::Back,
    MenuItem::Hud,
    MenuItem::Style,
    MenuItem::Position,
    MenuItem::HudSize,
    MenuItem::Metric(Metric::Fps),
    MenuItem::Metric(Metric::Cpu),
    MenuItem::Metric(Metric::Gpu),
    MenuItem::Metric(Metric::GpuTemperature),
    MenuItem::Metric(Metric::Vram),
    MenuItem::Metric(Metric::Ram),
];

const SETTINGS_ITEMS: [MenuItem; 11] = [
    MenuItem::Back,
    MenuItem::ReplayLength,
    MenuItem::RecordingFps,
    MenuItem::Bitrate,
    MenuItem::RecordAudio,
    MenuItem::OutputFolder,
    MenuItem::HotkeysPage,
    MenuItem::Autostart,
    MenuItem::ReplayOnStart,
    MenuItem::HudOnStart,
    MenuItem::Uninstall,
];

const HOTKEY_ITEMS: [MenuItem; 7] = [
    MenuItem::Back,
    MenuItem::Hotkey(Action::Menu),
    MenuItem::Hotkey(Action::Screenshot),
    MenuItem::Hotkey(Action::ToggleRecording),
    MenuItem::Hotkey(Action::SaveReplay),
    MenuItem::Hotkey(Action::ToggleReplay),
    MenuItem::Hotkey(Action::ToggleHud),
];

const REPLAY_LENGTHS: [u32; 7] = [15, 30, 60, 120, 180, 300, 600];
const RECORDING_RATES: [u32; 3] = [30, 60, 120];
const BITRATES: [u32; 6] = [0, 10, 20, 40, 60, 80];

const MENU_WIDTH: f32 = 360.0;
const MENU_HEADER: f32 = 56.0;
const MENU_ROW: f32 = 34.0;
const MENU_NOTE: f32 = 18.0;

enum FpsState {
    Off,
    Running(FpsMonitor),
    NeedsAccess,
    /// Already in the group, but the current logon token predates it.
    NeedsSignIn,
    Failed,
}

struct MenuState {
    page: MenuPage,
    /// The action whose new hotkey the next key press sets.
    capturing: Option<Action>,
    previous_foreground: HWND,
    hover: usize,
    scale: f32,
    /// Set once the menu is on screen and has the game's input.
    takeover: Option<crate::menu_input::Takeover>,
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
    borderless: Vec<crate::game_window::Original>,
    extended: Vec<crate::game_window::Extended>,
}

impl App {
    pub fn new(
        config: Config,
        hud_hwnd: HWND,
        menu_hwnd: HWND,
        notice_hwnd: HWND,
        greeting: Option<String>,
    ) -> Result<Self> {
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
            borderless: Vec::new(),
            extended: Vec::new(),
            config,
        };

        app.register_hotkeys();
        crate::game_window::watch_foreground(hud_hwnd);
        if let Some(first_note) = app.notes.first() {
            app.show_toast(first_note.clone());
        } else if let Some(greeting) = greeting {
            app.show_toast(greeting);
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

    fn register_hotkeys(&mut self) {
        self.notes = self.config.problems.clone();
        for action in HOTKEY_ACTIONS {
            let hotkey = self.hotkey(action).clone();
            let registered = unsafe {
                RegisterHotKey(
                    Some(self.hud.hwnd),
                    action as i32,
                    hotkey.modifiers,
                    hotkey.vk,
                )
            };
            if registered.is_err() {
                self.notes
                    .push(format!("{} занято другой программой", hotkey.label));
            }
        }
    }

    /// While a new hotkey is being pressed, the old ones must not fire (Alt+Z would close
    /// the menu instead of being recorded).
    fn unregister_hotkeys(&self) {
        for action in HOTKEY_ACTIONS {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hud.hwnd), action as i32);
            }
        }
    }

    fn hotkey_mut(&mut self, action: Action) -> &mut Hotkey {
        match action {
            Action::Menu => &mut self.config.menu,
            Action::Screenshot => &mut self.config.screenshot,
            Action::ToggleRecording => &mut self.config.toggle_recording,
            Action::SaveReplay => &mut self.config.save_replay,
            Action::ToggleReplay => &mut self.config.toggle_replay,
            Action::ToggleHud => &mut self.config.toggle_hud,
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
                    self.close_menu();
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
        self.close_menu_if_left();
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

    /// A remembered game is made borderless as soon as its window comes to the front.
    pub fn on_foreground(&mut self, hwnd: HWND) {
        if self.config.borderless_games.is_empty() {
            return;
        }
        let game = game_id(hwnd);
        if !self.config.borderless_games.contains(&game)
            || !crate::game_window::can_make_borderless(hwnd)
        {
            return;
        }
        self.apply_borderless(hwnd);
    }

    fn apply_borderless(&mut self, hwnd: HWND) {
        match crate::game_window::make_borderless(hwnd) {
            Ok(original) => {
                self.borderless.retain(|known| known.hwnd != hwnd);
                self.borderless.push(original);
            }
            Err(error) => {
                crate::notify::log(&format!("Окно без рамки: {error}"));
                self.show_toast(
                    "Не удалось убрать рамку: игра запущена от администратора или не разрешает это"
                        .into(),
                );
            }
        }
    }

    fn toggle_borderless(&mut self, hwnd: HWND) {
        let game = game_id(hwnd);
        if game == "desktop" {
            return;
        }
        if let Some(index) = self
            .config
            .borderless_games
            .iter()
            .position(|known| *known == game)
        {
            self.config.borderless_games.remove(index);
            for original in self
                .borderless
                .extract_if(.., |original| game_id(original.hwnd) == game)
            {
                crate::game_window::restore(&original);
            }
        } else {
            self.config.borderless_games.push(game);
            if crate::game_window::can_make_borderless(hwnd) {
                self.apply_borderless(hwnd);
            } else if !crate::game_window::is_borderless(hwnd) {
                self.show_toast(
                    "Переключите игру в режим «Окно» — Featherlay развернёт его без рамки".into(),
                );
            }
        }
        self.config
            .save_setting("borderless_games", &self.config.borderless_games.join(", "));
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
                    Err(StartError::NeedsAdmin) if crate::access::granted_after_sign_in() => {
                        FpsState::NeedsSignIn
                    }
                    Err(StartError::NeedsAdmin) => FpsState::NeedsAccess,
                    Err(StartError::Failed) => FpsState::Failed,
                };
            }
            (
                FpsState::Running(_)
                | FpsState::NeedsAccess
                | FpsState::NeedsSignIn
                | FpsState::Failed,
                false,
            ) => self.fps = FpsState::Off,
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
        self.sync_game_screen();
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
        let needed = self.hud_enabled
            || self.toast.is_some()
            || self.recording_since.is_some()
            || self.menu_state.is_some();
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
            FpsState::NeedsAccess | FpsState::NeedsSignIn | FpsState::Failed | FpsState::Off => {
                dash()
            }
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
            scale: scale * self.config.hud.size.factor(),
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

    /// While the menu or the HUD is on screen, an OpenGL game in fullscreen is kept one row
    /// taller than the monitor so its driver cannot take the screen exclusively. Once
    /// nothing of ours is shown, the game gets its exact size, and full speed, back.
    fn sync_game_screen(&mut self) {
        if self.menu_state.is_none() && !self.hud_enabled {
            for window in self.extended.drain(..) {
                window.restore();
            }
            return;
        }
        self.extended.retain(crate::game_window::Extended::is_open);
        let game = self.target_window();
        let known = self.extended.iter().position(|window| window.hwnd == game);
        let needs_extending = match known {
            // Games snap back to the exact screen size when restored after Alt+Tab.
            Some(_) => crate::game_window::covers_monitor(game),
            None => matches!(
                crate::game_window::game_screen(game),
                crate::game_window::GameScreen::OpenGlExclusive
            ),
        };
        if !needs_extending {
            return;
        }
        match crate::game_window::extend_past_screen(game) {
            Ok(window) => match known {
                Some(index) => self.extended[index] = window,
                None => self.extended.push(window),
            },
            Err(error) => crate::notify::log(&format!("Окно игры: {error}")),
        }
    }

    fn open_menu(&mut self) {
        let previous_foreground = self.target_window();
        if matches!(
            crate::game_window::game_screen(previous_foreground),
            crate::game_window::GameScreen::Exclusive
        ) {
            // Nothing shows over an exclusive game, and an invisible menu would only take
            // the game's keys and clicks.
            self.show_toast(
                "Игра в эксклюзивном полноэкранном режиме — переключите её в оконный".into(),
            );
            return;
        }
        let (_, scale) = monitor_geometry(monitor_of(previous_foreground));
        self.menu_state = Some(MenuState {
            page: MenuPage::Main,
            capturing: None,
            previous_foreground,
            hover: 0,
            scale,
            takeover: None,
        });
        if let Err(error) = self.render_menu() {
            crate::notify::log(&format!("Меню: {error}"));
            self.menu_state = None;
            return;
        }
        self.sync_game_screen();
        show_on_top(self.menu.hwnd);
        let takeover = crate::menu_input::take_over(self.menu.hwnd, previous_foreground);
        if let Some(state) = &mut self.menu_state {
            state.takeover = Some(takeover);
        }
        self.update_timer();
    }

    fn close_menu(&mut self) {
        let Some(state) = self.menu_state.take() else {
            return;
        };
        hide(self.menu.hwnd);
        if let Some(takeover) = state.takeover {
            crate::menu_input::give_back(takeover);
        }
        if state.capturing.is_some() {
            self.register_hotkeys();
        }
        self.sync_game_screen();
    }

    /// The menu never takes focus, so switching to another window (Alt+Tab, the Windows
    /// key) is noticed on the timer instead of through deactivation.
    fn close_menu_if_left(&mut self) {
        let Some(state) = &self.menu_state else {
            return;
        };
        let foreground = unsafe { GetForegroundWindow() };
        if foreground != state.previous_foreground && foreground != self.menu.hwnd {
            self.close_menu();
        }
    }

    fn page(&self) -> MenuPage {
        self.menu_state
            .as_ref()
            .map_or(MenuPage::Main, |state| state.page)
    }

    fn menu_items(&self) -> Vec<MenuItem> {
        match self.page() {
            MenuPage::Main => MAIN_ITEMS.to_vec(),
            MenuPage::Settings => SETTINGS_ITEMS.to_vec(),
            MenuPage::Hotkeys => HOTKEY_ITEMS.to_vec(),
            MenuPage::Hud => {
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
        }
    }

    fn menu_notes(&self) -> &[String] {
        match self.page() {
            MenuPage::Main | MenuPage::Hotkeys => &self.notes,
            MenuPage::Hud | MenuPage::Settings => &[],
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
        let row = |label: &str, hint: String, color| (label.to_string(), hint, color, true);
        let toggle = |label: &str, enabled: bool| {
            let (hint, color) = switch(enabled);
            row(label, hint, color)
        };
        let capturing = self.menu_state.as_ref().and_then(|state| state.capturing);
        match item {
            MenuItem::Screenshot => {
                row("Скриншот", self.config.screenshot.label.clone(), ui::MUTED)
            }
            MenuItem::Recording => match self.recording_since {
                Some(since) => row(
                    "Остановить запись",
                    format!("● {}", clock(since.elapsed())),
                    ui::RECORDING,
                ),
                None => row(
                    "Начать запись",
                    self.config.toggle_recording.label.clone(),
                    ui::MUTED,
                ),
            },
            MenuItem::SaveReplay if self.replay_enabled => row(
                &format!(
                    "Сохранить последние {}",
                    duration_title(self.config.replay_seconds)
                ),
                self.config.save_replay.label.clone(),
                ui::MUTED,
            ),
            MenuItem::SaveReplay => (
                "Сохранить повтор".into(),
                "буфер выключен".into(),
                ui::MUTED,
                false,
            ),
            MenuItem::Replay => {
                let (hint, color) = with_hotkey(self.replay_enabled, &self.config.toggle_replay);
                row("Буфер повтора", hint, color)
            }
            MenuItem::Hud => {
                let (hint, color) = with_hotkey(self.hud_enabled, &self.config.toggle_hud);
                row("Мониторинг", hint, color)
            }
            MenuItem::HudSettings => row("Настроить мониторинг", "›".into(), ui::MUTED),
            MenuItem::Borderless => {
                let target = self
                    .menu_state
                    .as_ref()
                    .map_or(HWND::default(), |state| state.previous_foreground);
                let game = game_id(target);
                if game == "desktop" {
                    (
                        "Окно игры без рамки".into(),
                        "нет игры".into(),
                        ui::MUTED,
                        false,
                    )
                } else {
                    toggle(
                        "Окно игры без рамки",
                        self.config.borderless_games.contains(&game),
                    )
                }
            }
            MenuItem::OpenFolder => row("Открыть папку с записями", String::new(), ui::MUTED),
            MenuItem::SettingsPage => row("Настройки", "›".into(), ui::MUTED),
            MenuItem::Quit => row("Выход", String::new(), ui::MUTED),
            MenuItem::Back => row("‹ Назад", String::new(), ui::MUTED),
            MenuItem::Style => row("Стиль", self.config.hud.style.title().into(), ui::TEXT),
            MenuItem::Position => row("Положение", self.config.hud.corner.title().into(), ui::TEXT),
            MenuItem::HudSize => row(
                "Размер шрифта",
                self.config.hud.size.title().into(),
                ui::TEXT,
            ),
            MenuItem::Metric(Metric::Fps) if self.config.hud.shows(Metric::Fps) => {
                let (hint, color) = match &self.fps {
                    FpsState::NeedsAccess => ("нет доступа", ui::WARNING),
                    FpsState::NeedsSignIn => ("войдите в Windows заново", ui::WARNING),
                    FpsState::Failed => ("ETW недоступен", ui::WARNING),
                    FpsState::Running(_) | FpsState::Off => ("вкл", ui::ON),
                };
                row(Metric::Fps.title(), hint.into(), color)
            }
            MenuItem::Metric(metric) => toggle(metric.title(), self.config.hud.shows(metric)),
            MenuItem::AllowFps => row(
                "Разрешить FPS без администратора",
                "один раз".into(),
                ui::WARNING,
            ),
            MenuItem::ReplayLength => row(
                "Длина повтора",
                duration_title(self.config.replay_seconds),
                ui::TEXT,
            ),
            MenuItem::RecordingFps => row(
                "Частота кадров записи",
                format!("{} к/с", self.config.fps),
                ui::TEXT,
            ),
            MenuItem::Bitrate => row(
                "Качество видео",
                match self.config.bitrate_mbps {
                    0 => "авто".into(),
                    mbps => format!("{mbps} Мбит/с"),
                },
                ui::TEXT,
            ),
            MenuItem::RecordAudio => toggle("Записывать звук", self.config.record_audio),
            MenuItem::ReplayOnStart => {
                toggle("Буфер повтора при запуске", self.config.replay_on_start)
            }
            MenuItem::HudOnStart => toggle("Мониторинг при запуске", self.config.hud_on_start),
            MenuItem::Autostart => toggle("Запускать вместе с Windows", self.autostart),
            MenuItem::OutputFolder => row(
                "Папка для записей",
                shorten_path(&self.config.output_dir, 26),
                ui::TEXT,
            ),
            MenuItem::HotkeysPage => row("Горячие клавиши", "›".into(), ui::MUTED),
            MenuItem::Uninstall => row("Удалить Featherlay", "с компьютера".into(), ui::MUTED),
            MenuItem::Hotkey(action) if capturing == Some(action) => row(
                action_title(action),
                "нажмите сочетание…".into(),
                ui::WARNING,
            ),
            MenuItem::Hotkey(action) => row(
                action_title(action),
                self.hotkey(action).label.clone(),
                ui::TEXT,
            ),
        }
    }

    fn render_menu(&mut self) -> Result<()> {
        let Some(state) = &self.menu_state else {
            return Ok(());
        };
        let (scale, hover, page, capturing) =
            (state.scale, state.hover, state.page, state.capturing);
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
                "Featherlay",
                format!("{} или Esc — закрыть", self.config.menu.label),
            ),
            MenuPage::Hud => ("Мониторинг", "Enter — переключить, Esc — назад".to_string()),
            MenuPage::Settings => (
                "Настройки",
                "Enter или ← → — изменить, Esc — назад".to_string(),
            ),
            MenuPage::Hotkeys if capturing.is_some() => (
                "Горячие клавиши",
                "Нажмите новое сочетание, Esc — отмена".to_string(),
            ),
            MenuPage::Hotkeys => (
                "Горячие клавиши",
                "Enter — назначить, Esc — назад".to_string(),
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
                    heading,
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
        if state.capturing.is_none() && state.hover != index {
            state.hover = index;
            let _ = self.render_menu();
        }
    }

    pub fn on_menu_click(&mut self, y: i32) {
        if self
            .menu_state
            .as_ref()
            .is_some_and(|state| state.capturing.is_some())
        {
            return;
        }
        if let Some(index) = self.item_at(y) {
            self.activate(self.menu_items()[index], true);
        }
    }

    pub fn on_menu_key(&mut self, key: VIRTUAL_KEY) {
        let count = self.menu_items().len();
        let Some(state) = &mut self.menu_state else {
            return;
        };
        if let Some(action) = state.capturing {
            self.on_hotkey_press(action, key);
            return;
        }
        match key {
            VK_ESCAPE if state.page != MenuPage::Main => self.activate(MenuItem::Back, true),
            VK_ESCAPE => self.close_menu(),
            VK_UP => {
                state.hover = (state.hover + count - 1) % count;
                let _ = self.render_menu();
            }
            VK_DOWN => {
                state.hover = (state.hover + 1) % count;
                let _ = self.render_menu();
            }
            VK_RETURN | VK_SPACE | VK_RIGHT => {
                let hover = state.hover;
                self.activate(self.menu_items()[hover], true);
            }
            VK_LEFT => {
                let hover = state.hover;
                let item = self.menu_items()[hover];
                if is_choice(item) {
                    self.activate(item, false);
                }
            }
            _ => {}
        }
    }

    fn on_hotkey_press(&mut self, action: Action, key: VIRTUAL_KEY) {
        if key == VK_ESCAPE {
            self.finish_capture();
            return;
        }
        if crate::menu_input::is_modifier(key) {
            return;
        }
        // The menu has no keyboard focus, so only the asynchronous state is up to date.
        let pressed = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) } < 0;
        let mut modifiers = HOT_KEY_MODIFIERS(0);
        for (vk, flag) in [
            (VK_CONTROL, MOD_CONTROL),
            (VK_MENU, MOD_ALT),
            (VK_SHIFT, MOD_SHIFT),
            (VK_LWIN, MOD_WIN),
            (VK_RWIN, MOD_WIN),
        ] {
            if pressed(vk) {
                modifiers |= flag;
            }
        }
        let Some(hotkey) = crate::config::hotkey_from_press(modifiers, key.0 as u32) else {
            self.show_toast(
                "Это сочетание не подходит: нужна клавиша с Ctrl, Alt, Shift или Win, либо F1–F24"
                    .into(),
            );
            return;
        };
        let taken_by = HOTKEY_ACTIONS.into_iter().find(|other| {
            let existing = self.hotkey(*other);
            *other != action && existing.vk == hotkey.vk && existing.modifiers == hotkey.modifiers
        });
        if let Some(other) = taken_by {
            self.show_toast(format!(
                "{} уже назначено: «{}»",
                hotkey.label,
                action_title(other)
            ));
            return;
        }
        self.config.save_setting(action_key(action), &hotkey.label);
        *self.hotkey_mut(action) = hotkey;
        self.finish_capture();
    }

    fn finish_capture(&mut self) {
        if let Some(state) = &mut self.menu_state {
            state.capturing = None;
        }
        crate::menu_input::set_capturing(false);
        self.register_hotkeys();
        self.refresh();
    }

    fn open_page(&mut self, page: MenuPage, hover: usize) {
        if let Some(state) = &mut self.menu_state {
            state.page = page;
            state.hover = hover;
        }
    }

    /// Going back lands on the row that opened the page.
    fn go_back(&mut self) {
        let (parent, items, origin): (MenuPage, &[MenuItem], MenuItem) = match self.page() {
            MenuPage::Main => return,
            MenuPage::Hud => (MenuPage::Main, &MAIN_ITEMS, MenuItem::HudSettings),
            MenuPage::Settings => (MenuPage::Main, &MAIN_ITEMS, MenuItem::SettingsPage),
            MenuPage::Hotkeys => (MenuPage::Settings, &SETTINGS_ITEMS, MenuItem::HotkeysPage),
        };
        let hover = items.iter().position(|item| *item == origin).unwrap_or(0);
        self.open_page(parent, hover);
    }

    /// Recording settings are read when a capture session starts.
    fn note_applies_later(&mut self) {
        if self.session.is_some() {
            self.show_toast("Применится при следующем включении буфера или записи".into());
        }
    }

    fn activate(&mut self, item: MenuItem, forward: bool) {
        match item {
            MenuItem::Screenshot => {
                self.close_menu();
                self.take_screenshot();
            }
            MenuItem::Recording => self.toggle_recording(),
            MenuItem::SaveReplay => {
                if self.replay_enabled {
                    self.close_menu();
                    self.save_replay();
                }
            }
            MenuItem::Replay => self.toggle_replay(),
            MenuItem::Hud => self.toggle_hud(),
            MenuItem::HudSettings => self.open_page(MenuPage::Hud, 0),
            MenuItem::Borderless => {
                if let Some(target) = self
                    .menu_state
                    .as_ref()
                    .map(|state| state.previous_foreground)
                {
                    self.toggle_borderless(target);
                }
            }
            MenuItem::SettingsPage => self.open_page(MenuPage::Settings, 0),
            MenuItem::HotkeysPage => self.open_page(MenuPage::Hotkeys, 0),
            MenuItem::Back => self.go_back(),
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
            MenuItem::HudSize => {
                self.config.hud.size = self.config.hud.size.next();
                self.config
                    .save_setting("hud_size", self.config.hud.size.key());
            }
            MenuItem::Metric(metric) => {
                let shown = self.config.hud.toggle(metric);
                self.config
                    .save_setting(metric.key(), if shown { "true" } else { "false" });
                self.sync_fps();
            }
            MenuItem::AllowFps => {
                self.close_menu();
                self.show_toast("Подтвердите запрос Windows на права администратора".into());
                crate::access::request(self.notifier.clone());
            }
            MenuItem::ReplayLength => {
                self.config.replay_seconds =
                    step_choice(&REPLAY_LENGTHS, self.config.replay_seconds, forward);
                self.config
                    .save_setting("replay_seconds", &self.config.replay_seconds.to_string());
                self.note_applies_later();
            }
            MenuItem::RecordingFps => {
                self.config.fps = step_choice(&RECORDING_RATES, self.config.fps, forward);
                self.config
                    .save_setting("fps", &self.config.fps.to_string());
                self.note_applies_later();
            }
            MenuItem::Bitrate => {
                self.config.bitrate_mbps =
                    step_choice(&BITRATES, self.config.bitrate_mbps, forward);
                self.config
                    .save_setting("bitrate_mbps", &self.config.bitrate_mbps.to_string());
                self.note_applies_later();
            }
            MenuItem::RecordAudio => {
                self.config.record_audio = !self.config.record_audio;
                self.config
                    .save_setting("record_audio", bool_text(self.config.record_audio));
                self.note_applies_later();
            }
            MenuItem::ReplayOnStart => {
                self.config.replay_on_start = !self.config.replay_on_start;
                self.config
                    .save_setting("replay_on_start", bool_text(self.config.replay_on_start));
            }
            MenuItem::HudOnStart => {
                self.config.hud_on_start = !self.config.hud_on_start;
                self.config
                    .save_setting("hud_on_start", bool_text(self.config.hud_on_start));
            }
            MenuItem::Autostart => match crate::autostart::set(!self.autostart) {
                Ok(()) => self.autostart = !self.autostart,
                Err(error) => self.show_toast(format!("Не удалось изменить автозапуск: {error}")),
            },
            MenuItem::OutputFolder => {
                self.close_menu();
                match pick_folder(&self.config.output_dir) {
                    Ok(Some(folder)) => {
                        self.config
                            .save_setting("output_dir", &folder.display().to_string());
                        self.show_toast(format!(
                            "Записи сохраняются в {}",
                            shorten_path(&folder, 48)
                        ));
                        self.config.output_dir = folder;
                    }
                    Ok(None) => {}
                    Err(error) => self.show_toast(format!("Не удалось выбрать папку: {error}")),
                }
            }
            MenuItem::Hotkey(action) => {
                self.unregister_hotkeys();
                if let Some(state) = &mut self.menu_state {
                    state.capturing = Some(action);
                }
                crate::menu_input::set_capturing(true);
            }
            MenuItem::Uninstall => {
                self.close_menu();
                if crate::install::confirm_uninstall() {
                    match crate::install::uninstall() {
                        Ok(()) => unsafe { PostQuitMessage(0) },
                        Err(error) => self.show_toast(format!("Не удалось удалить: {error}")),
                    }
                }
            }
            MenuItem::OpenFolder => {
                self.close_menu();
                let _ = std::fs::create_dir_all(&self.config.output_dir);
                shell_open(&HSTRING::from(self.config.output_dir.as_path()));
            }
            MenuItem::Quit => {
                self.close_menu();
                unsafe { PostQuitMessage(0) };
            }
        }
        self.refresh();
    }

    /// Closes the capture channel and waits so an active recording is finalized into a playable file.
    pub fn shutdown(&mut self) {
        self.menu_state = None;
        for window in self.extended.drain(..) {
            window.restore();
        }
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

fn action_title(action: Action) -> &'static str {
    match action {
        Action::Menu => "Открыть меню",
        Action::Screenshot => "Скриншот",
        Action::ToggleRecording => "Начать / остановить запись",
        Action::SaveReplay => "Сохранить повтор",
        Action::ToggleReplay => "Буфер повтора",
        Action::ToggleHud => "Мониторинг",
    }
}

fn action_key(action: Action) -> &'static str {
    match action {
        Action::Menu => "menu",
        Action::Screenshot => "screenshot",
        Action::ToggleRecording => "toggle_recording",
        Action::SaveReplay => "save_replay",
        Action::ToggleReplay => "toggle_replay",
        Action::ToggleHud => "toggle_hud",
    }
}

fn is_choice(item: MenuItem) -> bool {
    matches!(
        item,
        MenuItem::ReplayLength | MenuItem::RecordingFps | MenuItem::Bitrate
    )
}

/// The next (or previous) preset, wrapping around; a hand-edited value outside the presets
/// steps to the nearest one in that direction.
fn step_choice(choices: &[u32], current: u32, forward: bool) -> u32 {
    let (first, last) = (choices[0], choices[choices.len() - 1]);
    if forward {
        choices
            .iter()
            .copied()
            .find(|&v| v > current)
            .unwrap_or(first)
    } else {
        choices
            .iter()
            .rev()
            .copied()
            .find(|&v| v < current)
            .unwrap_or(last)
    }
}

fn duration_title(seconds: u32) -> String {
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} с"),
        (m, 0) => format!("{m} мин"),
        (m, s) => format!("{m} мин {s} с"),
    }
}

fn bool_text(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

/// Keeps the end of a long path, where the distinguishing folder names are.
fn shorten_path(path: &std::path::Path, max_chars: usize) -> String {
    let text = path.display().to_string();
    let count = text.chars().count();
    if count <= max_chars {
        return text;
    }
    let tail: String = text.chars().skip(count - (max_chars - 1)).collect();
    format!("…{tail}")
}

/// `Ok(None)` when the user cancels the dialog.
fn pick_folder(current: &std::path::Path) -> Result<Option<PathBuf>> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        dialog.SetTitle(w!("Папка для записей и скриншотов"))?;
        if let Ok(folder) =
            SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(current), None)
        {
            let _ = dialog.SetFolder(&folder);
        }
        if let Err(error) = dialog.Show(None) {
            if error.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(None);
            }
            return Err(error);
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = name.to_string();
        CoTaskMemFree(Some(name.0 as *const _));
        Ok(Some(PathBuf::from(path?)))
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

/// How a game is remembered for borderless mode: its exe name, except for Java games,
/// which all run as java.exe and are told apart by window title ("java:cristalix").
fn game_id(hwnd: HWND) -> String {
    let name = app_name(hwnd).to_lowercase();
    if name != "java" && name != "javaw" {
        return name;
    }
    let mut title = [0u16; 256];
    let length = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
    let title = String::from_utf16_lossy(&title[..length])
        .to_lowercase()
        .replace(',', " ");
    format!("java:{}", title.trim())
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
    fn steps_through_presets_and_wraps() {
        assert_eq!(step_choice(&REPLAY_LENGTHS, 60, true), 120);
        assert_eq!(step_choice(&REPLAY_LENGTHS, 600, true), 15);
        assert_eq!(step_choice(&REPLAY_LENGTHS, 15, false), 600);
        assert_eq!(step_choice(&REPLAY_LENGTHS, 90, false), 60);
    }

    #[test]
    fn formats_durations_and_paths() {
        assert_eq!(duration_title(45), "45 с");
        assert_eq!(duration_title(120), "2 мин");
        assert_eq!(duration_title(90), "1 мин 30 с");
        let long = std::path::Path::new(r"D:\Videos\Games\Featherlay");
        assert_eq!(shorten_path(long, 12), "…\\Featherlay");
        assert_eq!(shorten_path(long, 100), r"D:\Videos\Games\Featherlay");
    }

    #[test]
    fn clock_switches_to_hours_after_an_hour() {
        assert_eq!(clock(Duration::from_secs(83)), "01:23");
        assert_eq!(clock(Duration::from_secs(3723)), "1:02:03");
    }
}
