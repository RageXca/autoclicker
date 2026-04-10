#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use eframe::{App, Frame, NativeOptions, egui};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    mem::{size_of, zeroed},
    ptr::null_mut,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, GetPixel, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, SRCCOPY,
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
            KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
            MOD_WIN, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN,
            MOUSEEVENTF_RIGHTUP, MOUSEINPUT, RegisterHotKey, SendInput, UnregisterHotKey, VK_BACK,
            VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_INSERT, VK_LBUTTON, VK_LEFT,
            VK_NEXT, VK_PRIOR, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
        },
        WindowsAndMessaging::{
            GetCursorPos, MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW, SetCursorPos, WM_HOTKEY,
        },
    },
};

const DEFAULT_INTERVAL_MS: u64 = 100;
const DEFAULT_RANDOM_INTERVAL_MIN_MS: u64 = 80;
const DEFAULT_RANDOM_INTERVAL_MAX_MS: u64 = 120;
const DEFAULT_HOTKEY: &str = "Ctrl+Alt+F6";
const DEFAULT_CLICK_COUNT: u32 = 1;
const DEFAULT_AREA_WIDTH: i32 = 100;
const DEFAULT_AREA_HEIGHT: i32 = 100;
const HOTKEY_ID: i32 = 1;
const IDLE_POLL_MS: u64 = 10;
const UI_REPAINT_MS: u64 = 50;
const MULTI_CLICK_GAP_MS: u64 = 15;
const DEFAULT_PIXEL_SEARCH_WIDTH: i32 = 200;
const DEFAULT_PIXEL_SEARCH_HEIGHT: i32 = 200;
const DEFAULT_PIXEL_TOLERANCE: u8 = 20;
const DEFAULT_MIN_CLUSTER_SIZE: u32 = 15;

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
enum ActionModeChoice {
    Mouse,
    Keyboard,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
enum MouseButtonChoice {
    Left,
    Right,
}

impl MouseButtonChoice {
    fn event_flags(self) -> (u32, u32) {
        match self {
            Self::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            Self::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        }
    }

    fn ui_label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
        }
    }

    fn description_label(self) -> &'static str {
        match self {
            Self::Left => "left mouse",
            Self::Right => "right mouse",
        }
    }
}

impl fmt::Display for MouseButtonChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.description_label())
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
enum MouseTargetModeChoice {
    Cursor,
    Position,
    Area,
    PixelSearch,
}

impl MouseTargetModeChoice {
    fn ui_label(self) -> &'static str {
        match self {
            Self::Cursor => "Current cursor",
            Self::Position => "Fixed position",
            Self::Area => "Random area",
            Self::PixelSearch => "Pixel search",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct KeySpec {
    code: u32,
    label: String,
    extended: bool,
}

impl KeySpec {
    fn new(code: u32, label: impl Into<String>, extended: bool) -> Self {
        Self {
            code,
            label: label.into(),
            extended,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HotkeyConfig {
    modifiers: u32,
    key: KeySpec,
}

impl HotkeyConfig {
    fn display(&self) -> String {
        format_hotkey_display(self.modifiers, &self.key.label)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum MouseTarget {
    Cursor,
    Position {
        x: i32,
        y: i32,
    },
    Area {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    PixelSearch {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        colors: Vec<[u8; 3]>,
        tolerance: u8,
        min_cluster: u32,
    },
}

impl MouseTarget {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Cursor | Self::Position { .. } => Ok(()),
            Self::Area {
                x,
                y,
                width,
                height,
            } => {
                validate_area_size(*width, *height)?;
                let _ = area_max_coordinate(*x, *width, "x")?;
                let _ = area_max_coordinate(*y, *height, "y")?;
                Ok(())
            }
            Self::PixelSearch {
                width, height, min_cluster, colors, ..
            } => {
                validate_area_size(*width, *height)?;
                if *min_cluster == 0 {
                    anyhow::bail!("min cluster size must be at least 1");
                }
                if colors.is_empty() {
                    anyhow::bail!("at least one target color is required");
                }
                Ok(())
            }
        }
    }

    /// Move the cursor to the target position. Returns `true` if a click
    /// should proceed, or `false` to skip (e.g. pixel search found no match).
    fn move_cursor(&self) -> Result<bool> {
        match self {
            Self::Cursor => Ok(true),
            Self::Position { x, y } => {
                set_cursor_position(*x, *y)?;
                Ok(true)
            }
            Self::Area {
                x,
                y,
                width,
                height,
            } => {
                self.validate()?;
                let max_x = area_max_coordinate(*x, *width, "x")?;
                let max_y = area_max_coordinate(*y, *height, "y")?;
                let random_x = fastrand::i32(*x..=max_x);
                let random_y = fastrand::i32(*y..=max_y);
                set_cursor_position(random_x, random_y)?;
                Ok(true)
            }
            Self::PixelSearch {
                x,
                y,
                width,
                height,
                colors,
                tolerance,
                min_cluster,
            } => match pixel_search_screen(*x, *y, *width, *height, colors, *tolerance, *min_cluster)? {
                Some((found_x, found_y)) => {
                    set_cursor_position(found_x, found_y)?;
                    Ok(true)
                }
                None => Ok(false),
            },
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Cursor => String::from("at the current cursor"),
            Self::Position { x, y } => format!("at position ({x}, {y})"),
            Self::Area {
                x,
                y,
                width,
                height,
            } => format!("inside area x={x}, y={y}, width={width}, height={height}"),
            Self::PixelSearch {
                x,
                y,
                width,
                height,
                colors,
                tolerance,
                min_cluster,
            } => {
                let color_strs: Vec<String> = colors
                    .iter()
                    .map(|[r, g, b]| format!("#{r:02X}{g:02X}{b:02X}"))
                    .collect();
                format!(
                    "pixel search {} (±{tolerance}, cluster≥{min_cluster}) in x={x}, y={y}, w={width}, h={height}",
                    color_strs.join("+")
                )
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MouseClickSettings {
    button: MouseButtonChoice,
    target: MouseTarget,
    click_count: u32,
}

impl MouseClickSettings {
    fn validate(&self) -> Result<()> {
        validate_click_count(self.click_count)?;
        self.target.validate()
    }

    fn description(&self) -> String {
        let click_word = if self.click_count == 1 {
            "click"
        } else {
            "clicks"
        };

        format!(
            "{} {} {} {}",
            self.click_count,
            self.button.description_label(),
            click_word,
            self.target.description()
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ConfiguredActions {
    mouse: Option<MouseClickSettings>,
    repeat_key: Option<KeySpec>,
}

impl ConfiguredActions {
    fn is_empty(&self) -> bool {
        self.mouse.is_none() && self.repeat_key.is_none()
    }

    fn description(&self) -> String {
        let mut parts = Vec::new();

        if let Some(mouse) = &self.mouse {
            parts.push(mouse.description());
        }

        if let Some(key) = &self.repeat_key {
            parts.push(format!("key {}", key.label));
        }

        if parts.is_empty() {
            String::from("no actions")
        } else {
            parts.join(" and ")
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum IntervalSettings {
    Fixed { interval_ms: u64 },
    RandomRange { min_ms: u64, max_ms: u64 },
}

impl IntervalSettings {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Fixed { interval_ms } => {
                validate_interval_ms(*interval_ms)?;
            }
            Self::RandomRange { min_ms, max_ms } => {
                validate_interval_range(*min_ms, *max_ms)?;
            }
        }

        Ok(())
    }

    fn next_delay_ms(&self) -> u64 {
        match self {
            Self::Fixed { interval_ms } => *interval_ms,
            Self::RandomRange { min_ms, max_ms } => fastrand::u64(*min_ms..=*max_ms),
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Fixed { interval_ms } => format!("fixed {interval_ms} ms interval"),
            Self::RandomRange { min_ms, max_ms } => {
                format!("random {min_ms}-{max_ms} ms interval")
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AppConfig {
    actions: ConfiguredActions,
    interval: IntervalSettings,
    hotkey: HotkeyConfig,
}

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Windows autoclicker with a GUI, hotkey control, random timing, region clicking, multi-click, and keyboard key repeat"
)]
struct Cli {
    #[arg(long, value_enum, help = "Primary action to enable when the GUI opens")]
    mode: Option<ActionModeChoice>,
    #[arg(
        long,
        value_enum,
        help = "Mouse button to repeat when mouse clicking is enabled"
    )]
    button: Option<MouseButtonChoice>,
    #[arg(long, help = "Keyboard key to repeat when key repeat is enabled")]
    key: Option<String>,
    #[arg(
        long = "interval-ms",
        help = "Fixed delay between repeats in milliseconds"
    )]
    interval_ms: Option<u64>,
    #[arg(
        long = "random-interval-min-ms",
        help = "Minimum delay in milliseconds when random interval is enabled"
    )]
    random_interval_min_ms: Option<u64>,
    #[arg(
        long = "random-interval-max-ms",
        help = "Maximum delay in milliseconds when random interval is enabled"
    )]
    random_interval_max_ms: Option<u64>,
    #[arg(
        long = "click-count",
        help = "Mouse clicks to send on each interval when mouse clicking is enabled"
    )]
    click_count: Option<u32>,
    #[arg(
        long = "mouse-target",
        value_enum,
        help = "Mouse target mode for GUI prefill"
    )]
    mouse_target: Option<MouseTargetModeChoice>,
    #[arg(
        long = "mouse-x",
        help = "Mouse target X coordinate for position or area mode"
    )]
    mouse_x: Option<i32>,
    #[arg(
        long = "mouse-y",
        help = "Mouse target Y coordinate for position or area mode"
    )]
    mouse_y: Option<i32>,
    #[arg(
        long = "area-width",
        help = "Area width in pixels when mouse target is area"
    )]
    area_width: Option<i32>,
    #[arg(
        long = "area-height",
        help = "Area height in pixels when mouse target is area"
    )]
    area_height: Option<i32>,
    #[arg(long, help = "Global hotkey like ctrl+alt+f6 or f8")]
    hotkey: Option<String>,
}

#[derive(Debug)]
struct UiState {
    enable_mouse: bool,
    mouse_button: MouseButtonChoice,
    mouse_click_count: u32,
    mouse_target_mode: MouseTargetModeChoice,
    mouse_position_x: i32,
    mouse_position_y: i32,
    mouse_area_x: i32,
    mouse_area_y: i32,
    mouse_area_width: i32,
    mouse_area_height: i32,
    enable_keyboard: bool,
    repeat_key_index: usize,
    use_random_interval: bool,
    interval_ms: u64,
    random_interval_min_ms: u64,
    random_interval_max_ms: u64,
    pixel_search_x: i32,
    pixel_search_y: i32,
    pixel_search_width: i32,
    pixel_search_height: i32,
    pixel_search_colors: [[u8; 3]; 3],
    pixel_search_color_enabled: [bool; 3],
    pixel_search_tolerance: u8,
    pixel_search_min_cluster: u32,
    hotkey_ctrl: bool,
    hotkey_alt: bool,
    hotkey_shift: bool,
    hotkey_win: bool,
    hotkey_key_index: usize,
}

impl UiState {
    fn default_for_keys(keys: &[KeySpec]) -> Self {
        let default_hotkey = parse_hotkey(DEFAULT_HOTKEY, keys).ok();

        Self {
            enable_mouse: true,
            mouse_button: MouseButtonChoice::Left,
            mouse_click_count: DEFAULT_CLICK_COUNT,
            mouse_target_mode: MouseTargetModeChoice::Cursor,
            mouse_position_x: 0,
            mouse_position_y: 0,
            mouse_area_x: 0,
            mouse_area_y: 0,
            mouse_area_width: DEFAULT_AREA_WIDTH,
            mouse_area_height: DEFAULT_AREA_HEIGHT,
            enable_keyboard: false,
            repeat_key_index: default_key_index(keys, "A"),
            use_random_interval: false,
            interval_ms: DEFAULT_INTERVAL_MS,
            random_interval_min_ms: DEFAULT_RANDOM_INTERVAL_MIN_MS,
            random_interval_max_ms: DEFAULT_RANDOM_INTERVAL_MAX_MS,
            pixel_search_x: 0,
            pixel_search_y: 0,
            pixel_search_width: DEFAULT_PIXEL_SEARCH_WIDTH,
            pixel_search_height: DEFAULT_PIXEL_SEARCH_HEIGHT,
            pixel_search_colors: [[255, 0, 0], [0, 255, 0], [0, 0, 255]],
            pixel_search_color_enabled: [true, false, false],
            pixel_search_tolerance: DEFAULT_PIXEL_TOLERANCE,
            pixel_search_min_cluster: DEFAULT_MIN_CLUSTER_SIZE,
            hotkey_ctrl: default_hotkey
                .as_ref()
                .map(|hotkey| hotkey.modifiers & MOD_CONTROL != 0)
                .unwrap_or(true),
            hotkey_alt: default_hotkey
                .as_ref()
                .map(|hotkey| hotkey.modifiers & MOD_ALT != 0)
                .unwrap_or(true),
            hotkey_shift: default_hotkey
                .as_ref()
                .map(|hotkey| hotkey.modifiers & MOD_SHIFT != 0)
                .unwrap_or(false),
            hotkey_win: default_hotkey
                .as_ref()
                .map(|hotkey| hotkey.modifiers & MOD_WIN != 0)
                .unwrap_or(false),
            hotkey_key_index: default_hotkey
                .as_ref()
                .and_then(|hotkey| find_key_index(keys, &hotkey.key))
                .unwrap_or_else(|| default_key_index(keys, "F6")),
        }
    }

    fn from_cli(cli: Cli, keys: &[KeySpec]) -> Result<Self> {
        let mut state = Self::default_for_keys(keys);

        let mouse_cli_specified = cli.button.is_some()
            || cli.mouse_target.is_some()
            || cli.mouse_x.is_some()
            || cli.mouse_y.is_some()
            || cli.area_width.is_some()
            || cli.area_height.is_some()
            || cli.click_count.is_some();
        let keyboard_cli_specified = cli.key.is_some();

        if cli.interval_ms.is_some()
            && (cli.random_interval_min_ms.is_some() || cli.random_interval_max_ms.is_some())
        {
            bail!(
                "use either --interval-ms or --random-interval-min-ms/--random-interval-max-ms, not both"
            );
        }

        if let Some(interval_ms) = cli.interval_ms {
            state.interval_ms = validate_interval_ms(interval_ms)?;
        }

        match (cli.random_interval_min_ms, cli.random_interval_max_ms) {
            (Some(min_ms), Some(max_ms)) => {
                validate_interval_range(min_ms, max_ms)?;
                state.use_random_interval = true;
                state.random_interval_min_ms = min_ms;
                state.random_interval_max_ms = max_ms;
            }
            (None, None) => {}
            _ => bail!("set both --random-interval-min-ms and --random-interval-max-ms"),
        }

        if let Some(button) = cli.button {
            state.mouse_button = button;
        }

        if let Some(click_count) = cli.click_count {
            state.mouse_click_count = validate_click_count(click_count)?;
        }

        if let Some(key_text) = cli.key {
            let key = parse_key_spec(&key_text, keys)?;
            state.repeat_key_index = find_key_index(keys, &key)
                .context("configured repeat key is not available in the GUI list")?;
        }

        state.mouse_target_mode = match cli.mouse_target {
            Some(target_mode) => target_mode,
            None if cli.area_width.is_some() || cli.area_height.is_some() => {
                MouseTargetModeChoice::Area
            }
            None if cli.mouse_x.is_some() || cli.mouse_y.is_some() => {
                MouseTargetModeChoice::Position
            }
            None => state.mouse_target_mode,
        };

        match state.mouse_target_mode {
            MouseTargetModeChoice::Cursor => {}
            MouseTargetModeChoice::Position => {
                state.mouse_position_x = cli
                    .mouse_x
                    .context("set --mouse-x when mouse target is position")?;
                state.mouse_position_y = cli
                    .mouse_y
                    .context("set --mouse-y when mouse target is position")?;
            }
            MouseTargetModeChoice::Area => {
                state.mouse_area_x = cli
                    .mouse_x
                    .context("set --mouse-x when mouse target is area")?;
                state.mouse_area_y = cli
                    .mouse_y
                    .context("set --mouse-y when mouse target is area")?;
                state.mouse_area_width = cli
                    .area_width
                    .context("set --area-width when mouse target is area")?;
                state.mouse_area_height = cli
                    .area_height
                    .context("set --area-height when mouse target is area")?;
                validate_area_size(state.mouse_area_width, state.mouse_area_height)?;
            }
            MouseTargetModeChoice::PixelSearch => {
                state.pixel_search_x = cli
                    .mouse_x
                    .context("set --mouse-x when mouse target is pixel-search")?;
                state.pixel_search_y = cli
                    .mouse_y
                    .context("set --mouse-y when mouse target is pixel-search")?;
                if let Some(w) = cli.area_width {
                    state.pixel_search_width = w;
                }
                if let Some(h) = cli.area_height {
                    state.pixel_search_height = h;
                }
            }
        }

        match cli.mode {
            Some(ActionModeChoice::Mouse) => {
                state.enable_mouse = true;
                state.enable_keyboard = keyboard_cli_specified;
            }
            Some(ActionModeChoice::Keyboard) => {
                state.enable_mouse = mouse_cli_specified;
                state.enable_keyboard = true;
            }
            None => {
                state.enable_mouse = mouse_cli_specified || !keyboard_cli_specified;
                state.enable_keyboard = keyboard_cli_specified;
            }
        }

        if let Some(hotkey_text) = cli.hotkey {
            let hotkey = parse_hotkey(&hotkey_text, keys)?;
            state.hotkey_ctrl = hotkey.modifiers & MOD_CONTROL != 0;
            state.hotkey_alt = hotkey.modifiers & MOD_ALT != 0;
            state.hotkey_shift = hotkey.modifiers & MOD_SHIFT != 0;
            state.hotkey_win = hotkey.modifiers & MOD_WIN != 0;
            state.hotkey_key_index = find_key_index(keys, &hotkey.key)
                .context("configured hotkey key is not available in the GUI list")?;
        }

        Ok(state)
    }

    fn to_config(&self, keys: &[KeySpec]) -> Result<AppConfig> {
        let hotkey_key = keys
            .get(self.hotkey_key_index)
            .cloned()
            .context("select a hotkey key")?;
        let repeat_key = keys
            .get(self.repeat_key_index)
            .cloned()
            .context("select a repeat key")?;

        let hotkey = HotkeyConfig {
            modifiers: hotkey_modifier_mask(
                self.hotkey_ctrl,
                self.hotkey_alt,
                self.hotkey_shift,
                self.hotkey_win,
            ),
            key: hotkey_key,
        };

        let interval = if self.use_random_interval {
            let (min_ms, max_ms) =
                validate_interval_range(self.random_interval_min_ms, self.random_interval_max_ms)?;
            IntervalSettings::RandomRange { min_ms, max_ms }
        } else {
            IntervalSettings::Fixed {
                interval_ms: validate_interval_ms(self.interval_ms)?,
            }
        };

        let mouse = if self.enable_mouse {
            let click_settings = MouseClickSettings {
                button: self.mouse_button,
                target: match self.mouse_target_mode {
                    MouseTargetModeChoice::Cursor => MouseTarget::Cursor,
                    MouseTargetModeChoice::Position => MouseTarget::Position {
                        x: self.mouse_position_x,
                        y: self.mouse_position_y,
                    },
                    MouseTargetModeChoice::Area => {
                        validate_area_size(self.mouse_area_width, self.mouse_area_height)?;
                        MouseTarget::Area {
                            x: self.mouse_area_x,
                            y: self.mouse_area_y,
                            width: self.mouse_area_width,
                            height: self.mouse_area_height,
                        }
                    }
                    MouseTargetModeChoice::PixelSearch => {
                        validate_area_size(
                            self.pixel_search_width,
                            self.pixel_search_height,
                        )?;
                        MouseTarget::PixelSearch {
                            x: self.pixel_search_x,
                            y: self.pixel_search_y,
                            width: self.pixel_search_width,
                            height: self.pixel_search_height,
                            colors: self.pixel_search_colors.iter()
                                .zip(self.pixel_search_color_enabled.iter())
                                .filter(|(_, enabled)| **enabled)
                                .map(|(c, _)| *c)
                                .collect(),
                            tolerance: self.pixel_search_tolerance,
                            min_cluster: self.pixel_search_min_cluster,
                        }
                    }
                },
                click_count: validate_click_count(self.mouse_click_count)?,
            };
            click_settings.validate()?;
            Some(click_settings)
        } else {
            None
        };

        let actions = ConfiguredActions {
            mouse,
            repeat_key: self.enable_keyboard.then_some(repeat_key),
        };

        if actions.is_empty() {
            bail!("enable mouse click, key repeat, or both");
        }

        interval.validate()?;

        Ok(AppConfig {
            actions,
            interval,
            hotkey,
        })
    }

    fn hotkey_preview(&self, keys: &[KeySpec]) -> String {
        match keys.get(self.hotkey_key_index) {
            Some(key) => {
                let modifiers = hotkey_modifier_mask(
                    self.hotkey_ctrl,
                    self.hotkey_alt,
                    self.hotkey_shift,
                    self.hotkey_win,
                );
                format_hotkey_display(modifiers, &key.label)
            }
            None => String::from("Select a hotkey key"),
        }
    }
}

struct SharedState {
    config: Mutex<AppConfig>,
    running: AtomicBool,
    shutdown: AtomicBool,
}

impl SharedState {
    fn current_config(&self) -> Result<AppConfig> {
        self.config
            .lock()
            .map(|config| config.clone())
            .map_err(|_| anyhow!("runtime state is unavailable"))
    }

    fn replace_config(&self, config: AppConfig) -> Result<()> {
        self.config
            .lock()
            .map(|mut current| {
                *current = config;
            })
            .map_err(|_| anyhow!("runtime state is unavailable"))
    }
}

enum HotkeyCommand {
    Register(HotkeyConfig, Sender<Result<()>>),
    Shutdown,
}

enum EngineEvent {
    RunningChanged(bool),
    Error(String),
}

struct AutomationEngine {
    shared: Arc<SharedState>,
    hotkey_tx: Sender<HotkeyCommand>,
    event_rx: Receiver<EngineEvent>,
    action_handle: Option<JoinHandle<()>>,
    hotkey_handle: Option<JoinHandle<()>>,
}

impl AutomationEngine {
    fn new(initial_config: AppConfig) -> Result<Self> {
        let shared = Arc::new(SharedState {
            config: Mutex::new(initial_config.clone()),
            running: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
        });
        let (hotkey_tx, hotkey_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();

        let action_handle = spawn_action_thread(Arc::clone(&shared), event_tx.clone());
        let hotkey_handle = spawn_hotkey_thread(Arc::clone(&shared), hotkey_rx, event_tx);

        let engine = Self {
            shared,
            hotkey_tx,
            event_rx,
            action_handle: Some(action_handle),
            hotkey_handle: Some(hotkey_handle),
        };

        engine.apply_config(initial_config)?;
        Ok(engine)
    }

    fn apply_config(&self, config: AppConfig) -> Result<()> {
        config.interval.validate()?;

        let (ack_tx, ack_rx) = mpsc::channel();
        self.hotkey_tx
            .send(HotkeyCommand::Register(config.hotkey.clone(), ack_tx))
            .context("failed to send hotkey registration command")?;

        ack_rx
            .recv_timeout(Duration::from_secs(2))
            .context("timed out waiting for hotkey registration")??;

        self.shared.replace_config(config)
    }

    fn set_running(&self, running: bool) {
        self.shared.running.store(running, Ordering::SeqCst);
    }

    fn poll_event(&self) -> Option<EngineEvent> {
        self.event_rx.try_recv().ok()
    }
}

impl Drop for AutomationEngine {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::SeqCst);
        self.shared.shutdown.store(true, Ordering::SeqCst);
        let _ = self.hotkey_tx.send(HotkeyCommand::Shutdown);

        if let Some(handle) = self.hotkey_handle.take() {
            let _ = handle.join();
        }

        if let Some(handle) = self.action_handle.take() {
            let _ = handle.join();
        }
    }
}

struct PendingAreaCapture {
    origin_x: i32,
    origin_y: i32,
    result_rx: Receiver<Result<(i32, i32)>>,
}

/// Waiting for two clicks: origin already captured, destination pending.
struct PendingPixelRegionCapture {
    origin_x: i32,
    origin_y: i32,
    result_rx: Receiver<Result<(i32, i32)>>,
}

/// Waiting for one click to sample the pixel color at that position.
struct PendingColorCapture {
    result_rx: Receiver<Result<(i32, i32)>>,
}

fn default_pixel_search_colors() -> [[u8; 3]; 3] {
    [[255, 0, 0], [0, 255, 0], [0, 0, 255]]
}

fn default_pixel_search_color_enabled() -> [bool; 3] {
    [true, false, false]
}

/// Serializable snapshot of all GUI settings for persistence.
#[derive(Serialize, Deserialize)]
struct SavedSettings {
    enable_mouse: bool,
    mouse_button: String,
    mouse_click_count: u32,
    mouse_target_mode: String,
    mouse_position_x: i32,
    mouse_position_y: i32,
    mouse_area_x: i32,
    mouse_area_y: i32,
    mouse_area_width: i32,
    mouse_area_height: i32,
    enable_keyboard: bool,
    repeat_key_label: String,
    use_random_interval: bool,
    interval_ms: u64,
    random_interval_min_ms: u64,
    random_interval_max_ms: u64,
    pixel_search_x: i32,
    pixel_search_y: i32,
    pixel_search_width: i32,
    pixel_search_height: i32,
    #[serde(default = "default_pixel_search_colors")]
    pixel_search_colors: [[u8; 3]; 3],
    #[serde(default = "default_pixel_search_color_enabled")]
    pixel_search_color_enabled: [bool; 3],
    pixel_search_tolerance: u8,
    pixel_search_min_cluster: u32,
    hotkey_ctrl: bool,
    hotkey_alt: bool,
    hotkey_shift: bool,
    hotkey_win: bool,
    hotkey_key_label: String,
}

impl SavedSettings {
    fn from_ui_state(state: &UiState, keys: &[KeySpec]) -> Self {
        let button_str = match state.mouse_button {
            MouseButtonChoice::Left => "left",
            MouseButtonChoice::Right => "right",
        };
        let target_str = match state.mouse_target_mode {
            MouseTargetModeChoice::Cursor => "cursor",
            MouseTargetModeChoice::Position => "position",
            MouseTargetModeChoice::Area => "area",
            MouseTargetModeChoice::PixelSearch => "pixel-search",
        };
        let repeat_key_label = keys
            .get(state.repeat_key_index)
            .map(|k| k.label.clone())
            .unwrap_or_default();
        let hotkey_key_label = keys
            .get(state.hotkey_key_index)
            .map(|k| k.label.clone())
            .unwrap_or_default();

        Self {
            enable_mouse: state.enable_mouse,
            mouse_button: button_str.to_string(),
            mouse_click_count: state.mouse_click_count,
            mouse_target_mode: target_str.to_string(),
            mouse_position_x: state.mouse_position_x,
            mouse_position_y: state.mouse_position_y,
            mouse_area_x: state.mouse_area_x,
            mouse_area_y: state.mouse_area_y,
            mouse_area_width: state.mouse_area_width,
            mouse_area_height: state.mouse_area_height,
            enable_keyboard: state.enable_keyboard,
            repeat_key_label,
            use_random_interval: state.use_random_interval,
            interval_ms: state.interval_ms,
            random_interval_min_ms: state.random_interval_min_ms,
            random_interval_max_ms: state.random_interval_max_ms,
            pixel_search_x: state.pixel_search_x,
            pixel_search_y: state.pixel_search_y,
            pixel_search_width: state.pixel_search_width,
            pixel_search_height: state.pixel_search_height,
            pixel_search_colors: state.pixel_search_colors,
            pixel_search_color_enabled: state.pixel_search_color_enabled,
            pixel_search_tolerance: state.pixel_search_tolerance,
            pixel_search_min_cluster: state.pixel_search_min_cluster,
            hotkey_ctrl: state.hotkey_ctrl,
            hotkey_alt: state.hotkey_alt,
            hotkey_shift: state.hotkey_shift,
            hotkey_win: state.hotkey_win,
            hotkey_key_label,
        }
    }

    fn apply_to_ui_state(&self, state: &mut UiState, keys: &[KeySpec]) {
        state.enable_mouse = self.enable_mouse;
        state.mouse_button = match self.mouse_button.as_str() {
            "right" => MouseButtonChoice::Right,
            _ => MouseButtonChoice::Left,
        };
        state.mouse_click_count = self.mouse_click_count;
        state.mouse_target_mode = match self.mouse_target_mode.as_str() {
            "position" => MouseTargetModeChoice::Position,
            "area" => MouseTargetModeChoice::Area,
            "pixel-search" => MouseTargetModeChoice::PixelSearch,
            _ => MouseTargetModeChoice::Cursor,
        };
        state.mouse_position_x = self.mouse_position_x;
        state.mouse_position_y = self.mouse_position_y;
        state.mouse_area_x = self.mouse_area_x;
        state.mouse_area_y = self.mouse_area_y;
        state.mouse_area_width = self.mouse_area_width;
        state.mouse_area_height = self.mouse_area_height;
        state.enable_keyboard = self.enable_keyboard;
        if let Some(idx) = keys.iter().position(|k| k.label == self.repeat_key_label) {
            state.repeat_key_index = idx;
        }
        state.use_random_interval = self.use_random_interval;
        state.interval_ms = self.interval_ms;
        state.random_interval_min_ms = self.random_interval_min_ms;
        state.random_interval_max_ms = self.random_interval_max_ms;
        state.pixel_search_x = self.pixel_search_x;
        state.pixel_search_y = self.pixel_search_y;
        state.pixel_search_width = self.pixel_search_width;
        state.pixel_search_height = self.pixel_search_height;
        state.pixel_search_colors = self.pixel_search_colors;
        state.pixel_search_color_enabled = self.pixel_search_color_enabled;
        state.pixel_search_tolerance = self.pixel_search_tolerance;
        state.pixel_search_min_cluster = self.pixel_search_min_cluster;
        state.hotkey_ctrl = self.hotkey_ctrl;
        state.hotkey_alt = self.hotkey_alt;
        state.hotkey_shift = self.hotkey_shift;
        state.hotkey_win = self.hotkey_win;
        if let Some(idx) = keys.iter().position(|k| k.label == self.hotkey_key_label) {
            state.hotkey_key_index = idx;
        }
    }
}

fn settings_path() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|appdata| {
        std::path::PathBuf::from(appdata)
            .join("autoclicker")
            .join("settings.json")
    })
}

fn load_saved_settings() -> Option<SavedSettings> {
    let path = settings_path()?;
    let data = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&data).ok()
}

fn save_settings(state: &UiState, keys: &[KeySpec]) {
    if let Some(path) = settings_path() {
        let saved = SavedSettings::from_ui_state(state, keys);
        if let Ok(json) = serde_json::to_string_pretty(&saved) {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, json);
        }
    }
}

struct AutoClickerApp {
    supported_keys: Vec<KeySpec>,
    form: UiState,
    applied_config: AppConfig,
    engine: AutomationEngine,
    running: bool,
    status_message: String,
    pending_area_capture: Option<PendingAreaCapture>,
    pending_pixel_region_capture: Option<PendingPixelRegionCapture>,
    pending_color_capture: Option<PendingColorCapture>,
    color_pick_slot: usize,
}

impl AutoClickerApp {
    fn try_new(cli: Cli) -> Result<Self> {
        let supported_keys = supported_keys();
        let mut form = UiState::from_cli(cli, &supported_keys)?;

        // Load saved settings if no CLI args override them.
        if let Some(saved) = load_saved_settings() {
            saved.apply_to_ui_state(&mut form, &supported_keys);
        }

        let applied_config = form.to_config(&supported_keys)?;
        let engine = AutomationEngine::new(applied_config.clone())?;

        Ok(Self {
            supported_keys,
            form,
            applied_config: applied_config.clone(),
            engine,
            running: false,
            status_message: build_ready_message(&applied_config),
            pending_area_capture: None,
            pending_pixel_region_capture: None,
            pending_color_capture: None,
            color_pick_slot: 0,
        })
    }

    fn apply_form(&mut self, start_after_apply: bool) {
        save_settings(&self.form, &self.supported_keys);
        match self.form.to_config(&self.supported_keys) {
            Ok(config) => match self.engine.apply_config(config.clone()) {
                Ok(()) => {
                    self.applied_config = config;
                    if start_after_apply {
                        self.engine.set_running(true);
                        self.running = true;
                        self.status_message = build_running_message(&self.applied_config);
                    } else if self.running {
                        self.status_message = build_running_message(&self.applied_config);
                    } else {
                        self.status_message = build_ready_message(&self.applied_config);
                    }
                }
                Err(error) => {
                    self.status_message = format!("Error: {error:#}");
                }
            },
            Err(error) => {
                self.status_message = format!("Error: {error:#}");
            }
        }
    }

    fn stop_running(&mut self) {
        self.engine.set_running(false);
        self.running = false;
        self.status_message = build_stopped_message(&self.applied_config);
    }

    fn capture_cursor_for_position(&mut self) {
        match get_cursor_position() {
            Ok((x, y)) => {
                self.form.mouse_position_x = x;
                self.form.mouse_position_y = y;
                self.status_message = format!(
                    "Captured current cursor for fixed position: ({x}, {y}). Click Apply Settings to use it."
                );
            }
            Err(error) => {
                self.status_message = format!("Error: {error:#}");
            }
        }
    }

    fn capture_cursor_for_area_origin(&mut self) {
        if self.pending_area_capture.is_some() {
            self.status_message =
                String::from("Already waiting for the destination click for the random area.");
            return;
        }

        match get_cursor_position() {
            Ok((x, y)) => {
                let (result_tx, result_rx) = mpsc::channel();
                thread::spawn(move || {
                    let result = wait_for_next_mouse_click_position();
                    let _ = result_tx.send(result);
                });

                self.pending_area_capture = Some(PendingAreaCapture {
                    origin_x: x,
                    origin_y: y,
                    result_rx,
                });
                self.status_message = format!(
                    "Area origin captured at ({x}, {y}). Click the destination point anywhere to finish the random area."
                );
            }
            Err(error) => {
                self.status_message = format!("Error: {error:#}");
            }
        }
    }

    fn drain_pending_area_capture(&mut self) {
        let result = match self.pending_area_capture.as_ref() {
            Some(pending_capture) => match pending_capture.result_rx.try_recv() {
                Ok(result) => Some((pending_capture.origin_x, pending_capture.origin_y, result)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some((
                    pending_capture.origin_x,
                    pending_capture.origin_y,
                    Err(anyhow!("area destination capture was interrupted")),
                )),
            },
            None => None,
        };

        if let Some((origin_x, origin_y, result)) = result {
            self.pending_area_capture = None;

            match result {
                Ok((destination_x, destination_y)) => {
                    match rectangle_from_points(origin_x, origin_y, destination_x, destination_y) {
                        Ok((x, y, width, height)) => {
                            self.form.mouse_target_mode = MouseTargetModeChoice::Area;
                            self.form.mouse_area_x = x;
                            self.form.mouse_area_y = y;
                            self.form.mouse_area_width = width;
                            self.form.mouse_area_height = height;
                            self.status_message = format!(
                                "Captured random area from ({origin_x}, {origin_y}) to ({destination_x}, {destination_y}). Click Apply Settings to use it."
                            );
                        }
                        Err(error) => {
                            self.status_message = format!("Error: {error:#}");
                        }
                    }
                }
                Err(error) => {
                    self.status_message = format!("Error: {error:#}");
                }
            }
        }
    }

    fn drain_engine_events(&mut self) {
        while let Some(event) = self.engine.poll_event() {
            match event {
                EngineEvent::RunningChanged(running) => {
                    self.running = running;
                    self.status_message = if running {
                        build_running_message(&self.applied_config)
                    } else {
                        build_stopped_message(&self.applied_config)
                    };
                }
                EngineEvent::Error(message) => {
                    self.running = false;
                    self.status_message = format!("Error: {message}");
                }
            }
        }
    }

    fn start_pixel_region_capture(&mut self) {
        if self.pending_pixel_region_capture.is_some() {
            self.status_message =
                String::from("Already waiting for the destination click for pixel search region.");
            return;
        }

        match get_cursor_position() {
            Ok((x, y)) => {
                let (result_tx, result_rx) = mpsc::channel();
                thread::spawn(move || {
                    let result = wait_for_next_mouse_click_position();
                    let _ = result_tx.send(result);
                });

                self.pending_pixel_region_capture = Some(PendingPixelRegionCapture {
                    origin_x: x,
                    origin_y: y,
                    result_rx,
                });
                self.status_message = format!(
                    "Region origin captured at ({x}, {y}). Click the destination corner to define the search area."
                );
            }
            Err(error) => {
                self.status_message = format!("Error: {error:#}");
            }
        }
    }

    fn drain_pending_pixel_region_capture(&mut self) {
        let result = match self.pending_pixel_region_capture.as_ref() {
            Some(pending) => match pending.result_rx.try_recv() {
                Ok(result) => Some((pending.origin_x, pending.origin_y, result)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some((
                    pending.origin_x,
                    pending.origin_y,
                    Err(anyhow!("pixel region destination capture was interrupted")),
                )),
            },
            None => None,
        };

        if let Some((origin_x, origin_y, result)) = result {
            self.pending_pixel_region_capture = None;

            match result {
                Ok((dest_x, dest_y)) => {
                    match rectangle_from_points(origin_x, origin_y, dest_x, dest_y) {
                        Ok((x, y, width, height)) => {
                            self.form.pixel_search_x = x;
                            self.form.pixel_search_y = y;
                            self.form.pixel_search_width = width;
                            self.form.pixel_search_height = height;
                            self.status_message = format!(
                                "Pixel search region set from ({origin_x}, {origin_y}) to ({dest_x}, {dest_y}): {width}×{height}."
                            );
                        }
                        Err(error) => {
                            self.status_message = format!("Error: {error:#}");
                        }
                    }
                }
                Err(error) => {
                    self.status_message = format!("Error: {error:#}");
                }
            }
        }
    }

    fn start_color_capture(&mut self) {
        if self.pending_color_capture.is_some() {
            self.status_message =
                String::from("Already waiting for a click to pick a color.");
            return;
        }

        let (result_tx, result_rx) = mpsc::channel();
        thread::spawn(move || {
            let result = wait_for_next_mouse_click_position();
            let _ = result_tx.send(result);
        });

        self.pending_color_capture = Some(PendingColorCapture { result_rx });
        self.status_message =
            String::from("Click anywhere on screen to pick the pixel color at that position.");
    }

    fn drain_pending_color_capture(&mut self) {
        let result = match self.pending_color_capture.as_ref() {
            Some(pending) => match pending.result_rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(anyhow!("color capture was interrupted")))
                }
            },
            None => None,
        };

        if let Some(result) = result {
            self.pending_color_capture = None;

            match result {
                Ok((x, y)) => match get_pixel_color_at(x, y) {
                    Ok(Some((r, g, b))) => {
                        let slot = self.color_pick_slot;
                        self.form.pixel_search_colors[slot] = [r, g, b];
                        self.form.pixel_search_color_enabled[slot] = true;
                        self.status_message = format!(
                            "Picked color #{} RGB({r}, {g}, {b}) at ({x}, {y}).",
                            slot + 1
                        );
                    }
                    Ok(None) => {
                        self.status_message =
                            String::from("Could not read pixel color at that position.");
                    }
                    Err(error) => {
                        self.status_message = format!("Error: {error:#}");
                    }
                },
                Err(error) => {
                    self.status_message = format!("Error: {error:#}");
                }
            }
        }
    }
}

fn configure_visuals(ctx: &egui::Context) {
    let mut style = (*ctx.global_style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    let rounding = egui::CornerRadius::same(5);
    style.visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(4);
    style.visuals.widgets.inactive.corner_radius = rounding;
    style.visuals.widgets.hovered.corner_radius = rounding;
    style.visuals.widgets.active.corner_radius = rounding;
    style.visuals.widgets.open.corner_radius = rounding;
    style.visuals.window_corner_radius = egui::CornerRadius::same(8);
    ctx.set_global_style(style);
}

impl App for AutoClickerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut Frame) {
        self.drain_pending_area_capture();
        self.drain_pending_pixel_region_capture();
        self.drain_pending_color_capture();
        self.drain_engine_events();

        egui::CentralPanel::default().show_inside(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            // Status banner
            {
                let (banner_fill, banner_label) = if self.running {
                    (egui::Color32::from_rgb(35, 134, 54), "⏺  RUNNING")
                } else {
                    (egui::Color32::from_rgb(72, 78, 87), "⏸  IDLE")
                };
                egui::Frame::new()
                    .fill(banner_fill)
                    .corner_radius(6.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(banner_label)
                                    .color(egui::Color32::WHITE)
                                    .strong()
                                    .size(15.0),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Hotkey: {}",
                                            self.applied_config.hotkey.display()
                                        ))
                                        .color(egui::Color32::from_rgba_unmultiplied(
                                            255, 255, 255, 200,
                                        ))
                                        .size(12.0),
                                    );
                                },
                            );
                        });
                    });
            }

            ui.add_space(8.0);
            ui.label(egui::RichText::new("🖱  Mouse Click").strong().size(14.0));
            ui.add_space(2.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.form.enable_mouse, "Enable mouse clicking");
                ui.add_enabled_ui(self.form.enable_mouse, |ui| {
                    egui::Grid::new("mouse_click_grid")
                        .num_columns(2)
                        .spacing([16.0, 10.0])
                        .show(ui, |ui| {
                            ui.label("Button");
                            egui::ComboBox::from_id_salt("mouse_button")
                                .selected_text(self.form.mouse_button.ui_label())
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.form.mouse_button,
                                        MouseButtonChoice::Left,
                                        MouseButtonChoice::Left.ui_label(),
                                    );
                                    ui.selectable_value(
                                        &mut self.form.mouse_button,
                                        MouseButtonChoice::Right,
                                        MouseButtonChoice::Right.ui_label(),
                                    );
                                });
                            ui.end_row();

                            ui.label("Clicks per interval");
                            ui.add(
                                egui::DragValue::new(&mut self.form.mouse_click_count)
                                    .range(1..=100)
                                    .speed(1.0),
                            );
                            ui.end_row();

                            ui.label("Target");
                            egui::ComboBox::from_id_salt("mouse_target_mode")
                                .selected_text(self.form.mouse_target_mode.ui_label())
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.form.mouse_target_mode,
                                        MouseTargetModeChoice::Cursor,
                                        MouseTargetModeChoice::Cursor.ui_label(),
                                    );
                                    ui.selectable_value(
                                        &mut self.form.mouse_target_mode,
                                        MouseTargetModeChoice::Position,
                                        MouseTargetModeChoice::Position.ui_label(),
                                    );
                                    ui.selectable_value(
                                        &mut self.form.mouse_target_mode,
                                        MouseTargetModeChoice::Area,
                                        MouseTargetModeChoice::Area.ui_label(),
                                    );
                                    ui.selectable_value(
                                        &mut self.form.mouse_target_mode,
                                        MouseTargetModeChoice::PixelSearch,
                                        MouseTargetModeChoice::PixelSearch.ui_label(),
                                    );
                                });
                            ui.end_row();

                            match self.form.mouse_target_mode {
                                MouseTargetModeChoice::Cursor => {
                                    ui.label("Target info");
                                    ui.label("Clicks at the current cursor position.");
                                    ui.end_row();
                                }
                                MouseTargetModeChoice::Position => {
                                    ui.label("Position");
                                    ui.horizontal(|ui| {
                                        ui.label("X");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.mouse_position_x)
                                                .speed(1.0),
                                        );
                                        ui.label("Y");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.mouse_position_y)
                                                .speed(1.0),
                                        );
                                    });
                                    ui.end_row();

                                    ui.label("");
                                    if ui
                                        .button("📍 Record Current Cursor")
                                        .on_hover_text("Capture the current mouse position")
                                        .clicked()
                                    {
                                        self.capture_cursor_for_position();
                                    }
                                    ui.end_row();
                                }
                                MouseTargetModeChoice::Area => {
                                    ui.label("Area origin");
                                    ui.horizontal(|ui| {
                                        ui.label("X");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.mouse_area_x)
                                                .speed(1.0),
                                        );
                                        ui.label("Y");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.mouse_area_y)
                                                .speed(1.0),
                                        );
                                    });
                                    ui.end_row();

                                    ui.label("");
                                    let capture_label = if self.pending_area_capture.is_some() {
                                        "⏳ Waiting for Destination Click..."
                                    } else {
                                        "📍 Capture Area (Cursor → Click Destination)"
                                    };
                                    if ui
                                        .add_enabled(
                                            self.pending_area_capture.is_none(),
                                            egui::Button::new(capture_label),
                                        )
                                        .on_hover_text(
                                            "Use current cursor as origin, then click the destination corner",
                                        )
                                        .clicked()
                                    {
                                        self.capture_cursor_for_area_origin();
                                    }
                                    ui.end_row();

                                    ui.label("Area size");
                                    ui.horizontal(|ui| {
                                        ui.label("Width");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.mouse_area_width)
                                                .range(1..=10_000)
                                                .speed(1.0),
                                        );
                                        ui.label("Height");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.mouse_area_height)
                                                .range(1..=10_000)
                                                .speed(1.0),
                                        );
                                    });
                                    ui.end_row();
                                }
                                MouseTargetModeChoice::PixelSearch => {
                                    ui.label("Search region");
                                    ui.horizontal(|ui| {
                                        ui.label("X");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.pixel_search_x)
                                                .speed(1.0),
                                        );
                                        ui.label("Y");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.pixel_search_y)
                                                .speed(1.0),
                                        );
                                    });
                                    ui.end_row();

                                    ui.label("Region size");
                                    ui.horizontal(|ui| {
                                        ui.label("Width");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.pixel_search_width)
                                                .range(1..=10_000)
                                                .speed(1.0),
                                        );
                                        ui.label("Height");
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.pixel_search_height)
                                                .range(1..=10_000)
                                                .speed(1.0),
                                        );
                                    });
                                    ui.end_row();

                                    // Multi-color slots (up to 3)
                                    for slot in 0..3usize {
                                        let slot_label = format!("Color #{}", slot + 1);
                                        if slot == 0 {
                                            ui.label(&slot_label);
                                        } else {
                                            ui.horizontal(|ui| {
                                                ui.checkbox(
                                                    &mut self.form.pixel_search_color_enabled[slot],
                                                    &slot_label,
                                                );
                                            });
                                        }
                                        let enabled = self.form.pixel_search_color_enabled[slot];
                                        ui.add_enabled_ui(enabled, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.label("R");
                                                ui.add(
                                                    egui::DragValue::new(&mut self.form.pixel_search_colors[slot][0])
                                                        .range(0..=255)
                                                        .speed(0.5),
                                                );
                                                ui.label("G");
                                                ui.add(
                                                    egui::DragValue::new(&mut self.form.pixel_search_colors[slot][1])
                                                        .range(0..=255)
                                                        .speed(0.5),
                                                );
                                                ui.label("B");
                                                ui.add(
                                                    egui::DragValue::new(&mut self.form.pixel_search_colors[slot][2])
                                                        .range(0..=255)
                                                        .speed(0.5),
                                                );
                                                let [r, g, b] = self.form.pixel_search_colors[slot];
                                                let preview_color = egui::Color32::from_rgb(r, g, b);
                                                let (rect, _) = ui.allocate_exact_size(
                                                    egui::vec2(20.0, 20.0),
                                                    egui::Sense::hover(),
                                                );
                                                ui.painter().rect_filled(rect, 3.0, preview_color);

                                                if self.pending_color_capture.is_none()
                                                    && ui.small_button("🎨").on_hover_text("Pick this color from screen").clicked()
                                                {
                                                    self.color_pick_slot = slot;
                                                    self.start_color_capture();
                                                }
                                            });
                                        });
                                        ui.end_row();
                                    }

                                    ui.label("Tolerance");
                                    ui.add(
                                        egui::DragValue::new(&mut self.form.pixel_search_tolerance)
                                            .range(0..=255)
                                            .speed(0.5),
                                    );
                                    ui.end_row();

                                    ui.label("Min cluster");
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::DragValue::new(&mut self.form.pixel_search_min_cluster)
                                                .range(1..=100_000)
                                                .speed(1.0),
                                        );
                                        ui.label(
                                            egui::RichText::new("px").weak(),
                                        );
                                    });
                                    ui.end_row();

                                    ui.label("");
                                    let region_capture_label = if self.pending_pixel_region_capture.is_some() {
                                        "⏳ Click destination corner..."
                                    } else {
                                        "📍 Capture Search Region (Cursor → Click)"
                                    };
                                    if ui
                                        .add_enabled(
                                            self.pending_pixel_region_capture.is_none(),
                                            egui::Button::new(region_capture_label),
                                        )
                                        .on_hover_text(
                                            "Use current cursor as origin, then click the destination corner to define the search rectangle",
                                        )
                                        .clicked()
                                    {
                                        self.start_pixel_region_capture();
                                    }
                                    ui.end_row();

                                    if self.pending_color_capture.is_some() {
                                        ui.label("");
                                        ui.label(
                                            egui::RichText::new(
                                                format!("⏳ Click a pixel to sample color #{}...", self.color_pick_slot + 1),
                                            )
                                            .italics(),
                                        );
                                        ui.end_row();
                                    }

                                    ui.label("");
                                    ui.label(
                                        egui::RichText::new(
                                            "ℹ Finds the largest cluster of matching pixels (any enabled color) and clicks its center.",
                                        )
                                        .weak()
                                        .small(),
                                    );
                                    ui.end_row();
                                }
                            }
                        });
                });
            });

            ui.add_space(8.0);
            ui.label(egui::RichText::new("⌨  Key Repeat").strong().size(14.0));
            ui.add_space(2.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.form.enable_keyboard, "Enable key repeating");
                ui.add_enabled_ui(self.form.enable_keyboard, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Repeat key");
                        render_key_combo(
                            ui,
                            "repeat_key",
                            &self.supported_keys,
                            &mut self.form.repeat_key_index,
                        );
                    });
                });
            });

            ui.add_space(8.0);
            ui.label(egui::RichText::new("⏱  Timing").strong().size(14.0));
            ui.add_space(2.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.form.use_random_interval, "Use random interval range");

                egui::Grid::new("timing_grid")
                    .num_columns(2)
                    .spacing([16.0, 10.0])
                    .show(ui, |ui| {
                        if self.form.use_random_interval {
                            ui.label("Minimum (ms)");
                            ui.add(
                                egui::DragValue::new(&mut self.form.random_interval_min_ms)
                                    .range(1..=60_000)
                                    .speed(1.0),
                            );
                            ui.end_row();

                            ui.label("Maximum (ms)");
                            ui.add(
                                egui::DragValue::new(&mut self.form.random_interval_max_ms)
                                    .range(1..=60_000)
                                    .speed(1.0),
                            );
                            ui.end_row();
                        } else {
                            ui.label("Interval (ms)");
                            ui.add(
                                egui::DragValue::new(&mut self.form.interval_ms)
                                    .range(1..=60_000)
                                    .speed(1.0),
                            );
                            ui.end_row();
                        }
                    });
            });

            ui.add_space(8.0);
            ui.label(egui::RichText::new("🔑  Global Hotkey").strong().size(14.0));
            ui.add_space(2.0);
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.form.hotkey_ctrl, "Ctrl");
                    ui.checkbox(&mut self.form.hotkey_alt, "Alt");
                    ui.checkbox(&mut self.form.hotkey_shift, "Shift");
                    ui.checkbox(&mut self.form.hotkey_win, "Win");
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Key");
                    render_key_combo(
                        ui,
                        "hotkey_key",
                        &self.supported_keys,
                        &mut self.form.hotkey_key_index,
                    );
                });
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Preview: {}",
                        self.form.hotkey_preview(&self.supported_keys)
                    ))
                    .weak(),
                );
            });

            if !self.form.enable_mouse && !self.form.enable_keyboard {
                ui.add_space(6.0);
                ui.colored_label(
                    egui::Color32::from_rgb(220, 80, 80),
                    "⚠ Enable at least one action.",
                );
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let btn_height = 32.0;
                if self.running {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("⏹  Stop")
                                    .strong()
                                    .size(14.0)
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(200, 50, 50))
                            .min_size(egui::vec2(110.0, btn_height)),
                        )
                        .clicked()
                    {
                        self.stop_running();
                    }
                } else if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("▶  Start")
                                .strong()
                                .size(14.0)
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(35, 134, 54))
                        .min_size(egui::vec2(110.0, btn_height)),
                    )
                    .clicked()
                {
                    self.apply_form(true);
                }
                if ui
                    .add(
                        egui::Button::new("Apply Settings")
                            .min_size(egui::vec2(0.0, btn_height)),
                    )
                    .on_hover_text("Save current settings without starting")
                    .clicked()
                {
                    self.apply_form(false);
                }
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            {
                let status_color = if self.status_message.starts_with("Error") {
                    egui::Color32::from_rgb(220, 80, 80)
                } else if self.running {
                    egui::Color32::from_rgb(80, 200, 120)
                } else {
                    ui.visuals().text_color()
                };
                ui.label(
                    egui::RichText::new(format!("Status: {}", self.status_message))
                        .color(status_color)
                        .size(12.0),
                );
            }
            ui.add_space(4.0);
            if self.form.enable_keyboard {
                ui.label(
                    egui::RichText::new(
                        "ℹ Key repeat sends the selected key to whichever window is focused.",
                    )
                    .weak()
                    .size(11.0),
                );
            }
            if self.form.enable_mouse && self.form.enable_keyboard {
                ui.label(
                    egui::RichText::new(
                        "ℹ Both enabled: each tick runs mouse clicks and key press together.",
                    )
                    .weak()
                    .size(11.0),
                );
            }
            if self.form.enable_mouse && self.form.mouse_target_mode == MouseTargetModeChoice::Area
            {
                ui.label(
                    egui::RichText::new(
                        "ℹ Random area: picks a new point inside the rectangle for each click.",
                    )
                    .weak()
                    .size(11.0),
                );
            }
            }); // ScrollArea
        }); // CentralPanel

        ui.ctx()
            .request_repaint_after(Duration::from_millis(UI_REPAINT_MS));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        save_settings(&self.form, &self.supported_keys);
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Error: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let app = AutoClickerApp::try_new(Cli::parse())?;
    let mut app_holder = Some(app);

    let native_options = NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([660.0, 780.0])
            .with_min_inner_size([580.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Autoclicker",
        native_options,
        Box::new(move |creation_context| {
            configure_visuals(&creation_context.egui_ctx);
            Ok(Box::new(
                app_holder
                    .take()
                    .expect("application should only be created once"),
            ))
        }),
    )
    .map_err(|error| anyhow!(error.to_string()))
}

fn render_key_combo(ui: &mut egui::Ui, id: &str, keys: &[KeySpec], selected_index: &mut usize) {
    let selected_text = keys
        .get(*selected_index)
        .map(|key| key.label.as_str())
        .unwrap_or("Select key");

    egui::ComboBox::from_id_salt(id)
        .selected_text(selected_text)
        .show_ui(ui, |ui| {
            for (index, key) in keys.iter().enumerate() {
                ui.selectable_value(selected_index, index, &key.label);
            }
        });
}

fn spawn_action_thread(shared: Arc<SharedState>, event_tx: Sender<EngineEvent>) -> JoinHandle<()> {
    thread::spawn(move || {
        while !shared.shutdown.load(Ordering::SeqCst) {
            if shared.running.load(Ordering::SeqCst) {
                let config = match shared.current_config() {
                    Ok(config) => config,
                    Err(error) => {
                        let _ = event_tx.send(EngineEvent::Error(error.to_string()));
                        break;
                    }
                };

                if let Err(error) = send_actions(&config.actions) {
                    shared.running.store(false, Ordering::SeqCst);
                    let _ = event_tx.send(EngineEvent::Error(error.to_string()));
                    continue;
                }

                wait_for_next_action(
                    config.interval.next_delay_ms(),
                    &shared.running,
                    &shared.shutdown,
                );
            } else {
                thread::sleep(Duration::from_millis(IDLE_POLL_MS));
            }
        }
    })
}

fn spawn_hotkey_thread(
    shared: Arc<SharedState>,
    command_rx: Receiver<HotkeyCommand>,
    event_tx: Sender<EngineEvent>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut bootstrap = unsafe { zeroed::<MSG>() };
        unsafe {
            PeekMessageW(&mut bootstrap, null_mut(), 0, 0, PM_NOREMOVE);
        }

        let mut current_hotkey: Option<HotkeyConfig> = None;
        let mut message = unsafe { zeroed::<MSG>() };

        loop {
            while let Ok(command) = command_rx.try_recv() {
                match command {
                    HotkeyCommand::Register(hotkey, ack_tx) => {
                        let registration = replace_hotkey_registration(&mut current_hotkey, hotkey);
                        let _ = ack_tx.send(registration);
                    }
                    HotkeyCommand::Shutdown => {
                        unregister_registered_hotkey(&mut current_hotkey);
                        return;
                    }
                }
            }

            if shared.shutdown.load(Ordering::SeqCst) {
                unregister_registered_hotkey(&mut current_hotkey);
                return;
            }

            while unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if message.message == WM_HOTKEY && message.wParam == HOTKEY_ID as usize {
                    let new_running = !shared.running.load(Ordering::SeqCst);
                    shared.running.store(new_running, Ordering::SeqCst);
                    let _ = event_tx.send(EngineEvent::RunningChanged(new_running));
                }
            }

            thread::sleep(Duration::from_millis(IDLE_POLL_MS));
        }
    })
}

fn replace_hotkey_registration(
    current_hotkey: &mut Option<HotkeyConfig>,
    new_hotkey: HotkeyConfig,
) -> Result<()> {
    let previous_hotkey = current_hotkey.clone();

    unregister_registered_hotkey(current_hotkey);

    match register_system_hotkey(&new_hotkey) {
        Ok(()) => {
            *current_hotkey = Some(new_hotkey);
            Ok(())
        }
        Err(error) => {
            if let Some(previous_hotkey) = previous_hotkey {
                if register_system_hotkey(&previous_hotkey).is_ok() {
                    *current_hotkey = Some(previous_hotkey);
                }
            }

            Err(error)
        }
    }
}

fn register_system_hotkey(hotkey: &HotkeyConfig) -> Result<()> {
    let modifiers = hotkey.modifiers | MOD_NOREPEAT;
    let registered = unsafe { RegisterHotKey(null_mut(), HOTKEY_ID, modifiers, hotkey.key.code) };

    if registered == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to register hotkey {}", hotkey.display()));
    }

    Ok(())
}

fn unregister_registered_hotkey(current_hotkey: &mut Option<HotkeyConfig>) {
    if current_hotkey.is_some() {
        unsafe {
            UnregisterHotKey(null_mut(), HOTKEY_ID);
        }
        *current_hotkey = None;
    }
}

fn send_actions(actions: &ConfiguredActions) -> Result<()> {
    if actions.is_empty() {
        bail!("enable mouse click, key repeat, or both");
    }

    if let Some(mouse) = &actions.mouse {
        send_mouse_clicks(mouse)?;
    }

    if let Some(key) = &actions.repeat_key {
        send_key_press(key)?;
    }

    Ok(())
}

fn send_mouse_clicks(settings: &MouseClickSettings) -> Result<()> {
    settings.validate()?;

    for click_index in 0..settings.click_count {
        if !settings.target.move_cursor()? {
            break;
        }

        let (down_flag, up_flag) = settings.button.event_flags();
        let click_inputs = [mouse_input(down_flag), mouse_input(up_flag)];
        send_inputs(&click_inputs).context("failed to send mouse click")?;

        if click_index + 1 < settings.click_count {
            thread::sleep(Duration::from_millis(MULTI_CLICK_GAP_MS));
        }
    }

    Ok(())
}

fn send_key_press(key: &KeySpec) -> Result<()> {
    let base_flags = if key.extended {
        KEYEVENTF_EXTENDEDKEY
    } else {
        0
    };
    let inputs = [
        keyboard_input(key.code as u16, base_flags),
        keyboard_input(key.code as u16, base_flags | KEYEVENTF_KEYUP),
    ];
    send_inputs(&inputs).with_context(|| format!("failed to repeat key {}", key.label))
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    if sent != inputs.len() as u32 {
        return Err(std::io::Error::last_os_error()).context("SendInput reported a partial write");
    }

    Ok(())
}

fn mouse_input(flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn keyboard_input(virtual_key: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: virtual_key,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn set_cursor_position(x: i32, y: i32) -> Result<()> {
    let moved = unsafe { SetCursorPos(x, y) };
    if moved == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to move cursor to ({x}, {y})"));
    }

    Ok(())
}

fn get_cursor_position() -> Result<(i32, i32)> {
    let mut point = POINT { x: 0, y: 0 };
    let got_point = unsafe { GetCursorPos(&mut point) };

    if got_point == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to read the current cursor position");
    }

    Ok((point.x, point.y))
}

/// Read the color of the pixel under the current cursor position.
fn get_pixel_color_at(x: i32, y: i32) -> Result<Option<(u8, u8, u8)>> {
    unsafe {
        let hdc = GetDC(std::ptr::null_mut());
        if hdc.is_null() {
            return Err(std::io::Error::last_os_error()).context("GetDC failed");
        }
        let color = GetPixel(hdc, x, y);
        ReleaseDC(std::ptr::null_mut(), hdc);
        const CLR_INVALID: u32 = 0xFFFFFFFF;
        if color == CLR_INVALID {
            return Ok(None);
        }
        let r = (color & 0xFF) as u8;
        let g = ((color >> 8) & 0xFF) as u8;
        let b = ((color >> 16) & 0xFF) as u8;
        Ok(Some((r, g, b)))
    }
}

/// Scan a screen region for clusters of pixels matching any of the given `colors` within
/// `tolerance` per channel. Uses flood-fill to group adjacent matching pixels into clusters.
/// Returns the **center of the largest cluster** that meets `min_cluster` size, or `None`.
fn pixel_search_screen(
    region_x: i32,
    region_y: i32,
    width: i32,
    height: i32,
    colors: &[[u8; 3]],
    tolerance: u8,
    min_cluster: u32,
) -> Result<Option<(i32, i32)>> {
    if width <= 0 || height <= 0 || colors.is_empty() {
        return Ok(None);
    }

    let buf = capture_screen_region(region_x, region_y, width, height)?;
    let w = width as usize;
    let h = height as usize;
    let tol = tolerance as i16;

    // Build a boolean grid of matching pixels (match ANY of the target colors).
    let mut matched = vec![false; w * h];
    for py in 0..h {
        for px in 0..w {
            let idx = (py * w + px) * 4;
            let pb = buf[idx] as i16;
            let pg = buf[idx + 1] as i16;
            let pr = buf[idx + 2] as i16;
            for &[tr, tg, tb] in colors {
                if (pr - tr as i16).abs() <= tol
                    && (pg - tg as i16).abs() <= tol
                    && (pb - tb as i16).abs() <= tol
                {
                    matched[py * w + px] = true;
                    break;
                }
            }
        }
    }

    // Flood-fill to find clusters; track the largest one.
    let mut visited = vec![false; w * h];
    let mut best_center_x: i64 = 0;
    let mut best_center_y: i64 = 0;
    let mut best_size: u32 = 0;
    let mut queue: Vec<(usize, usize)> = Vec::new();

    for start_y in 0..h {
        for start_x in 0..w {
            let start_idx = start_y * w + start_x;
            if !matched[start_idx] || visited[start_idx] {
                continue;
            }

            // BFS flood-fill from this pixel.
            queue.clear();
            queue.push((start_x, start_y));
            visited[start_idx] = true;
            let mut sum_x: i64 = 0;
            let mut sum_y: i64 = 0;
            let mut count: u32 = 0;

            while let Some((cx, cy)) = queue.pop() {
                sum_x += cx as i64;
                sum_y += cy as i64;
                count += 1;

                // 4-connected neighbors.
                for (nx, ny) in [
                    (cx.wrapping_sub(1), cy),
                    (cx + 1, cy),
                    (cx, cy.wrapping_sub(1)),
                    (cx, cy + 1),
                ] {
                    if nx < w && ny < h {
                        let ni = ny * w + nx;
                        if matched[ni] && !visited[ni] {
                            visited[ni] = true;
                            queue.push((nx, ny));
                        }
                    }
                }
            }

            if count >= min_cluster && count > best_size {
                best_size = count;
                best_center_x = sum_x / count as i64;
                best_center_y = sum_y / count as i64;
            }
        }
    }

    if best_size == 0 {
        return Ok(None);
    }

    Ok(Some((
        region_x + best_center_x as i32,
        region_y + best_center_y as i32,
    )))
}

/// Capture a rectangular region of the screen into a BGRA pixel buffer.
fn capture_screen_region(x: i32, y: i32, width: i32, height: i32) -> Result<Vec<u8>> {
    unsafe {
        let hdc_screen = GetDC(std::ptr::null_mut());
        if hdc_screen.is_null() {
            return Err(std::io::Error::last_os_error()).context("GetDC failed for pixel search");
        }

        let hdc_mem = CreateCompatibleDC(hdc_screen);
        if hdc_mem.is_null() {
            ReleaseDC(std::ptr::null_mut(), hdc_screen);
            return Err(std::io::Error::last_os_error()).context("CreateCompatibleDC failed");
        }

        let hbm = CreateCompatibleBitmap(hdc_screen, width, height);
        if hbm.is_null() {
            DeleteDC(hdc_mem);
            ReleaseDC(std::ptr::null_mut(), hdc_screen);
            return Err(std::io::Error::last_os_error()).context("CreateCompatibleBitmap failed");
        }

        let old_bm = SelectObject(hdc_mem, hbm);
        let blit_ok = BitBlt(hdc_mem, 0, 0, width, height, hdc_screen, x, y, SRCCOPY);
        if blit_ok == 0 {
            SelectObject(hdc_mem, old_bm);
            DeleteObject(hbm);
            DeleteDC(hdc_mem);
            ReleaseDC(std::ptr::null_mut(), hdc_screen);
            return Err(std::io::Error::last_os_error()).context("BitBlt failed");
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [std::mem::zeroed()],
        };

        let buf_size = (width as usize) * (height as usize) * 4;
        let mut buf: Vec<u8> = vec![0u8; buf_size];

        let rows = GetDIBits(
            hdc_mem,
            hbm,
            0,
            height as u32,
            buf.as_mut_ptr().cast(),
            &bmi as *const BITMAPINFO as *mut BITMAPINFO,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old_bm);
        DeleteObject(hbm);
        DeleteDC(hdc_mem);
        ReleaseDC(std::ptr::null_mut(), hdc_screen);

        if rows == 0 {
            return Err(std::io::Error::last_os_error()).context("GetDIBits failed");
        }

        Ok(buf)
    }
}

fn wait_for_next_mouse_click_position() -> Result<(i32, i32)> {
    while is_mouse_button_pressed() {
        thread::sleep(Duration::from_millis(IDLE_POLL_MS));
    }

    loop {
        if is_mouse_button_pressed() {
            break;
        }

        thread::sleep(Duration::from_millis(IDLE_POLL_MS));
    }

    while is_mouse_button_pressed() {
        thread::sleep(Duration::from_millis(IDLE_POLL_MS));
    }

    get_cursor_position()
}

fn is_mouse_button_pressed() -> bool {
    unsafe {
        ((GetAsyncKeyState(i32::from(VK_LBUTTON)) as u16) & 0x8000_u16) != 0
            || ((GetAsyncKeyState(i32::from(VK_RBUTTON)) as u16) & 0x8000_u16) != 0
    }
}

fn rectangle_from_points(
    start_x: i32,
    start_y: i32,
    end_x: i32,
    end_y: i32,
) -> Result<(i32, i32, i32, i32)> {
    let x = start_x.min(end_x);
    let y = start_y.min(end_y);

    let width = i32::try_from((i64::from(start_x) - i64::from(end_x)).abs() + 1)
        .context("captured area width is too large")?;
    let height = i32::try_from((i64::from(start_y) - i64::from(end_y)).abs() + 1)
        .context("captured area height is too large")?;

    validate_area_size(width, height)?;
    Ok((x, y, width, height))
}

fn wait_for_next_action(interval_ms: u64, running: &AtomicBool, shutdown: &AtomicBool) {
    let mut remaining = interval_ms;

    while remaining > 0 && running.load(Ordering::SeqCst) && !shutdown.load(Ordering::SeqCst) {
        let nap = remaining.min(IDLE_POLL_MS);
        thread::sleep(Duration::from_millis(nap));
        remaining -= nap;
    }
}

fn validate_interval_ms(interval_ms: u64) -> Result<u64> {
    if interval_ms == 0 {
        bail!("interval must be at least 1 ms");
    }

    Ok(interval_ms)
}

fn validate_interval_range(min_ms: u64, max_ms: u64) -> Result<(u64, u64)> {
    let min_ms = validate_interval_ms(min_ms)?;
    let max_ms = validate_interval_ms(max_ms)?;

    if min_ms > max_ms {
        bail!("random interval minimum must be less than or equal to the maximum");
    }

    Ok((min_ms, max_ms))
}

fn validate_click_count(click_count: u32) -> Result<u32> {
    if click_count == 0 {
        bail!("click count must be at least 1");
    }

    Ok(click_count)
}

fn validate_area_size(width: i32, height: i32) -> Result<()> {
    if width < 1 || height < 1 {
        bail!("area width and height must be at least 1 pixel");
    }

    Ok(())
}

fn area_max_coordinate(origin: i32, size: i32, axis_name: &str) -> Result<i32> {
    validate_area_size(size, 1)?;
    origin
        .checked_add(size - 1)
        .with_context(|| format!("area {axis_name} range is too large"))
}

fn supported_keys() -> Vec<KeySpec> {
    let mut keys = Vec::new();

    for character in b'A'..=b'Z' {
        keys.push(KeySpec::new(
            u32::from(character),
            char::from(character).to_string(),
            false,
        ));
    }

    for digit in b'0'..=b'9' {
        keys.push(KeySpec::new(
            u32::from(digit),
            char::from(digit).to_string(),
            false,
        ));
    }

    for function_number in 1..=24 {
        keys.push(KeySpec::new(
            0x6F + function_number,
            format!("F{function_number}"),
            false,
        ));
    }

    keys.extend([
        KeySpec::new(VK_SPACE as u32, "Space", false),
        KeySpec::new(VK_TAB as u32, "Tab", false),
        KeySpec::new(VK_RETURN as u32, "Enter", false),
        KeySpec::new(VK_BACK as u32, "Backspace", false),
        KeySpec::new(VK_ESCAPE as u32, "Escape", false),
        KeySpec::new(VK_INSERT as u32, "Insert", true),
        KeySpec::new(VK_DELETE as u32, "Delete", true),
        KeySpec::new(VK_HOME as u32, "Home", true),
        KeySpec::new(VK_END as u32, "End", true),
        KeySpec::new(VK_PRIOR as u32, "PageUp", true),
        KeySpec::new(VK_NEXT as u32, "PageDown", true),
        KeySpec::new(VK_LEFT as u32, "Left Arrow", true),
        KeySpec::new(VK_RIGHT as u32, "Right Arrow", true),
        KeySpec::new(VK_UP as u32, "Up Arrow", true),
        KeySpec::new(VK_DOWN as u32, "Down Arrow", true),
    ]);

    keys
}

fn default_key_index(keys: &[KeySpec], label: &str) -> usize {
    keys.iter().position(|key| key.label == label).unwrap_or(0)
}

fn find_key_index(keys: &[KeySpec], expected: &KeySpec) -> Option<usize> {
    keys.iter()
        .position(|candidate| candidate.code == expected.code && candidate.label == expected.label)
}

fn parse_key_spec(input: &str, keys: &[KeySpec]) -> Result<KeySpec> {
    let normalized = canonical_key_name(&normalize_key_name(input));

    keys.iter()
        .find(|key| canonical_key_name(&normalize_key_name(&key.label)) == normalized)
        .cloned()
        .with_context(|| {
            format!(
                "unsupported key '{input}'. Use letters A-Z, digits 0-9, F1-F24, or supported special keys like Space, Enter, PageUp, or Left Arrow."
            )
        })
}

fn parse_hotkey(input: &str, keys: &[KeySpec]) -> Result<HotkeyConfig> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("hotkey cannot be empty");
    }

    let mut modifiers = 0u32;
    let mut key = None;

    for segment in trimmed.split('+') {
        let normalized = normalize_key_name(segment);
        if normalized.is_empty() {
            bail!("hotkey contains an empty segment");
        }

        match normalized.as_str() {
            "CTRL" | "CONTROL" => modifiers |= MOD_CONTROL,
            "ALT" => modifiers |= MOD_ALT,
            "SHIFT" => modifiers |= MOD_SHIFT,
            "WIN" | "WINDOWS" | "META" => modifiers |= MOD_WIN,
            _ => {
                if key.is_some() {
                    bail!("hotkey must include exactly one non-modifier key");
                }

                key = Some(parse_key_spec(segment, keys)?);
            }
        }
    }

    Ok(HotkeyConfig {
        modifiers,
        key: key.context("hotkey must include a key like F6, A, or Space")?,
    })
}

fn normalize_key_name(input: &str) -> String {
    input
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase()
}

fn canonical_key_name(normalized: &str) -> String {
    match normalized {
        "ESC" => String::from("ESCAPE"),
        "BKSP" => String::from("BACKSPACE"),
        "RETURN" => String::from("ENTER"),
        "DEL" => String::from("DELETE"),
        "PGUP" => String::from("PAGEUP"),
        "PGDOWN" => String::from("PAGEDOWN"),
        "LEFT" | "ARROWLEFT" => String::from("LEFTARROW"),
        "RIGHT" | "ARROWRIGHT" => String::from("RIGHTARROW"),
        "UP" | "ARROWUP" => String::from("UPARROW"),
        "DOWN" | "ARROWDOWN" => String::from("DOWNARROW"),
        other => other.to_string(),
    }
}

fn hotkey_modifier_mask(control: bool, alt: bool, shift: bool, win: bool) -> u32 {
    let mut modifiers = 0u32;

    if control {
        modifiers |= MOD_CONTROL;
    }
    if alt {
        modifiers |= MOD_ALT;
    }
    if shift {
        modifiers |= MOD_SHIFT;
    }
    if win {
        modifiers |= MOD_WIN;
    }

    modifiers
}

fn format_hotkey_display(modifiers: u32, key_label: &str) -> String {
    let mut parts = Vec::new();

    if modifiers & MOD_CONTROL != 0 {
        parts.push(String::from("Ctrl"));
    }
    if modifiers & MOD_ALT != 0 {
        parts.push(String::from("Alt"));
    }
    if modifiers & MOD_SHIFT != 0 {
        parts.push(String::from("Shift"));
    }
    if modifiers & MOD_WIN != 0 {
        parts.push(String::from("Win"));
    }

    parts.push(key_label.to_string());
    parts.join(" + ")
}

fn build_ready_message(config: &AppConfig) -> String {
    format!(
        "Ready for {} with {}. Press {} or click Start.",
        config.actions.description(),
        config.interval.description(),
        config.hotkey.display()
    )
}

fn build_stopped_message(config: &AppConfig) -> String {
    format!(
        "Stopped. Configured for {} with {}. Press {} or click Start.",
        config.actions.description(),
        config.interval.description(),
        config.hotkey.display()
    )
}

fn build_running_message(config: &AppConfig) -> String {
    format!(
        "Running {} with {}. Press {} or click Stop.",
        config.actions.description(),
        config.interval.description(),
        config.hotkey.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_keys_include_defaults() {
        let keys = supported_keys();
        assert!(keys.iter().any(|key| key.label == "A"));
        assert!(keys.iter().any(|key| key.label == "F6"));
        assert!(keys.iter().any(|key| key.label == "Space"));
    }

    #[test]
    fn parses_modifier_hotkey() {
        let keys = supported_keys();
        let hotkey = parse_hotkey("ctrl+alt+f6", &keys).unwrap();
        assert_eq!(hotkey.modifiers, MOD_CONTROL | MOD_ALT);
        assert_eq!(hotkey.key.code, 0x75);
        assert_eq!(hotkey.display(), "Ctrl + Alt + F6");
    }

    #[test]
    fn parses_single_key_hotkey() {
        let keys = supported_keys();
        let hotkey = parse_hotkey("a", &keys).unwrap();
        assert_eq!(hotkey.modifiers, 0);
        assert_eq!(hotkey.key.code, u32::from(b'A'));
        assert_eq!(hotkey.display(), "A");
    }

    #[test]
    fn parses_arrow_key_synonym() {
        let keys = supported_keys();
        let key = parse_key_spec("left", &keys).unwrap();
        assert_eq!(key.label, "Left Arrow");
        assert!(key.extended);
    }

    #[test]
    fn default_hotkey_matches_constant() {
        let keys = supported_keys();
        let state = UiState::default_for_keys(&keys);
        assert_eq!(state.hotkey_preview(&keys), "Ctrl + Alt + F6");
    }

    #[test]
    fn validates_random_interval_range() {
        assert_eq!(validate_interval_range(20, 40).unwrap(), (20, 40));
        assert!(validate_interval_range(0, 40).is_err());
        assert!(validate_interval_range(50, 40).is_err());
    }

    #[test]
    fn validates_click_count() {
        assert_eq!(validate_click_count(3).unwrap(), 3);
        assert!(validate_click_count(0).is_err());
    }

    #[test]
    fn validates_area_target() {
        let target = MouseTarget::Area {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        };
        assert!(target.validate().is_ok());

        let bad_target = MouseTarget::Area {
            x: 0,
            y: 0,
            width: 0,
            height: 40,
        };
        assert!(bad_target.validate().is_err());
    }

    #[test]
    fn rectangle_from_points_normalizes_corners() {
        assert_eq!(
            rectangle_from_points(400, 300, 420, 340).unwrap(),
            (400, 300, 21, 41)
        );
        assert_eq!(
            rectangle_from_points(420, 340, 400, 300).unwrap(),
            (400, 300, 21, 41)
        );
    }

    #[test]
    fn cli_with_button_and_key_enables_both_actions() {
        let keys = supported_keys();
        let state = UiState::from_cli(
            Cli {
                mode: None,
                button: Some(MouseButtonChoice::Right),
                key: Some(String::from("space")),
                interval_ms: Some(40),
                random_interval_min_ms: None,
                random_interval_max_ms: None,
                click_count: Some(2),
                mouse_target: Some(MouseTargetModeChoice::Position),
                mouse_x: Some(300),
                mouse_y: Some(400),
                area_width: None,
                area_height: None,
                hotkey: None,
            },
            &keys,
        )
        .unwrap();

        assert!(state.enable_mouse);
        assert!(state.enable_keyboard);
        assert_eq!(state.mouse_button, MouseButtonChoice::Right);
        assert_eq!(state.mouse_click_count, 2);
        assert_eq!(state.mouse_target_mode, MouseTargetModeChoice::Position);
    }

    #[test]
    fn ui_state_can_configure_both_actions() {
        let keys = supported_keys();
        let mut state = UiState::default_for_keys(&keys);
        state.enable_keyboard = true;
        state.mouse_click_count = 3;
        state.mouse_target_mode = MouseTargetModeChoice::Area;
        state.mouse_area_width = 120;
        state.mouse_area_height = 90;

        let config = state.to_config(&keys).unwrap();
        assert_eq!(
            config.actions.mouse.as_ref().map(|mouse| mouse.click_count),
            Some(3)
        );
        assert_eq!(
            config
                .actions
                .repeat_key
                .as_ref()
                .map(|key| key.label.as_str()),
            Some("A")
        );
    }

    #[test]
    fn ui_state_requires_at_least_one_action() {
        let keys = supported_keys();
        let mut state = UiState::default_for_keys(&keys);
        state.enable_mouse = false;
        state.enable_keyboard = false;

        assert!(state.to_config(&keys).is_err());
    }

    #[test]
    fn rejects_missing_hotkey_key() {
        let keys = supported_keys();
        assert!(parse_hotkey("ctrl+alt", &keys).is_err());
    }

    #[test]
    fn rejects_multiple_hotkey_keys() {
        let keys = supported_keys();
        assert!(parse_hotkey("ctrl+a+b", &keys).is_err());
    }
}
