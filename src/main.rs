//! Native workspace shell embedding Vivido panes in one process.

#![windows_subsystem = "windows"]
#![warn(rust_2018_idioms, future_incompatible)]
#![deny(clippy::all, clippy::if_not_else, clippy::enum_glob_use)]
#![cfg_attr(clippy, deny(warnings))]

mod chrome;
mod layout;
mod locale;
mod model;
mod platform;
mod redraw;
mod session;
mod shortcuts;
mod sidebar_resize;
mod split_resize;
mod strings;
mod version;

use sidebar_resize::SidebarDrag;
use split_resize::{DragEvent, SplitDrag, divider_at, divider_cursor, drag_event};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrome::{
    ChromeHitMap, ChromeLayout, ChromeRenderState, ChromeRenderer, ContextMenuRenderState,
    RenameEditorRenderState, RenameEditorRenderer, SettingsMenuItem, SettingsMenuRenderer,
    ShortcutsRenderState, ShortcutsRenderer, SidebarMode, about_link_rect, compute_chrome_layout,
    rename_editor_logical_size, settings_menu_item_at, settings_menu_logical_size,
    shortcuts_close_rect, shortcuts_content_height, shortcuts_header_height,
    shortcuts_logical_size, shortcuts_row_height,
};
use clap::{Args, Parser, Subcommand};
use layout::{Axis, PhysicalRect, compute_rects, resize_pane};
use locale::Locale;
use model::{
    PaneId, PaneKey, TabId, Workspace, WorkspaceId, focus_owned_pane, names_equal, normalize_name,
    remove_owned_pane, unique_name, workspace_label,
};
use platform::{
    NativePaneHost, PaneHost, PopupFocus, RESIZE_EDGE_LOGICAL, configure_chrome_window,
    configure_event_loop, finalize_chrome_window, focus_chrome_input, popup_window_attributes,
    position_popup, set_popup_visible,
};
use strings::Label;
use vivido::cli::{
    IpcSignalName, ListOptions, MessageOptions, SocketMessage, TerminalOptions, WindowOptions,
};
use vivido::config::UiConfig;
use vivido::config::ui_config::Program;
#[cfg(test)]
use vivido::config::window::Decorations;
use vivido::display::progress::most_urgent;
use vivido::display::renderer::EmbeddedFramePlacement;
use vivido::host::{IoListener, MethodCapability, MethodClass, RegistryGuard, SessionPaths};
use vivido::shell::{LaunchAction, LaunchEntry, ShellAction, launch_entries};
use vivido::update::UpdateEvent;
use vivido::{Event, EventSink, EventType, HeadlessLoop, LoopHandle, Processor};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
#[cfg(target_os = "linux")]
use winit::event::TouchPhase;
use winit::event::{
    ElementState, Event as WinitEvent, Ime, MouseButton, MouseScrollDelta, StartCause, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, Window, WindowId};

const CHROME_TITLE: &str = "vivida";
const INITIAL_WIDTH: f64 = 1100.0;
const INITIAL_HEIGHT: f64 = 700.0;

fn launch_directory(
    working_directory: Option<&Path>,
    current_directory: &Path,
    default_directory: &Path,
) -> PathBuf {
    match working_directory {
        Some(directory) => current_directory.join(directory),
        None => default_directory.to_owned(),
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "vivida",
    version,
    about = "Native workspace shell embedding Vivido terminals"
)]
struct VividaOptions {
    #[command(subcommand)]
    command: Option<VividaCommand>,

    /// Run without any OS window: an offscreen split-tree host for hermetic automation.
    ///
    /// Blocks until quit; panes are real headless Vivido terminals on a 1920x1080@1.0x
    /// virtual display, and every layout/host IPC method works as headed.
    #[arg(long)]
    headless: bool,

    /// Registered session name for `--headless`, so clients can target it exactly.
    #[arg(long, value_name = "NAME", requires = "headless")]
    session: Option<String>,

    /// Terminal process and arguments used for every pane.
    #[command(flatten)]
    terminal_options: TerminalOptions,
}

#[derive(Debug, Subcommand)]
enum VividaCommand {
    /// Control a running Vivida instance.
    Msg(Box<VividaMessageOptions>),

    /// List discoverable Vivido and Vivida instances.
    List(ListOptions),
}

#[derive(Args, Debug)]
struct VividaMessageOptions {
    /// IPC endpoint override (a filesystem path on Unix, a named pipe on Windows).
    #[arg(short, long)]
    socket: Option<PathBuf>,

    /// Exact registered Vivida instance name.
    #[arg(short = 't', long, conflicts_with = "socket")]
    target: Option<String>,

    #[command(subcommand)]
    message: VividaMessage,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum VividaMessage {
    /// Use any standard Vivido terminal automation command.
    #[command(flatten)]
    Vivido(SocketMessage),

    /// Return the complete Vivida workspace, tab, split, and pane layout.
    Layout(LayoutOptions),

    /// Navigate between panes in a workspace and tab.
    ResolvePane(ResolvePaneOptions),

    /// Select and reveal a pane without requesting operating-system focus.
    ActivatePane(WindowTarget),

    /// Create a workspace and its initial terminal pane.
    CreateWorkspace(CreateWorkspaceOptions),

    /// Create a tab in the caller's workspace, or the sole workspace.
    CreateTab(CreateTabOptions),

    /// Split a terminal pane.
    SplitPane(SplitPaneOptions),

    /// Close one terminal pane.
    ClosePane(WindowTarget),

    /// Close a tab and all of its terminal panes.
    CloseTab(TabTarget),

    /// Close a workspace and all of its terminal panes.
    CloseWorkspace(WorkspaceTarget),

    /// Rename a workspace.
    RenameWorkspace(RenameWorkspaceOptions),

    /// Pin a tab to a custom title.
    RenameTab(RenameTabOptions),

    /// Resume context-driven naming for a tab.
    ResetTabTitle(TabTarget),
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct LayoutOptions {
    /// Identify this pane in the returned layout.
    #[arg(long, env = "VIVIDO_WINDOW_ID")]
    window_id: Option<u64>,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
enum PaneDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct ResolvePaneOptions {
    /// Calling pane used to supply the default workspace and tab.
    #[arg(
        long = "from-window-id",
        visible_alias = "window-id",
        env = "VIVIDO_WINDOW_ID"
    )]
    from_window_id: Option<u64>,

    /// One-based workspace position in the sidebar.
    #[arg(long, conflicts_with = "workspace_id", value_parser = clap::value_parser!(u64).range(1..))]
    workspace: Option<u64>,

    /// Stable workspace ID instead of its displayed position.
    #[arg(long)]
    workspace_id: Option<u64>,

    /// Case-insensitive workspace name.
    #[arg(long, conflicts_with_all = ["workspace", "workspace_id"])]
    workspace_name: Option<String>,

    /// One-based tab position in the selected workspace.
    #[arg(long, conflicts_with = "tab_id", value_parser = clap::value_parser!(u64).range(1..))]
    tab: Option<u64>,

    /// Stable tab ID instead of its displayed position.
    #[arg(long)]
    tab_id: Option<u64>,

    /// Case-insensitive tab name in the selected workspace.
    #[arg(long, conflicts_with_all = ["tab", "tab_id"])]
    tab_name: Option<String>,

    /// Stable pane ID to resolve directly.
    #[arg(long, conflicts_with_all = ["from_pane_id", "path"])]
    pane_id: Option<u64>,

    /// Stable pane ID to start from instead of the caller or focused pane.
    #[arg(long)]
    from_pane_id: Option<u64>,

    /// Comma-separated directional route from the starting pane.
    #[arg(long, value_enum, value_delimiter = ',')]
    path: Vec<PaneDirection>,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct CreateWorkspaceOptions {
    /// Persistent workspace name. Defaults to a unique directory basename.
    #[arg(long)]
    name: Option<String>,
    #[command(flatten)]
    #[serde(flatten)]
    options: WindowOptions,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct CreateTabOptions {
    #[arg(long, conflicts_with = "workspace_name")]
    workspace_id: Option<u64>,
    #[arg(long, conflicts_with = "workspace_id")]
    workspace_name: Option<String>,
    #[arg(long = "from-window-id", env = "VIVIDO_WINDOW_ID")]
    from_window_id: Option<u64>,
    /// Persistent tab name. Without this, the terminal context controls the title.
    #[arg(long)]
    name: Option<String>,
    #[command(flatten)]
    options: WindowOptions,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum SplitAxis {
    Horizontal,
    Vertical,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct SplitPaneOptions {
    #[arg(long, env = "VIVIDO_WINDOW_ID")]
    window_id: u64,
    #[arg(long, value_enum)]
    axis: SplitAxis,
    #[command(flatten)]
    options: NewPaneOptions,
}

/// `WindowOptions` for the pane a split creates, with its ID argument renamed.
///
/// `WindowOptions` calls the ID to assign `--window-id`, which reads correctly for `create-window`
/// and wrongly here: this command's own `--window-id` names the pane being *split*, matching
/// `close-pane` and `activate-pane`. Two arguments claiming one long name trip a clap debug
/// assertion, so `split-pane` panicked in a debug build; a release build bound both to the target,
/// which made the assigned ID unreachable from the CLI anyway. Renaming keeps both meanings, both
/// spellings, and the wire shape.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
struct NewPaneOptions(WindowOptions);

impl clap::Args for NewPaneOptions {
    fn augment_args(command: clap::Command) -> clap::Command {
        rename_assigned_window_id(WindowOptions::augment_args(command))
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        rename_assigned_window_id(WindowOptions::augment_args_for_update(command))
    }
}

impl clap::FromArgMatches for NewPaneOptions {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        WindowOptions::from_arg_matches(matches).map(Self)
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        self.0.update_from_arg_matches(matches)
    }
}

/// Present the assigned-ID argument as `--new-window-id`, leaving every other option alone.
fn rename_assigned_window_id(command: clap::Command) -> clap::Command {
    command.mut_args(|argument| {
        if argument.get_id() == "ipc_window_id" {
            argument.long("new-window-id").short(None)
        } else {
            argument
        }
    })
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct WindowTarget {
    #[arg(long, env = "VIVIDO_WINDOW_ID")]
    window_id: u64,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct TabTarget {
    #[arg(long, conflicts_with = "workspace_name")]
    workspace_id: Option<u64>,
    #[arg(long, conflicts_with = "workspace_id")]
    workspace_name: Option<String>,
    #[arg(long, conflicts_with = "tab_name")]
    tab_id: Option<u64>,
    #[arg(long, conflicts_with = "tab_id")]
    tab_name: Option<String>,
    #[arg(long = "from-window-id", env = "VIVIDO_WINDOW_ID")]
    from_window_id: Option<u64>,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct WorkspaceTarget {
    #[arg(long, conflicts_with = "workspace_name")]
    workspace_id: Option<u64>,
    #[arg(long, conflicts_with = "workspace_id")]
    workspace_name: Option<String>,
    #[arg(long = "from-window-id", env = "VIVIDO_WINDOW_ID")]
    from_window_id: Option<u64>,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct RenameWorkspaceOptions {
    #[command(flatten)]
    #[serde(flatten)]
    target: WorkspaceTarget,
    #[arg(long)]
    name: String,
}

#[derive(Args, Debug, serde::Serialize, serde::Deserialize)]
struct RenameTabOptions {
    #[command(flatten)]
    #[serde(flatten)]
    target: TabTarget,
    #[arg(long)]
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameTarget {
    Workspace(WorkspaceId),
    Tab {
        workspace_id: WorkspaceId,
        tab_id: TabId,
    },
}

#[derive(Clone, Copy, Debug)]
struct NameContextMenu {
    target: NameTarget,
    anchor: PhysicalPosition<f64>,
}

#[derive(Clone, Copy, Debug)]
struct RecoveryMenu {
    pane: WindowId,
    anchor: PhysicalPosition<f64>,
}

#[derive(Clone, Copy, Debug)]
struct LaunchMenu {
    anchor: PhysicalPosition<f64>,
    selected: Option<usize>,
}

#[derive(Clone, Debug)]
struct NameEditor {
    target: NameTarget,
    text: String,
    cursor: usize,
    preedit: String,
    select_all: bool,
    error: Option<String>,
}

impl NameEditor {
    fn new(target: NameTarget, text: String) -> Self {
        let cursor = text.len();
        Self {
            target,
            text,
            cursor,
            preedit: String::new(),
            select_all: true,
            error: None,
        }
    }

    fn display_value(&self) -> String {
        let mut display = self.text.clone();
        if self.select_all {
            display = format!("[{display}]");
            display.push('|');
        } else {
            display.insert_str(self.cursor, &self.preedit);
            display.insert(self.cursor + self.preedit.len(), '|');
        }
        display
    }

    fn insert(&mut self, value: &str) {
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
        }
        let remaining = model::MAX_NAME_CHARS.saturating_sub(self.text.chars().count());
        let value = value
            .chars()
            .filter(|character| !character.is_control())
            .take(remaining)
            .collect::<String>();
        self.text.insert_str(self.cursor, &value);
        self.cursor += value.len();
        self.error = None;
    }

    fn backspace(&mut self) {
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
        } else if self.cursor > 0 {
            let previous = self.text[..self.cursor]
                .char_indices()
                .next_back()
                .map_or(0, |(index, _)| index);
            self.text.replace_range(previous..self.cursor, "");
            self.cursor = previous;
        }
        self.error = None;
    }

    fn delete(&mut self) {
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
        } else if let Some(character) = self.text[self.cursor..].chars().next() {
            self.text
                .replace_range(self.cursor..self.cursor + character.len_utf8(), "");
        }
        self.error = None;
    }

    fn move_left(&mut self) {
        if self.select_all {
            self.select_all = false;
            self.cursor = 0;
        } else if self.cursor > 0 {
            self.cursor = self.text[..self.cursor]
                .char_indices()
                .next_back()
                .map_or(0, |(index, _)| index);
        }
    }

    fn move_right(&mut self) {
        if self.select_all {
            self.select_all = false;
            self.cursor = self.text.len();
        } else if let Some(character) = self.text[self.cursor..].chars().next() {
            self.cursor += character.len_utf8();
        }
    }
}

/// Proof that the panes of the active tab have just been placed under the chrome.
///
/// Revealing a pane re-attaches it to the chrome at whatever position the pane already holds, and
/// a hidden pane is detached from the chrome, so it keeps the absolute position it had when it
/// was last on screen and nothing moves it while it stays hidden. Once the chrome has moved
/// without it — the system relocating windows for a display change across a sleep/wake is the
/// case that bites — revealing that pane before placing it attaches it at the stale offset, and
/// it floats outside the chrome until some later reveal happens to find it in the right place.
/// Requiring this token keeps placement-before-reveal a property the compiler checks.
#[derive(Clone, Copy)]
struct PanePlacement;

/// Virtual display for `--headless`: standard geometry at unit scale, per the automation plan.
const HEADLESS_WIDTH: u32 = 1920;
const HEADLESS_HEIGHT: u32 = 1080;
const HEADLESS_SCALE: f64 = 1.0;

/// Whichever loop drives the shell: a visible winit event loop or the offscreen headless loop.
///
/// Threaded through topology changes exactly like `&ActiveEventLoop` was, so headed callers
/// pass `ShellLoop::Winit(event_loop)` and headless code passes `ShellLoop::Headless(headless)`.
#[derive(Clone, Copy)]
enum ShellLoop<'a> {
    Winit(&'a ActiveEventLoop),
    Headless(&'a HeadlessLoop),
}

impl ShellLoop<'_> {
    fn exit(self) {
        match self {
            Self::Winit(event_loop) => event_loop.exit(),
            Self::Headless(headless) => LoopHandle::Headless(headless).exit(),
        }
    }
}

/// Pane host for `--headless`: Vivido windows with no native parent, sized explicitly.
///
/// Position is meaningless offscreen; size drives each pane's grid and PTY through the same
/// automation-geometry handshake headed resizes use.
struct HeadlessPaneHost;

impl HeadlessPaneHost {
    fn create_pane(
        &self,
        processor: &mut Processor,
        headless: &HeadlessLoop,
        options: WindowOptions,
    ) -> Result<WindowId, Box<dyn Error>> {
        let mut options = options;
        // Clearing a parent only applies where vivido's `WindowOptions` carries one; Linux
        // headless windows have no native-parent field at all.
        #[cfg(any(windows, target_os = "macos"))]
        {
            options.parent_window = None;
        }
        options.no_activate = true;
        processor.create_hosted_pane(LoopHandle::Headless(headless), options)
    }

    fn move_pane(
        &self,
        processor: &mut Processor,
        headless: &HeadlessLoop,
        pane_id: WindowId,
        rect: PhysicalRect,
    ) {
        let _ = processor.resize_headless_window(
            LoopHandle::Headless(headless),
            pane_id,
            winit::dpi::PhysicalSize::new(rect.width.max(1), rect.height.max(1)),
        );
    }

    fn reveal(&self, processor: &mut Processor, pane_id: WindowId, visible: bool) {
        if let Some(pane) = processor.window_mut(pane_id) {
            pane.set_automation_visible(visible);
        }
    }

    fn is_attached(&self, processor: &Processor, pane_id: WindowId) -> bool {
        processor.window(pane_id).is_some()
    }
}

struct Shell {
    config: UiConfig,
    _terminfo: vivido::tty::TerminfoGuard,
    terminal_options: TerminalOptions,
    processor: Processor,
    event_sink: EventSink,
    _automation_registry: RegistryGuard,
    locale: Locale,
    chrome_window: Option<Arc<Window>>,
    chrome_renderer: Option<ChromeRenderer>,
    chrome_id: Option<WindowId>,
    chrome_redraw: redraw::Redraw,
    settings_menu_window: Option<Arc<Window>>,
    settings_menu_renderer: Option<SettingsMenuRenderer>,
    settings_menu_id: Option<WindowId>,
    settings_menu_redraw: redraw::Redraw,
    settings_menu_embedded_size: Option<winit::dpi::PhysicalSize<u32>>,
    settings_menu_hover: Option<SettingsMenuItem>,
    last_gear_click: Option<Instant>,
    shortcuts_window: Option<Arc<Window>>,
    shortcuts_renderer: Option<ShortcutsRenderer>,
    shortcuts_id: Option<WindowId>,
    shortcuts_redraw: redraw::Redraw,
    shortcuts_embedded_size: Option<winit::dpi::PhysicalSize<u32>>,
    shortcuts_open: bool,
    about_open: bool,
    shortcuts_scroll: f64,
    shortcuts_cursor: Option<PhysicalPosition<f64>>,
    shortcuts_hover_close: bool,
    rename_editor_window: Option<Arc<Window>>,
    rename_editor_renderer: Option<RenameEditorRenderer>,
    rename_editor_id: Option<WindowId>,
    rename_editor_redraw: redraw::Redraw,
    chrome_layout: ChromeLayout,
    chrome_hits: ChromeHitMap,
    split_drag: Option<SplitDrag<(WorkspaceId, TabId)>>,
    split_pointer_down: bool,
    split_hovered_pane: Option<WindowId>,
    cursor_position: Option<PhysicalPosition<f64>>,
    modifiers: ModifiersState,
    sidebar_mode: SidebarMode,
    sidebar_width: f64,
    sidebar_drag: Option<SidebarDrag>,
    sidebar_pointer_down: bool,
    hovered_workspace: Option<WorkspaceId>,
    settings_menu_open: bool,
    update_available: bool,
    /// Progress last shown in the chrome window's taskbar button.
    #[cfg(windows)]
    taskbar_progress: Option<vivido::display::progress::Progress>,
    name_context_menu: Option<NameContextMenu>,
    recovery_menu: Option<RecoveryMenu>,
    launch_menu: Option<LaunchMenu>,
    launch_entries: Option<Vec<LaunchEntry>>,
    name_editor: Option<NameEditor>,
    workspaces: Vec<Workspace>,
    active_workspace: Option<WorkspaceId>,
    next_workspace_id: u64,
    pane_index: HashMap<WindowId, PaneKey>,
    pane_rects: HashMap<WindowId, PhysicalRect>,
    closing_workspaces: HashSet<WorkspaceId>,
    launch_cwd: PathBuf,
    session_path: Option<PathBuf>,
    last_title_click: Option<(Instant, PhysicalPosition<f64>)>,
    #[cfg(target_os = "linux")]
    embedded_hovered_pane: Option<WindowId>,
    #[cfg(target_os = "linux")]
    embedded_pointer_capture: Option<WindowId>,
    #[cfg(target_os = "linux")]
    embedded_touch_capture: HashMap<u64, WindowId>,
    #[cfg(target_os = "linux")]
    embedded_focused_pane: Option<WindowId>,
}

impl Shell {
    fn new(
        event_loop: &EventLoop<Event>,
        terminal_options: TerminalOptions,
    ) -> Result<Self, Box<dyn Error>> {
        // The shell owns creation and lifetime for every terminal pane.
        let mut options = vivido::cli::Options::default();
        options.daemon = true;
        let mut config = load_shell_config(&mut options);
        config.ipc_socket = Some(true);

        let automation_name = format!("vivida-{}", std::process::id());
        let automation_paths = SessionPaths::for_session(&automation_name)?;
        automation_paths.prepare_endpoint(&automation_name)?;
        options.automation_name = Some(automation_name.clone());
        // A pane here is a hosted Vivido window, but its space and tab belong to Vivida — so
        // Vivida, not Vivido, is the runtime the agent mesh addresses it through. Two strings;
        // Vivida links no mesh crate and opens no store.
        // SAFETY: no thread has been started yet; the IPC listener is spawned below.
        unsafe { vivido::binary::session::scrub_inherited_mesh_environment() };
        vivido::binary::session::publish_runtime_kind("vivida");
        vivido::binary::session::publish_instance_name(&automation_name);
        vivido::binary::session::start_mesh_watcher();
        options.socket = Some(automation_paths.socket.clone());

        let terminfo = vivido::tty::setup_env();
        let event_sink = EventSink::Winit(event_loop.create_proxy());
        let _listener = IoListener::spawn(&config, &options, event_sink.clone())?;
        let automation_registry = automation_paths.register(&automation_name, (1, 1), false)?;
        let mut processor = Processor::new(config.clone(), options, event_loop);
        processor.claim_ipc_method_capabilities(&[
            MethodCapability::host("create_window", MethodClass::Window, true),
            MethodCapability::host("vivida_layout", MethodClass::Observe, false),
            MethodCapability::host("vivida_resolve_pane", MethodClass::Observe, false),
            MethodCapability::host("vivida_activate_pane", MethodClass::Window, true),
            MethodCapability::host("vivida_create_workspace", MethodClass::Window, true),
            MethodCapability::host("vivida_create_tab", MethodClass::Window, true),
            MethodCapability::host("vivida_split_pane", MethodClass::Window, true),
            MethodCapability::host("vivida_close_pane", MethodClass::Window, true),
            MethodCapability::host("vivida_close_tab", MethodClass::Window, true),
            MethodCapability::host("vivida_close_workspace", MethodClass::Window, true),
            MethodCapability::host("vivida_rename_workspace", MethodClass::Window, true),
            MethodCapability::host("vivida_rename_tab", MethodClass::Window, true),
            MethodCapability::host("vivida_reset_tab_title", MethodClass::Window, true),
        ]);
        let current_dir = std::env::current_dir()?;
        // Finder launches installed apps in `/`; match Vivido's home-directory default.
        #[cfg(target_os = "macos")]
        let default_dir = home::home_dir().unwrap_or_else(|| current_dir.clone());
        #[cfg(not(target_os = "macos"))]
        let default_dir = current_dir.clone();
        let launch_cwd = launch_directory(
            terminal_options.working_directory.as_deref(),
            &current_dir,
            &default_dir,
        );
        Ok(Self::base_shell(
            config,
            terminfo,
            terminal_options,
            processor,
            event_sink,
            automation_registry,
            launch_cwd,
        ))
    }

    /// Build an offscreen shell: headless processor, registered endpoint, no windows.
    ///
    /// The caller owns the headless loop and event channel (mirroring how `new` leaves the
    /// winit event loop outside `Shell`): create the initial workspace with
    /// `initialize_headless`, then drive everything with the pump loop in `main`.
    fn new_headless(
        terminal_options: TerminalOptions,
        session: String,
        event_sink: EventSink,
    ) -> Result<Self, Box<dyn Error>> {
        // The shell owns creation and lifetime for every terminal pane.
        let mut options = vivido::cli::Options::default();
        options.daemon = true;
        let mut config = load_shell_config(&mut options);
        config.ipc_socket = Some(true);

        let automation_name = session;
        let automation_paths = SessionPaths::for_session(&automation_name)?;
        automation_paths.prepare_endpoint(&automation_name)?;
        options.automation_name = Some(automation_name.clone());
        // A pane here is a hosted Vivido window, but its space and tab belong to Vivida — so
        // Vivida, not Vivido, is the runtime the agent mesh addresses it through. Two strings;
        // Vivida links no mesh crate and opens no store.
        // SAFETY: no thread has been started yet; the IPC listener is spawned below.
        unsafe { vivido::binary::session::scrub_inherited_mesh_environment() };
        vivido::binary::session::publish_runtime_kind("vivida");
        vivido::binary::session::publish_instance_name(&automation_name);
        vivido::binary::session::start_mesh_watcher();
        options.socket = Some(automation_paths.socket.clone());

        let terminfo = vivido::tty::setup_env();
        let _listener = IoListener::spawn(&config, &options, event_sink.clone())?;
        let automation_registry = automation_paths.register(&automation_name, (1, 1), true)?;
        let mut processor = Processor::new_headless(config.clone(), options, event_sink.clone());
        processor.claim_ipc_method_capabilities(&[
            MethodCapability::host("create_window", MethodClass::Window, true),
            MethodCapability::host("vivida_layout", MethodClass::Observe, false),
            MethodCapability::host("vivida_resolve_pane", MethodClass::Observe, false),
            MethodCapability::host("vivida_activate_pane", MethodClass::Window, true),
            MethodCapability::host("vivida_create_workspace", MethodClass::Window, true),
            MethodCapability::host("vivida_create_tab", MethodClass::Window, true),
            MethodCapability::host("vivida_split_pane", MethodClass::Window, true),
            MethodCapability::host("vivida_close_pane", MethodClass::Window, true),
            MethodCapability::host("vivida_close_tab", MethodClass::Window, true),
            MethodCapability::host("vivida_close_workspace", MethodClass::Window, true),
            MethodCapability::host("vivida_rename_workspace", MethodClass::Window, true),
            MethodCapability::host("vivida_rename_tab", MethodClass::Window, true),
            MethodCapability::host("vivida_reset_tab_title", MethodClass::Window, true),
        ]);
        let current_dir = std::env::current_dir()?;
        let launch_cwd = launch_directory(
            terminal_options.working_directory.as_deref(),
            &current_dir,
            &current_dir,
        );
        Ok(Self::base_shell(
            config,
            terminfo,
            terminal_options,
            processor,
            event_sink,
            automation_registry,
            launch_cwd,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn base_shell(
        config: UiConfig,
        terminfo: vivido::tty::TerminfoGuard,
        terminal_options: TerminalOptions,
        processor: Processor,
        event_sink: EventSink,
        automation_registry: RegistryGuard,
        launch_cwd: PathBuf,
    ) -> Self {
        Self {
            config,
            _terminfo: terminfo,
            terminal_options,
            processor,
            event_sink,
            _automation_registry: automation_registry,
            locale: Locale::detect(),
            chrome_window: None,
            chrome_renderer: None,
            chrome_id: None,
            chrome_redraw: redraw::Redraw::default(),
            settings_menu_window: None,
            settings_menu_renderer: None,
            settings_menu_id: None,
            settings_menu_redraw: redraw::Redraw::default(),
            settings_menu_embedded_size: None,
            settings_menu_hover: None,
            last_gear_click: None,
            shortcuts_window: None,
            shortcuts_renderer: None,
            shortcuts_id: None,
            shortcuts_redraw: redraw::Redraw::default(),
            shortcuts_embedded_size: None,
            shortcuts_open: false,
            about_open: false,
            shortcuts_scroll: 0.0,
            shortcuts_cursor: None,
            shortcuts_hover_close: false,
            rename_editor_window: None,
            rename_editor_renderer: None,
            rename_editor_id: None,
            rename_editor_redraw: redraw::Redraw::default(),
            chrome_layout: ChromeLayout::default(),
            chrome_hits: ChromeHitMap::default(),
            split_drag: None,
            split_pointer_down: false,
            split_hovered_pane: None,
            cursor_position: None,
            modifiers: ModifiersState::empty(),
            sidebar_mode: SidebarMode::default(),
            sidebar_width: chrome::default_sidebar_width(),
            sidebar_drag: None,
            sidebar_pointer_down: false,
            hovered_workspace: None,
            settings_menu_open: false,
            update_available: false,
            #[cfg(windows)]
            taskbar_progress: None,
            name_context_menu: None,
            recovery_menu: None,
            launch_menu: None,
            launch_entries: None,
            name_editor: None,
            workspaces: Vec::new(),
            active_workspace: None,
            next_workspace_id: 1,
            pane_index: HashMap::new(),
            pane_rects: HashMap::new(),
            closing_workspaces: HashSet::new(),
            launch_cwd,
            session_path: session::path(),
            last_title_click: None,
            #[cfg(target_os = "linux")]
            embedded_hovered_pane: None,
            #[cfg(target_os = "linux")]
            embedded_pointer_capture: None,
            #[cfg(target_os = "linux")]
            embedded_touch_capture: HashMap::new(),
            #[cfg(target_os = "linux")]
            embedded_focused_pane: None,
        }
    }

    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Box<dyn Error>> {
        if self.chrome_window.is_some() {
            return Ok(());
        }

        let attributes = configure_chrome_window(
            Window::default_attributes()
                .with_title(CHROME_TITLE)
                .with_position(LogicalPosition::new(80.0, 80.0))
                .with_inner_size(LogicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT))
                .with_min_inner_size(LogicalSize::new(640.0, 160.0))
                // A transparent pane must composite through the host's content region to the desktop.
                // The chrome renderer still paints the sidebar and tab strip as opaque rectangles.
                .with_transparent(chrome::chrome_requires_transparency(&self.config))
                // Pane and renderer initialization can take several seconds on a cold GPU cache.
                // Keep the unpainted native window off screen until its children are ready.
                .with_visible(false),
        );
        let chrome_window = Arc::new(event_loop.create_window(attributes)?);
        finalize_chrome_window(&chrome_window);
        let chrome_id = chrome_window.id();
        let scale_factor = chrome_window.scale_factor();
        let chrome_renderer =
            ChromeRenderer::new(Arc::clone(&chrome_window), &self.config, scale_factor)?;

        self.chrome_id = Some(chrome_id);
        self.chrome_window = Some(chrome_window);
        self.chrome_renderer = Some(chrome_renderer);
        if !self.restore_session(event_loop) {
            let launch_cwd = self.launch_cwd.clone();
            self.create_workspace(ShellLoop::Winit(event_loop), launch_cwd)?;
        }
        self.sync_visibility_and_geometry();

        if !self.active_panes_have_native_parent() {
            return Err("a Vivido pane was not attached to the native chrome window".into());
        }

        self.initialize_settings_menu(event_loop)?;
        self.initialize_shortcuts_window(event_loop)?;
        self.initialize_rename_editor(event_loop)?;
        self.processor.start_quiet_update_check();

        if let Some(chrome) = &self.chrome_window {
            chrome.set_visible(true);
        }
        self.request_chrome_redraw();
        self.focus_active_pane();
        Ok(())
    }

    /// Start the offscreen shell with one workspace, mirroring headed startup without chrome.
    ///
    /// Session restore stays headed-only: a headless instance is fresh hermetic state, and no
    /// update checks run from CI.
    fn initialize_headless(&mut self, headless: &HeadlessLoop) -> Result<(), Box<dyn Error>> {
        let handle = ShellLoop::Headless(headless);
        let launch_cwd = self.launch_cwd.clone();
        self.create_workspace(handle, launch_cwd)?;
        self.after_topology_change(handle);
        if !self.active_panes_have_headless_host() {
            return Err("a Vivido pane was not attached to the headless host".into());
        }
        Ok(())
    }

    fn active_panes_have_headless_host(&self) -> bool {
        let host = HeadlessPaneHost;
        self.pane_index
            .keys()
            .all(|pane| host.is_attached(&self.processor, *pane))
    }

    fn restore_session(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let Some(path) = &self.session_path else {
            return false;
        };
        let Ok(saved) = session::load_current_or_legacy(path) else {
            return false;
        };
        self.sidebar_mode = saved.sidebar_mode;
        self.sidebar_width = chrome::bounded_sidebar_width(saved.sidebar_width);
        for saved_workspace in saved.workspaces {
            let mut tabs = Vec::new();
            for saved_tab in saved_workspace.tabs {
                let mut panes = BTreeMap::new();
                for (pane_id, cwd) in saved_tab.pane_cwds {
                    let Ok(window_id) = self.create_pane_window(ShellLoop::Winit(event_loop), &cwd)
                    else {
                        continue;
                    };
                    self.pane_index.insert(
                        window_id,
                        PaneKey {
                            workspace_id: saved_workspace.id,
                            tab_id: saved_tab.id,
                            pane_id,
                        },
                    );
                    panes.insert(pane_id, window_id);
                }
                if !panes.is_empty() {
                    tabs.push(model::Tab::restore(
                        saved_tab.id,
                        saved_tab.root,
                        saved_tab.title,
                        saved_tab.custom_title,
                        saved_tab.focused_pane,
                        panes,
                    ));
                }
            }
            if !tabs.is_empty() {
                self.next_workspace_id = self.next_workspace_id.max(saved_workspace.id.0 + 1);
                let label = unique_name(
                    &model::automatic_name(&saved_workspace.label, "workspace"),
                    self.workspaces
                        .iter()
                        .map(|workspace| workspace.label.as_str()),
                );
                let mut workspace = Workspace::restore(
                    saved_workspace.id,
                    label,
                    saved_workspace.identity_cwd,
                    tabs,
                    saved_workspace.active_tab,
                );
                workspace.refresh_tab_display_titles();
                self.workspaces.push(workspace);
            }
        }
        self.active_workspace = saved
            .active_workspace
            .filter(|id| self.workspaces.iter().any(|workspace| workspace.id == *id))
            .or_else(|| self.workspaces.first().map(|workspace| workspace.id));
        !self.workspaces.is_empty()
    }

    fn save_session(&self) {
        let Some(path) = &self.session_path else {
            return;
        };
        let saved = session::Session::capture(
            self.sidebar_mode,
            self.sidebar_width,
            self.active_workspace,
            &self.workspaces,
            |window_id| {
                self.processor
                    .window(window_id)
                    .and_then(|pane| pane.current_directory())
            },
        );
        if let Err(error) = session::save(path, &saved) {
            eprintln!("failed to save session: {error}");
        }
    }

    fn create_pane_window(
        &mut self,
        handle: ShellLoop<'_>,
        cwd: &Path,
    ) -> Result<WindowId, Box<dyn Error>> {
        match handle {
            ShellLoop::Winit(event_loop) => {
                let chrome = Arc::clone(
                    self.chrome_window
                        .as_ref()
                        .ok_or("chrome window is not initialized")?,
                );
                NativePaneHost::new(chrome).create_pane(
                    &mut self.processor,
                    event_loop,
                    cwd,
                    &self.terminal_options,
                )
            }
            ShellLoop::Headless(headless) => {
                let mut options = WindowOptions::default();
                options.terminal_options = self.terminal_options.clone();
                options.terminal_options.working_directory = Some(cwd.to_owned());
                HeadlessPaneHost.create_pane(&mut self.processor, headless, options)
            }
        }
    }

    fn create_pane_window_with_options(
        &mut self,
        handle: ShellLoop<'_>,
        options: WindowOptions,
    ) -> Result<WindowId, Box<dyn Error>> {
        match handle {
            ShellLoop::Winit(event_loop) => {
                let chrome = Arc::clone(
                    self.chrome_window
                        .as_ref()
                        .ok_or("chrome window is not initialized")?,
                );
                NativePaneHost::new(chrome).create_pane_with_options(
                    &mut self.processor,
                    event_loop,
                    options,
                )
            }
            ShellLoop::Headless(headless) => {
                HeadlessPaneHost.create_pane(&mut self.processor, headless, options)
            }
        }
    }

    /// Re-sync geometry and visibility after a topology change, then refresh focus affordances.
    ///
    /// Chrome calls are no-ops without a chrome window, so headed and headless share this tail.
    fn after_topology_change(&mut self, handle: ShellLoop<'_>) {
        match handle {
            ShellLoop::Winit(_) => self.sync_visibility_and_geometry(),
            ShellLoop::Headless(headless) => self.sync_headless_visibility_and_geometry(headless),
        }
        // A PTY can exit while another application is active. Automatic layout maintenance
        // must not activate the application; explicit focus requests still use activate_pane.
        #[cfg(target_os = "macos")]
        let restore_focus = self.chrome_window.is_none() || platform::application_is_active();
        #[cfg(not(target_os = "macos"))]
        let restore_focus = true;
        if restore_focus {
            self.focus_active_pane();
        }
        self.request_chrome_redraw();
    }

    fn platform_window_id(&self, ipc_window_id: u64) -> Option<WindowId> {
        self.pane_index.keys().copied().find(|window_id| {
            self.processor
                .window(*window_id)
                .is_some_and(|pane| pane.ipc_window_id() == ipc_window_id)
        })
    }

    fn caller_key(
        &self,
        ipc_window_id: Option<u64>,
    ) -> Result<Option<PaneKey>, vivido::host::IpcError> {
        let Some(ipc_window_id) = ipc_window_id else {
            return Ok(None);
        };
        self.platform_window_id(ipc_window_id)
            .and_then(|window_id| self.pane_index.get(&window_id).copied())
            .map(Some)
            .ok_or_else(|| {
                vivido::host::IpcError::new(
                    "window_not_found",
                    "calling pane is not part of this Vivida instance",
                )
            })
    }

    fn resolve_workspace_id(
        &self,
        workspace_id: Option<u64>,
        workspace_name: Option<&str>,
        workspace_ordinal: Option<u64>,
        caller: Option<PaneKey>,
    ) -> Result<WorkspaceId, vivido::host::IpcError> {
        if [
            workspace_id.is_some(),
            workspace_name.is_some(),
            workspace_ordinal.is_some(),
        ]
        .into_iter()
        .filter(|selected| *selected)
        .count()
            > 1
        {
            return Err(vivido::host::IpcError::new(
                "invalid_params",
                "workspace selectors are mutually exclusive",
            ));
        }
        let matched = if let Some(id) = workspace_id {
            self.workspaces
                .iter()
                .find(|workspace| workspace.id == WorkspaceId(id))
        } else if let Some(name) = workspace_name {
            let name = normalize_name(name).map_err(|error| {
                vivido::host::IpcError::new("invalid_params", error.to_string())
            })?;
            self.workspaces
                .iter()
                .find(|workspace| names_equal(&workspace.label, &name))
        } else if let Some(ordinal) = workspace_ordinal {
            ordinal_index(ordinal).and_then(|index| self.workspaces.get(index))
        } else if let Some(caller) = caller {
            self.workspaces
                .iter()
                .find(|workspace| workspace.id == caller.workspace_id)
        } else if self.workspaces.len() == 1 {
            self.workspaces.first()
        } else {
            return Err(vivido::host::IpcError::new(
                "ambiguous_selector",
                "workspace must be specified when more than one workspace exists",
            ));
        };
        matched.map(|workspace| workspace.id).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "workspace selector did not match")
        })
    }

    fn resolve_tab_id(
        &self,
        workspace_id: WorkspaceId,
        tab_id: Option<u64>,
        tab_name: Option<&str>,
        tab_ordinal: Option<u64>,
        caller: Option<PaneKey>,
        use_active_default: bool,
    ) -> Result<TabId, vivido::host::IpcError> {
        if [tab_id.is_some(), tab_name.is_some(), tab_ordinal.is_some()]
            .into_iter()
            .filter(|selected| *selected)
            .count()
            > 1
        {
            return Err(vivido::host::IpcError::new(
                "invalid_params",
                "tab selectors are mutually exclusive",
            ));
        }
        let workspace = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        let matched = if let Some(id) = tab_id {
            workspace.tabs.iter().find(|tab| tab.id == TabId(id))
        } else if let Some(name) = tab_name {
            let name = normalize_name(name).map_err(|error| {
                vivido::host::IpcError::new("invalid_params", error.to_string())
            })?;
            workspace
                .tabs
                .iter()
                .find(|tab| names_equal(&tab.title, &name))
        } else if let Some(ordinal) = tab_ordinal {
            ordinal_index(ordinal).and_then(|index| workspace.tabs.get(index))
        } else if let Some(caller) = caller.filter(|caller| caller.workspace_id == workspace_id) {
            workspace.tabs.iter().find(|tab| tab.id == caller.tab_id)
        } else if workspace.tabs.len() == 1 {
            workspace.tabs.first()
        } else if use_active_default {
            workspace
                .tabs
                .iter()
                .find(|tab| tab.id == workspace.active_tab)
        } else {
            return Err(vivido::host::IpcError::new(
                "ambiguous_selector",
                "tab must be specified when more than one tab exists",
            ));
        };
        matched.map(|tab| tab.id).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "tab selector did not match")
        })
    }

    fn validate_unique_workspace_name(
        &self,
        name: &str,
        except: Option<WorkspaceId>,
    ) -> Result<String, vivido::host::IpcError> {
        let name = normalize_name(name)
            .map_err(|error| vivido::host::IpcError::new("invalid_params", error.to_string()))?;
        if self
            .workspaces
            .iter()
            .any(|workspace| Some(workspace.id) != except && names_equal(&workspace.label, &name))
        {
            return Err(vivido::host::IpcError::new(
                "name_conflict",
                "workspace name is already in use",
            ));
        }
        Ok(name)
    }

    fn validate_unique_tab_name(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        except: Option<TabId>,
    ) -> Result<String, vivido::host::IpcError> {
        let name = normalize_name(name)
            .map_err(|error| vivido::host::IpcError::new("invalid_params", error.to_string()))?;
        let workspace = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        if workspace
            .tabs
            .iter()
            .any(|tab| Some(tab.id) != except && names_equal(&tab.title, &name))
        {
            return Err(vivido::host::IpcError::new(
                "name_conflict",
                "tab name is already in use in this workspace",
            ));
        }
        Ok(name)
    }

    fn create_workspace(
        &mut self,
        handle: ShellLoop<'_>,
        cwd: PathBuf,
    ) -> Result<WorkspaceId, Box<dyn Error>> {
        self.end_split_drag();
        let pane_window_id = self.create_pane_window(handle, &cwd)?;
        let workspace_id = WorkspaceId(self.next_workspace_id);
        self.next_workspace_id += 1;
        let label = unique_name(
            &workspace_label(&cwd),
            self.workspaces
                .iter()
                .map(|workspace| workspace.label.as_str()),
        );
        let workspace = Workspace::new(workspace_id, label, cwd, pane_window_id);
        self.pane_index.insert(
            pane_window_id,
            PaneKey {
                workspace_id,
                tab_id: TabId(1),
                pane_id: PaneId(1),
            },
        );
        self.workspaces.push(workspace);
        self.active_workspace = Some(workspace_id);
        self.closing_workspaces.remove(&workspace_id);
        self.after_topology_change(handle);
        Ok(workspace_id)
    }

    fn active_workspace(&self) -> Option<&Workspace> {
        let id = self.active_workspace?;
        self.workspaces.iter().find(|workspace| workspace.id == id)
    }

    fn active_workspace_mut(&mut self) -> Option<&mut Workspace> {
        let id = self.active_workspace?;
        self.workspaces
            .iter_mut()
            .find(|workspace| workspace.id == id)
    }

    fn active_pane_cwd(&self) -> PathBuf {
        self.active_workspace()
            .and_then(Workspace::active_tab)
            .and_then(|tab| tab.focused_window_id())
            .and_then(|window_id| self.processor.window(window_id))
            .and_then(|pane| pane.current_directory())
            .unwrap_or_else(|| self.launch_cwd.clone())
    }

    fn switch_workspace(&mut self, workspace_id: WorkspaceId) {
        self.end_split_drag();
        if self.active_workspace == Some(workspace_id)
            || !self
                .workspaces
                .iter()
                .any(|workspace| workspace.id == workspace_id)
            || self.closing_workspaces.contains(&workspace_id)
        {
            return;
        }
        self.active_workspace = Some(workspace_id);
        self.sync_visibility_and_geometry();
        self.focus_active_pane();
        self.request_chrome_redraw();
    }

    fn create_tab(&mut self, handle: ShellLoop<'_>) {
        self.create_tab_with_options(handle, None);
    }

    /// Add a tab to the active workspace, optionally running something other than the shell.
    fn create_tab_with_options(&mut self, handle: ShellLoop<'_>, options: Option<WindowOptions>) {
        self.end_split_drag();
        let window = match options {
            Some(options) => self.create_pane_window_with_options(handle, options),
            None => {
                let cwd = self.active_pane_cwd();
                self.create_pane_window(handle, &cwd)
            }
        };
        let window_id = match window {
            Ok(window_id) => window_id,
            Err(error) => {
                eprintln!("failed to create tab: {error}");
                return;
            }
        };
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        let workspace_id = workspace.id;
        let tab_id = workspace.add_tab(window_id);
        workspace.refresh_tab_display_titles();
        self.pane_index.insert(
            window_id,
            PaneKey {
                workspace_id,
                tab_id,
                pane_id: PaneId(1),
            },
        );
        self.after_topology_change(handle);
    }

    fn switch_tab(&mut self, handle: ShellLoop<'_>, tab_id: TabId) {
        self.end_split_drag();
        if self
            .active_workspace_mut()
            .is_some_and(|workspace| workspace.switch_tab(tab_id))
        {
            self.after_topology_change(handle);
        }
    }

    /// Close the focused pane at the user's request, asking first if it is running a program.
    fn close_active_pane(&mut self) {
        self.end_split_drag();
        let window_id = self
            .active_workspace()
            .and_then(Workspace::active_tab)
            .and_then(|tab| tab.focused_window_id());
        if let Some(window_id) = window_id.and_then(|id| self.processor.window(id).map(|_| id))
            && self.confirm_closing(&[window_id], "Close this pane?", "this pane", "Close")
            && let Some(pane) = self.processor.window(window_id)
        {
            let _ = pane.signal_process_group(pane_close_signal());
        }
    }

    /// Close a workspace at the user's request, asking first if any of its panes is running a
    /// program. Automation closes workspaces through [`Self::close_workspace`] directly.
    fn request_close_workspace(&mut self, handle: ShellLoop<'_>, workspace_id: WorkspaceId) {
        let Some(workspace) = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        let panes = workspace_windows(workspace);
        let title = format!("Close space \"{}\"?", workspace.label);
        if self.confirm_closing(&panes, &title, "this space", "Close") {
            self.close_workspace(handle, workspace_id);
        }
    }

    /// Quit at the user's request, asking first if any pane is running a program. The layout is
    /// saved either way and restored next time.
    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        let panes = self
            .workspaces
            .iter()
            .flat_map(workspace_windows)
            .collect::<Vec<_>>();
        if self.confirm_closing(&panes, "Quit Vivida?", "Vivida", "Quit") {
            event_loop.exit();
        }
    }

    /// Whether closing these panes may go ahead: silently when none is running a program,
    /// otherwise only if the user confirms.
    fn confirm_closing(
        &self,
        panes: &[WindowId],
        title: &str,
        subject: &str,
        action: &str,
    ) -> bool {
        let programs = self.processor.running_programs(panes.iter().copied());
        programs.is_empty()
            || vivido::shell::confirm_close(
                self.chrome_window
                    .as_deref()
                    .map(|chrome| chrome as &dyn winit::raw_window_handle::HasWindowHandle),
                &vivido::shell::CloseConfirmation {
                    title,
                    subject,
                    action,
                    programs: &programs,
                },
            )
    }

    fn close_workspace(&mut self, handle: ShellLoop<'_>, workspace_id: WorkspaceId) {
        self.end_split_drag();
        let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        if self.closing_workspaces.contains(&workspace_id) {
            return;
        }

        if self.workspaces.len() > 1 && self.active_workspace == Some(workspace_id) {
            let next_index = if index + 1 < self.workspaces.len() {
                index + 1
            } else {
                index - 1
            };
            self.active_workspace = Some(self.workspaces[next_index].id);
        }

        self.closing_workspaces.insert(workspace_id);
        let pane_ids = self
            .pane_index
            .iter()
            .filter_map(|(window_id, key)| (key.workspace_id == workspace_id).then_some(*window_id))
            .collect::<Vec<_>>();
        for window_id in pane_ids {
            if let Some(pane) = self.processor.window_mut(window_id) {
                pane.set_automation_visible(false);
                if let Err(error) = pane.signal_process_group(pane_close_signal()) {
                    eprintln!("failed to close pane {window_id:?}: {error:?}");
                }
            }
        }
        self.after_topology_change(handle);
    }

    fn split_active_pane(&mut self, handle: ShellLoop<'_>, axis: Axis) {
        self.end_split_drag();
        let Some(workspace) = self.active_workspace() else {
            return;
        };
        let Some(tab) = workspace.active_tab() else {
            return;
        };
        let focused_pane = tab.focused_pane;
        let Some(focused_window) = tab.window_id(focused_pane) else {
            return;
        };
        let Some(rect) = self.pane_rects.get(&focused_window).copied() else {
            return;
        };
        let scale = match handle {
            ShellLoop::Winit(_) => self
                .chrome_window
                .as_ref()
                .map_or(1.0, |window| window.scale_factor()),
            ShellLoop::Headless(_) => HEADLESS_SCALE,
        };
        let enough_room = match axis {
            Axis::Horizontal => {
                rect.width >= (chrome::MIN_PANE_WIDTH_LOGICAL * 2.0 * scale).round() as u32
            }
            Axis::Vertical => {
                rect.height >= (chrome::MIN_PANE_HEIGHT_LOGICAL * 2.0 * scale).round() as u32
            }
        };
        if !enough_room {
            return;
        }

        let cwd = self
            .processor
            .window(focused_window)
            .and_then(|pane| pane.current_directory())
            .unwrap_or_else(|| workspace.identity_cwd.clone());
        let Ok(window_id) = self.create_pane_window(handle, &cwd) else {
            return;
        };

        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        let workspace_id = workspace.id;
        let Some(tab) = workspace.active_tab_mut() else {
            return;
        };
        let tab_id = tab.id;
        let Some(pane_id) = tab.split(axis, window_id) else {
            if let Some(pane) = self.processor.window(window_id) {
                let _ = pane.signal_process_group(pane_close_signal());
            }
            return;
        };
        self.pane_index.insert(
            window_id,
            PaneKey {
                workspace_id,
                tab_id,
                pane_id,
            },
        );
        self.after_topology_change(handle);
    }

    fn creation_result(
        &self,
        window_id: WindowId,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        let key = self.pane_index.get(&window_id).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "new pane disappeared")
        })?;
        let ipc_window_id = self
            .processor
            .window(window_id)
            .map(|pane| pane.ipc_window_id())
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "new pane disappeared")
            })?;
        Ok(serde_json::json!({
            "workspace_id": key.workspace_id.0,
            "tab_id": key.tab_id.0,
            "pane_id": key.pane_id.0,
            "window_id": ipc_window_id,
        }))
    }

    fn host_create_workspace(
        &mut self,
        handle: ShellLoop<'_>,
        params: CreateWorkspaceOptions,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        self.end_split_drag();
        let CreateWorkspaceOptions { name, mut options } = params;
        let cwd = options
            .terminal_options
            .working_directory
            .clone()
            .unwrap_or_else(|| self.active_pane_cwd());
        options.terminal_options.working_directory = Some(cwd.clone());
        let label = if let Some(name) = name {
            self.validate_unique_workspace_name(&name, None)?
        } else {
            unique_name(
                &workspace_label(&cwd),
                self.workspaces
                    .iter()
                    .map(|workspace| workspace.label.as_str()),
            )
        };
        let window_id = self
            .create_pane_window_with_options(handle, options)
            .map_err(|error| vivido::host::IpcError::new("invalid_params", error.to_string()))?;
        let workspace_id = WorkspaceId(self.next_workspace_id);
        self.next_workspace_id = self.next_workspace_id.saturating_add(1);
        self.workspaces
            .push(Workspace::new(workspace_id, label, cwd, window_id));
        self.active_workspace = Some(workspace_id);
        self.closing_workspaces.remove(&workspace_id);
        self.pane_index.insert(
            window_id,
            PaneKey {
                workspace_id,
                tab_id: TabId(1),
                pane_id: PaneId(1),
            },
        );
        self.after_topology_change(handle);
        self.creation_result(window_id)
    }

    fn host_create_tab(
        &mut self,
        handle: ShellLoop<'_>,
        params: CreateTabOptions,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        self.end_split_drag();
        let CreateTabOptions {
            workspace_id,
            workspace_name,
            from_window_id,
            name,
            mut options,
        } = params;
        let caller = self.caller_key(from_window_id)?;
        let workspace_id =
            self.resolve_workspace_id(workspace_id, workspace_name.as_deref(), None, caller)?;
        let custom_title = name
            .as_deref()
            .map(|name| self.validate_unique_tab_name(workspace_id, name, None))
            .transpose()?;
        let default_cwd = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .map(|workspace| workspace.identity_cwd.clone())
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        if options.terminal_options.working_directory.is_none() {
            options.terminal_options.working_directory = Some(default_cwd);
        }
        let window_id = self
            .create_pane_window_with_options(handle, options)
            .map_err(|error| vivido::host::IpcError::new("invalid_params", error.to_string()))?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace disappeared")
            })?;
        let tab_id = workspace.add_tab(window_id);
        if let Some(title) = custom_title
            && let Some(tab) = workspace.tabs.iter_mut().find(|tab| tab.id == tab_id)
        {
            tab.set_custom_title(title);
        }
        workspace.refresh_tab_display_titles();
        self.active_workspace = Some(workspace_id);
        self.pane_index.insert(
            window_id,
            PaneKey {
                workspace_id,
                tab_id,
                pane_id: PaneId(1),
            },
        );
        self.after_topology_change(handle);
        self.creation_result(window_id)
    }

    fn host_split_pane(
        &mut self,
        handle: ShellLoop<'_>,
        params: SplitPaneOptions,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        self.end_split_drag();
        let target = self.platform_window_id(params.window_id).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "target pane not found")
        })?;
        let key = *self.pane_index.get(&target).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "target pane not found")
        })?;
        let cwd = self
            .processor
            .window(target)
            .and_then(|pane| pane.current_directory())
            .unwrap_or_else(|| self.launch_cwd.clone());
        let mut options = params.options.0;
        if options.terminal_options.working_directory.is_none() {
            options.terminal_options.working_directory = Some(cwd);
        }
        let window_id = self
            .create_pane_window_with_options(handle, options)
            .map_err(|error| vivido::host::IpcError::new("invalid_params", error.to_string()))?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == key.workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace disappeared")
            })?;
        workspace.active_tab = key.tab_id;
        let tab = workspace
            .tabs
            .iter_mut()
            .find(|tab| tab.id == key.tab_id)
            .ok_or_else(|| vivido::host::IpcError::new("window_not_found", "tab disappeared"))?;
        tab.focused_pane = key.pane_id;
        let axis = match params.axis {
            SplitAxis::Horizontal => Axis::Horizontal,
            SplitAxis::Vertical => Axis::Vertical,
        };
        let pane_id = tab.split(axis, window_id).ok_or_else(|| {
            vivido::host::IpcError::new("invalid_state", "target pane cannot be split")
        })?;
        self.active_workspace = Some(key.workspace_id);
        self.pane_index.insert(
            window_id,
            PaneKey {
                workspace_id: key.workspace_id,
                tab_id: key.tab_id,
                pane_id,
            },
        );
        self.after_topology_change(handle);
        self.creation_result(window_id)
    }

    fn request_close_panes(&mut self, panes: &[WindowId]) -> Result<(), vivido::host::IpcError> {
        self.end_split_drag();
        for window_id in panes {
            let pane = self.processor.window_mut(*window_id).ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "target pane not found")
            })?;
            pane.set_automation_visible(false);
            pane.signal_process_group(pane_close_signal())
                .map_err(|error| {
                    vivido::host::IpcError::new(
                        "invalid_state",
                        format!("failed to close pane: {error:?}"),
                    )
                })?;
        }
        Ok(())
    }

    fn host_close_pane(
        &mut self,
        ipc_window_id: u64,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        let window_id = self.platform_window_id(ipc_window_id).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "target pane not found")
        })?;
        self.request_close_panes(&[window_id])?;
        Ok(serde_json::json!({"accepted": true, "window_id": ipc_window_id}))
    }

    fn host_close_tab(
        &mut self,
        handle: ShellLoop<'_>,
        target: TabTarget,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        self.end_split_drag();
        let caller = self.caller_key(target.from_window_id)?;
        let workspace_id = self.resolve_workspace_id(
            target.workspace_id,
            target.workspace_name.as_deref(),
            None,
            caller,
        )?;
        let tab_id = self.resolve_tab_id(
            workspace_id,
            target.tab_id,
            target.tab_name.as_deref(),
            None,
            caller,
            false,
        )?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        let panes = workspace
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .map(|tab| tab.panes.values().copied().collect::<Vec<_>>())
            .ok_or_else(|| vivido::host::IpcError::new("window_not_found", "tab not found"))?;
        if workspace.active_tab == tab_id
            && let Some(next) = workspace.tabs.iter().find(|tab| tab.id != tab_id)
        {
            workspace.active_tab = next.id;
        }
        self.request_close_panes(&panes)?;
        self.after_topology_change(handle);
        Ok(
            serde_json::json!({"accepted": true, "workspace_id": workspace_id.0, "tab_id": tab_id.0}),
        )
    }

    fn host_rename_workspace(
        &mut self,
        params: RenameWorkspaceOptions,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        let caller = self.caller_key(params.target.from_window_id)?;
        let workspace_id = self.resolve_workspace_id(
            params.target.workspace_id,
            params.target.workspace_name.as_deref(),
            None,
            caller,
        )?;
        let name = self.validate_unique_workspace_name(&params.name, Some(workspace_id))?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        workspace.label.clone_from(&name);
        self.request_chrome_redraw();
        Ok(serde_json::json!({"workspace_id": workspace_id.0, "workspace_name": name}))
    }

    fn host_rename_tab(
        &mut self,
        params: RenameTabOptions,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        let caller = self.caller_key(params.target.from_window_id)?;
        let workspace_id = self.resolve_workspace_id(
            params.target.workspace_id,
            params.target.workspace_name.as_deref(),
            None,
            caller,
        )?;
        let tab_id = self.resolve_tab_id(
            workspace_id,
            params.target.tab_id,
            params.target.tab_name.as_deref(),
            None,
            caller,
            false,
        )?;
        let name = self.validate_unique_tab_name(workspace_id, &params.name, Some(tab_id))?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        let tab = workspace
            .tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id)
            .ok_or_else(|| vivido::host::IpcError::new("window_not_found", "tab not found"))?;
        tab.set_custom_title(name.clone());
        workspace.refresh_tab_display_titles();
        self.request_chrome_redraw();
        Ok(serde_json::json!({
            "workspace_id": workspace_id.0,
            "tab_id": tab_id.0,
            "tab_name": name,
            "custom_title": true,
        }))
    }

    fn host_reset_tab_title(
        &mut self,
        target: TabTarget,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        let caller = self.caller_key(target.from_window_id)?;
        let workspace_id = self.resolve_workspace_id(
            target.workspace_id,
            target.workspace_name.as_deref(),
            None,
            caller,
        )?;
        let tab_id = self.resolve_tab_id(
            workspace_id,
            target.tab_id,
            target.tab_name.as_deref(),
            None,
            caller,
            false,
        )?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        let tab = workspace
            .tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id)
            .ok_or_else(|| vivido::host::IpcError::new("window_not_found", "tab not found"))?;
        tab.reset_title();
        self.refresh_tab_titles();
        let title = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .expect("the reset workspace exists")
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .map(|tab| tab.title.clone())
            .unwrap_or_default();
        self.request_chrome_redraw();
        Ok(serde_json::json!({
            "workspace_id": workspace_id.0,
            "tab_id": tab_id.0,
            "tab_name": title,
            "custom_title": false,
        }))
    }

    fn host_resolve_pane(
        &self,
        params: ResolvePaneOptions,
    ) -> Result<serde_json::Value, vivido::host::IpcError> {
        if params.pane_id.is_some() && (params.from_pane_id.is_some() || !params.path.is_empty()) {
            return Err(vivido::host::IpcError::new(
                "invalid_params",
                "pane_id cannot be combined with from_pane_id or path",
            ));
        }
        let caller = self.caller_key(params.from_window_id)?;
        let workspace_id = self.resolve_workspace_id(
            params.workspace_id,
            params.workspace_name.as_deref(),
            params.workspace,
            caller,
        )?;
        let tab_id = self.resolve_tab_id(
            workspace_id,
            params.tab_id,
            params.tab_name.as_deref(),
            params.tab,
            caller,
            true,
        )?;
        let (workspace_index, workspace) = self
            .workspaces
            .iter()
            .enumerate()
            .find(|(_, workspace)| workspace.id == workspace_id)
            .ok_or_else(|| {
                vivido::host::IpcError::new("window_not_found", "workspace not found")
            })?;
        let (tab_index, tab) = workspace
            .tabs
            .iter()
            .enumerate()
            .find(|(_, tab)| tab.id == tab_id)
            .ok_or_else(|| vivido::host::IpcError::new("window_not_found", "tab not found"))?;

        let scale = self
            .chrome_window
            .as_ref()
            .map_or(1.0, |chrome| chrome.scale_factor());
        let rects = compute_rects(&tab.root, self.chrome_layout.content, scale);
        let source_pane_id = if let Some(pane_id) = params.pane_id {
            let pane_id = PaneId(pane_id);
            tab.panes.contains_key(&pane_id).then_some(pane_id)
        } else if let Some(pane_id) = params.from_pane_id {
            let pane_id = PaneId(pane_id);
            tab.panes.contains_key(&pane_id).then_some(pane_id)
        } else {
            caller
                .filter(|caller| caller.workspace_id == workspace.id && caller.tab_id == tab.id)
                .map(|caller| caller.pane_id)
                .or(Some(tab.focused_pane))
        }
        .ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "starting pane is not in the tab")
        })?;
        let mut pane_id = source_pane_id;
        let mut steps = Vec::with_capacity(params.path.len());
        for direction in &params.path {
            let next = directional_neighbor(tab, &rects, pane_id, *direction).ok_or_else(|| {
                vivido::host::IpcError::new(
                    "window_not_found",
                    format!("no pane exists {:?} of pane {}", direction, pane_id.0),
                )
            })?;
            steps.push(serde_json::json!({
                "direction": direction,
                "from_pane_id": pane_id.0,
                "to_pane_id": next.0,
            }));
            pane_id = next;
        }
        let window_id = tab.window_id(pane_id).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "resolved pane disappeared")
        })?;
        let pane = self.processor.window(window_id).ok_or_else(|| {
            vivido::host::IpcError::new("window_not_found", "resolved pane disappeared")
        })?;
        let rect = rects.get(&pane_id).copied().unwrap_or_default();
        let target = serde_json::json!({
            "pane_id": pane_id.0,
            "locator": {
                "workspace_name": workspace.label,
                "tab_name": tab.title,
                "pane_id": pane_id.0,
            },
            "split_path": tab.root.pane_path(pane_id),
            "window_id": pane.ipc_window_id(),
            "title": pane.title(),
            "working_directory": pane.current_directory(),
            "rect": pane_rect_json(rect),
            "neighbors": pane_neighbors_json(tab, &rects, pane_id, &self.processor),
        });
        Ok(serde_json::json!({
            "schema_version": 1,
            "selector": {
                "workspace": params.workspace,
                "workspace_id": params.workspace_id,
                "workspace_name": params.workspace_name,
                "tab": params.tab,
                "tab_id": params.tab_id,
                "tab_name": params.tab_name,
                "pane_id": params.pane_id,
                "from_pane_id": params.from_pane_id,
                "path": params.path,
            },
            "scope": {
                "workspace_index": workspace_index + 1,
                "workspace_id": workspace.id.0,
                "workspace_label": workspace.label,
                "tab_index": tab_index + 1,
                "tab_id": tab.id.0,
                "tab_title": tab.title,
            },
            "source_pane_id": source_pane_id.0,
            "steps": steps,
            "target": target,
        }))
    }

    fn layout_json(&self, caller_window_id: Option<u64>) -> serde_json::Value {
        let scale = self
            .chrome_window
            .as_ref()
            .map_or(1.0, |chrome| chrome.scale_factor());
        // Headless has no chrome window to be hidden: visibility is the model hierarchy.
        let chrome_visible = self
            .chrome_window
            .as_ref()
            .is_none_or(|chrome| chrome.is_visible() != Some(false));
        let workspaces = self
            .workspaces
            .iter()
            .enumerate()
            .map(|(workspace_index, workspace)| {
                let tabs = workspace
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(tab_index, tab)| {
                        let rects = compute_rects(&tab.root, self.chrome_layout.content, scale);
                        let panes = tab
                            .panes
                            .iter()
                            .filter_map(|(pane_id, window_id)| {
                                let pane = self.processor.window(*window_id)?;
                                let rect = rects.get(pane_id).copied().unwrap_or_default();
                                let hierarchy_visible = self.active_workspace == Some(workspace.id)
                                    && workspace.active_tab == tab.id
                                    && !self.closing_workspaces.contains(&workspace.id);
                                Some(serde_json::json!({
                                    "pane_id": pane_id.0,
                                    "locator": {
                                        "workspace_name": workspace.label,
                                        "tab_name": tab.title,
                                        "pane_id": pane_id.0,
                                    },
                                    "split_path": tab.root.pane_path(*pane_id),
                                    "window_id": pane.ipc_window_id(),
                                    "is_caller": caller_window_id == Some(pane.ipc_window_id()),
                                    "title": pane.title(),
                                    "working_directory": pane.current_directory(),
                                    "focused": pane.is_focused(),
                                    "os_focused": pane.is_focused(),
                                    "selected_in_host": hierarchy_visible
                                        && tab.focused_pane == *pane_id,
                                    "visible": hierarchy_visible && chrome_visible
                                        && pane.display.window.is_visible() != Some(false),
                                    "rect": pane_rect_json(rect),
                                    "neighbors": pane_neighbors_json(
                                        tab,
                                        &rects,
                                        *pane_id,
                                        &self.processor,
                                    ),
                                }))
                            })
                            .collect::<Vec<_>>();
                        serde_json::json!({
                        "tab_id": tab.id.0,
                            "tab_index": tab_index + 1,
                        "title": tab.title,
                        "custom_title": tab.is_title_custom(),
                            "active": workspace.active_tab == tab.id,
                            "focused_pane_id": tab.focused_pane.0,
                            "layout": layout_node_json(&tab.root, tab, &self.processor),
                            "panes": panes,
                        })
                    })
                    .collect::<Vec<_>>();
                serde_json::json!({
                    "workspace_id": workspace.id.0,
                    "workspace_index": workspace_index + 1,
                    "label": workspace.label,
                    "working_directory": workspace.identity_cwd,
                    "active": self.active_workspace == Some(workspace.id),
                    "active_tab_id": workspace.active_tab.0,
                    "closing": self.closing_workspaces.contains(&workspace.id),
                    "tabs": tabs,
                })
            })
            .collect::<Vec<_>>();
        let caller = caller_window_id.map(|ipc_window_id| {
            let located = self
                .platform_window_id(ipc_window_id)
                .and_then(|window_id| {
                    let key = self.pane_index.get(&window_id)?;
                    let workspace_index = self
                        .workspaces
                        .iter()
                        .position(|workspace| workspace.id == key.workspace_id)?;
                    let workspace = &self.workspaces[workspace_index];
                    let tab_index = workspace.tabs.iter().position(|tab| tab.id == key.tab_id)?;
                    let tab = &workspace.tabs[tab_index];
                    let rects = compute_rects(&tab.root, self.chrome_layout.content, scale);
                    let rect = rects.get(&key.pane_id).copied().unwrap_or_default();
                    Some(serde_json::json!({
                        "located": true,
                        "window_id": ipc_window_id,
                        "workspace_index": workspace_index + 1,
                        "workspace_id": key.workspace_id.0,
                        "workspace_name": workspace.label,
                        "tab_index": tab_index + 1,
                        "tab_id": key.tab_id.0,
                        "tab_name": tab.title,
                        "pane_id": key.pane_id.0,
                        "split_path": tab.root.pane_path(key.pane_id),
                        "selected_in_host": self.active_workspace == Some(key.workspace_id)
                            && workspace.active_tab == key.tab_id
                            && tab.focused_pane == key.pane_id,
                        "visible": self.active_workspace == Some(key.workspace_id)
                            && workspace.active_tab == key.tab_id
                            && chrome_visible,
                        "rect": pane_rect_json(rect),
                        "neighbors": pane_neighbors_json(
                            tab,
                            &rects,
                            key.pane_id,
                            &self.processor,
                        ),
                    }))
                });
            located.unwrap_or_else(|| {
                serde_json::json!({
                    "located": false,
                    "window_id": ipc_window_id,
                })
            })
        });
        serde_json::json!({
            "schema_version": 1,
            "caller": caller,
            "active_workspace_id": self.active_workspace.map(|id| id.0),
            "workspaces": workspaces,
        })
    }

    fn set_sidebar_mode(&mut self, mode: SidebarMode) {
        self.sidebar_drag = None;
        self.end_split_drag();
        if self.sidebar_mode == mode {
            return;
        }
        self.sidebar_mode = mode;
        self.sync_visibility_and_geometry();
        self.request_chrome_redraw();
    }

    fn sync_visibility_and_geometry(&mut self) {
        let placed = self.sync_pane_geometry();
        self.sync_pane_visibility(placed);
    }

    /// Offscreen equivalent of `sync_visibility_and_geometry` on the virtual display.
    ///
    /// Pane rects come from the same split-tree engine over the full virtual display; sizes
    /// are applied to the headless windows explicitly since no compositor delivers resizes,
    /// and visibility flips only the automation flag.
    fn sync_headless_visibility_and_geometry(&mut self, headless: &HeadlessLoop) {
        let content = PhysicalRect {
            x: 0,
            y: 0,
            width: HEADLESS_WIDTH,
            height: HEADLESS_HEIGHT,
        };
        // Layout, resolve, and neighbor queries read the chrome content rect: point it at the
        // virtual display so headless reports real geometry through the same code.
        self.chrome_layout.content = content;
        let placements = self
            .active_workspace()
            .and_then(|workspace| {
                workspace.active_tab().map(|tab| {
                    compute_rects(&tab.root, content, HEADLESS_SCALE)
                        .into_iter()
                        .filter_map(|(pane_id, rect)| {
                            tab.panes.get(&pane_id).map(|window_id| (*window_id, rect))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default();
        let active = self.active_workspace;
        let closing = &self.closing_workspaces;
        let visibility = self
            .workspaces
            .iter()
            .flat_map(|workspace| {
                workspace.tabs.iter().flat_map(move |tab| {
                    tab.panes.values().copied().map(move |window_id| {
                        let visible = Some(workspace.id) == active
                            && tab.id == workspace.active_tab
                            && !closing.contains(&workspace.id);
                        (window_id, visible)
                    })
                })
            })
            .collect::<Vec<_>>();
        self.pane_rects.clear();
        let host = HeadlessPaneHost;
        for (window_id, rect) in placements {
            host.move_pane(&mut self.processor, headless, window_id, rect);
            self.pane_rects.insert(window_id, rect);
        }
        for (window_id, visible) in visibility {
            host.reveal(&mut self.processor, window_id, visible);
        }
    }

    fn sync_pane_visibility(&mut self, _placed: PanePlacement) {
        let active = self.active_workspace;
        let closing = &self.closing_workspaces;
        let visibility = self
            .workspaces
            .iter()
            .flat_map(|workspace| {
                workspace.tabs.iter().flat_map(move |tab| {
                    tab.panes.values().copied().map(move |window_id| {
                        let visible = Some(workspace.id) == active
                            && tab.id == workspace.active_tab
                            && !closing.contains(&workspace.id);
                        (window_id, visible)
                    })
                })
            })
            .collect::<Vec<_>>();
        for (window_id, visible) in visibility {
            self.set_native_pane_visibility(window_id, visible);
        }
    }

    fn set_native_pane_visibility(&mut self, window_id: WindowId, visible: bool) {
        let Some(chrome) = self.chrome_window.as_ref().map(Arc::clone) else {
            return;
        };
        NativePaneHost::new(chrome).reveal(&mut self.processor, window_id, visible);
    }

    fn sidebar_cursor(&self, position: PhysicalPosition<f64>) -> Option<CursorIcon> {
        if self.sidebar_drag.is_some() {
            return Some(CursorIcon::EwResize);
        }
        if self.sidebar_mode != SidebarMode::Expanded
            || self.settings_menu_open
            || self.shortcuts_open
            || self.name_editor.is_some()
            || self.name_context_menu.is_some()
            || self.launch_menu.is_some()
            || self.recovery_menu.is_some()
        {
            return None;
        }
        let chrome = self.chrome_window.as_ref()?;
        if chrome_resize_direction(chrome, position).is_some() {
            return None;
        }
        sidebar_resize::resize_handle(self.chrome_layout, self.sidebar_mode, chrome.scale_factor())
            .contains(position.x, position.y)
            .then_some(CursorIcon::EwResize)
    }

    /// Capture sidebar drags before chrome controls or terminal panes receive the gesture.
    fn handle_sidebar_event(&mut self, window_id: WindowId, event: &WindowEvent) -> bool {
        let chrome_event = Some(window_id) == self.chrome_id;
        #[cfg(target_os = "macos")]
        let focus_handoff = chrome_event
            && self.sidebar_pointer_down
            && matches!(event, WindowEvent::Focused(false))
            && platform::application_is_active();
        #[cfg(not(target_os = "macos"))]
        let focus_handoff = false;
        match drag_event(
            event,
            chrome_event,
            self.sidebar_pointer_down,
            focus_handoff,
        ) {
            DragEvent::Start => {
                self.sidebar_pointer_down = false;
                self.sidebar_drag = None;
                if !chrome_event {
                    return false;
                }
                let Some(position) = self.cursor_position else {
                    return false;
                };
                if self.sidebar_cursor(position).is_none() {
                    return false;
                }
                self.end_split_drag();
                self.split_pointer_down = false;
                let Some(chrome) = &self.chrome_window else {
                    return false;
                };
                self.sidebar_drag = Some(SidebarDrag::begin(
                    self.sidebar_width,
                    self.chrome_layout,
                    chrome.scale_factor(),
                    position.x,
                ));
                self.sidebar_pointer_down = true;
                chrome.focus_window();
                self.update_chrome_cursor(position);
                true
            }
            DragEvent::Move(position) => {
                let point = if chrome_event {
                    Some(position)
                } else {
                    self.pane_rects.get(&window_id).map(|rect| {
                        PhysicalPosition::new(
                            position.x + f64::from(rect.x),
                            position.y + f64::from(rect.y),
                        )
                    })
                };
                if let Some(point) = point {
                    self.cursor_position = Some(point);
                    if let (Some(drag), Some(chrome)) = (self.sidebar_drag, &self.chrome_window) {
                        let width = drag.width(point, chrome.inner_size());
                        if self.sidebar_width != width {
                            self.sidebar_width = width;
                            self.sync_pane_geometry();
                            self.request_chrome_redraw();
                        }
                    }
                    self.update_chrome_cursor(point);
                }
                true
            }
            DragEvent::Release => {
                self.sidebar_drag = None;
                self.sidebar_pointer_down = false;
                self.hovered_workspace = None;
                self.request_chrome_redraw();
                if let Some(position) = self.cursor_position {
                    self.update_chrome_cursor(position);
                }
                if self
                    .chrome_window
                    .as_ref()
                    .is_some_and(|window| window.has_focus())
                {
                    self.focus_active_pane();
                }
                true
            }
            DragEvent::Restore => {
                if let Some(drag) = self.sidebar_drag.take() {
                    self.sidebar_width = drag.original_width;
                    self.sync_pane_geometry();
                    self.request_chrome_redraw();
                }
                true
            }
            DragEvent::End => {
                self.sidebar_drag = None;
                false
            }
            DragEvent::Swallow => true,
            DragEvent::Pass => false,
        }
    }

    fn end_split_drag(&mut self) {
        if self.split_drag.take().is_some() {
            self.request_chrome_redraw();
        }
    }

    fn split_context(&self) -> Option<((WorkspaceId, TabId), &layout::Node)> {
        let workspace = self.active_workspace()?;
        let tab = workspace.active_tab()?;
        Some(((workspace.id, tab.id), &tab.root))
    }

    fn split_context_mut(&mut self) -> Option<((WorkspaceId, TabId), &mut layout::Node)> {
        let workspace = self.active_workspace_mut()?;
        let workspace_id = workspace.id;
        let tab = workspace.active_tab_mut()?;
        Some(((workspace_id, tab.id), &mut tab.root))
    }

    fn hovered_split(&self, position: PhysicalPosition<f64>) -> Option<layout::SplitDivider> {
        if self.settings_menu_open
            || self.shortcuts_open
            || self.name_editor.is_some()
            || self.name_context_menu.is_some()
            || self.launch_menu.is_some()
            || self.recovery_menu.is_some()
        {
            return None;
        }
        let (_, root) = self.split_context()?;
        let scale = self.chrome_window.as_ref()?.scale_factor();
        let layout = layout::compute_split_layout(root, self.chrome_layout.content, scale);
        divider_at(&layout.dividers, position, scale).cloned()
    }

    fn split_cursor(&self, position: PhysicalPosition<f64>) -> Option<CursorIcon> {
        self.split_drag
            .as_ref()
            .map(|drag| divider_cursor(drag.axis()))
            .or_else(|| {
                self.hovered_split(position)
                    .map(|divider| divider_cursor(divider.axis))
            })
    }

    fn split_highlight(&self) -> Option<PhysicalRect> {
        self.split_drag
            .as_ref()
            .and_then(SplitDrag::highlight)
            .or_else(|| {
                self.cursor_position
                    .and_then(|position| self.hovered_split(position))
                    .map(|divider| divider.rect)
            })
    }

    fn move_split_drag(&mut self, position: PhysicalPosition<f64>, restore: bool) {
        let Some(mut drag) = self.split_drag.take() else {
            return;
        };
        let area = self.chrome_layout.content;
        let Some(scale) = self
            .chrome_window
            .as_ref()
            .map(|window| window.scale_factor())
        else {
            return;
        };
        let valid = if let Some((owner, root)) = self.split_context_mut() {
            if restore {
                drag.restore(&owner, root, area, scale)
            } else {
                drag.update(&owner, root, area, scale, position)
            }
        } else {
            false
        };
        if valid && !restore {
            self.split_drag = Some(drag);
        }
        self.sync_pane_geometry();
        self.request_chrome_redraw();
    }

    /// Consume a divider's complete pointer sequence before routing any input into terminals.
    fn handle_split_event(&mut self, window_id: WindowId, event: &WindowEvent) -> bool {
        let chrome_event = Some(window_id) == self.chrome_id;
        if let WindowEvent::CursorMoved { position, .. } = event
            && !self.split_pointer_down
        {
            let point = if chrome_event {
                Some(*position)
            } else {
                self.pane_rects.get(&window_id).map(|rect| {
                    PhysicalPosition::new(
                        position.x + f64::from(rect.x),
                        position.y + f64::from(rect.y),
                    )
                })
            };
            if let Some(point) = point {
                let previous_highlight = self.split_highlight();
                self.cursor_position = Some(point);
                if previous_highlight != self.split_highlight() {
                    self.request_chrome_redraw();
                }
                let cursor = self.split_cursor(point);
                if (chrome_event || cursor.is_none() || self.split_hovered_pane != Some(window_id))
                    && let Some(previous) = self.split_hovered_pane.take()
                    && let Some(pane) = self.processor.window_mut(previous)
                {
                    pane.display.window.set_mouse_cursor(CursorIcon::Text);
                }
                if !chrome_event && let Some(cursor) = cursor {
                    if let Some(pane) = self.processor.window_mut(window_id) {
                        pane.display.window.set_mouse_cursor(cursor);
                        self.split_hovered_pane = Some(window_id);
                    }
                    return true;
                }
            }
        }
        // A click in another macOS child pane can briefly take key focus from the chrome.
        // Keep the divider capture while the application itself is still active.
        #[cfg(target_os = "macos")]
        let focus_handoff = chrome_event
            && self.split_pointer_down
            && matches!(event, WindowEvent::Focused(false))
            && platform::application_is_active();
        #[cfg(not(target_os = "macos"))]
        let focus_handoff = false;
        match drag_event(event, chrome_event, self.split_pointer_down, focus_handoff) {
            DragEvent::End => {
                self.split_drag = None;
                self.request_chrome_redraw();
                false
            }
            DragEvent::Restore => {
                self.move_split_drag(PhysicalPosition::new(0.0, 0.0), true);
                true
            }
            DragEvent::Move(position) => {
                let point = if chrome_event {
                    Some(position)
                } else {
                    self.pane_rects.get(&window_id).map(|rect| {
                        PhysicalPosition::new(
                            position.x + f64::from(rect.x),
                            position.y + f64::from(rect.y),
                        )
                    })
                };
                if let Some(point) = point {
                    self.cursor_position = Some(point);
                    self.move_split_drag(point, false);
                }
                true
            }
            DragEvent::Release => {
                self.split_drag = None;
                self.split_pointer_down = false;
                self.request_chrome_redraw();
                if let Some(position) = self.cursor_position {
                    self.update_chrome_cursor(position);
                }
                if self
                    .chrome_window
                    .as_ref()
                    .is_some_and(|window| window.has_focus())
                {
                    self.focus_active_pane();
                }
                true
            }
            DragEvent::Start => {
                // A fresh press also clears a capture whose release happened outside this app.
                self.split_pointer_down = false;
                self.split_drag = None;
                if (!chrome_event && !self.pane_rects.contains_key(&window_id))
                    || self.settings_menu_open
                    || self.shortcuts_open
                    || self.name_editor.is_some()
                    || self.name_context_menu.is_some()
                    || self.launch_menu.is_some()
                    || self.recovery_menu.is_some()
                {
                    return false;
                }
                let (Some(position), Some(chrome)) =
                    (self.cursor_position, self.chrome_window.as_ref())
                else {
                    return false;
                };
                let Some((owner, root)) = self.split_context() else {
                    return false;
                };
                self.split_drag = SplitDrag::begin(
                    owner,
                    root,
                    self.chrome_layout.content,
                    chrome.scale_factor(),
                    position,
                );
                if self.split_drag.is_none() {
                    return false;
                }
                self.split_pointer_down = true;
                chrome.focus_window();
                self.update_chrome_cursor(position);
                self.request_chrome_redraw();
                true
            }
            DragEvent::Swallow => true,
            DragEvent::Pass => false,
        }
    }

    fn sync_pane_geometry(&mut self) -> PanePlacement {
        let Some(chrome) = &self.chrome_window else {
            return PanePlacement;
        };
        let size = chrome.inner_size();
        let scale = chrome.scale_factor();
        self.chrome_layout =
            compute_chrome_layout(size, scale, self.sidebar_mode, self.sidebar_width);
        if self.split_drag.as_ref().is_some_and(|drag| {
            self.split_context().is_none_or(|(owner, root)| {
                !drag.valid(&owner, root, self.chrome_layout.content, scale)
            })
        }) {
            self.split_drag = None;
        }
        let Some(workspace) = self.active_workspace() else {
            return PanePlacement;
        };
        let Some(tab) = workspace.active_tab() else {
            return PanePlacement;
        };
        let rects = compute_rects(&tab.root, self.chrome_layout.content, scale);
        let placements = tab
            .panes
            .iter()
            .filter_map(|(pane_id, window_id)| rects.get(pane_id).map(|rect| (*window_id, *rect)))
            .collect::<Vec<_>>();

        self.pane_rects.clear();
        let host = NativePaneHost::new(Arc::clone(chrome));
        for (window_id, rect) in placements {
            host.move_pane(&mut self.processor, window_id, rect);
            self.pane_rects.insert(window_id, rect);
        }
        PanePlacement
    }

    fn resize_active_pane_layout(
        &mut self,
        handle: ShellLoop<'_>,
        window_id: WindowId,
        width: u32,
        height: u32,
    ) -> Option<PhysicalRect> {
        self.end_split_drag();
        let key = self.pane_index.get(&window_id).copied()?;
        let scale = match handle {
            ShellLoop::Winit(_) => self.chrome_window.as_ref()?.scale_factor(),
            ShellLoop::Headless(_) => HEADLESS_SCALE,
        };
        // Headless has no chrome window, so the split tree fills the virtual display.
        let content = match handle {
            ShellLoop::Winit(_) => self.chrome_layout.content,
            ShellLoop::Headless(_) => PhysicalRect {
                x: 0,
                y: 0,
                width: HEADLESS_WIDTH,
                height: HEADLESS_HEIGHT,
            },
        };
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == key.workspace_id)?;
        let tab = workspace.tabs.iter_mut().find(|tab| tab.id == key.tab_id)?;
        resize_pane(&mut tab.root, key.pane_id, width, height, content, scale)?;
        match handle {
            ShellLoop::Winit(_) => {
                self.sync_pane_geometry();
            }
            ShellLoop::Headless(headless) => {
                self.sync_headless_visibility_and_geometry(headless);
            }
        }
        self.pane_rects.get(&window_id).copied()
    }

    fn focus_active_pane(&mut self) {
        if self.split_drag.is_some() {
            return;
        }
        let window_id = self
            .active_workspace()
            .and_then(Workspace::active_tab)
            .and_then(|tab| tab.focused_window_id());
        let Some(chrome) = self.chrome_window.as_ref().map(Arc::clone) else {
            // Headless: track keyboard focus in the automation state instead of the OS.
            if let Some(focused) = window_id {
                for pane_id in self.pane_index.keys().copied().collect::<Vec<_>>() {
                    if let Some(pane) = self.processor.window_mut(pane_id) {
                        pane.set_automation_focused(pane_id == focused);
                    }
                }
            }
            return;
        };
        if let Some(window_id) = window_id {
            NativePaneHost::new(chrome).focus(&mut self.processor, window_id);
        }
        #[cfg(target_os = "linux")]
        self.sync_embedded_focus();
    }

    fn record_focused_pane(&mut self, window_id: WindowId) -> bool {
        let Some(key) = self.pane_index.get(&window_id).copied() else {
            return false;
        };
        focus_owned_pane(&mut self.workspaces, self.active_workspace, key, window_id)
    }

    fn focus_clicked_pane(&mut self, window_id: WindowId) {
        if !self.record_focused_pane(window_id) {
            return;
        }
        self.focus_active_pane();
    }

    fn select_pane(&mut self, window_id: WindowId) -> bool {
        let Some(key) = self.pane_index.get(&window_id).copied() else {
            return false;
        };
        let Some(workspace) = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == key.workspace_id)
        else {
            return false;
        };
        let Some(tab) = workspace.tabs.iter_mut().find(|tab| tab.id == key.tab_id) else {
            return false;
        };
        if tab.window_id(key.pane_id) != Some(window_id) {
            return false;
        }
        self.active_workspace = Some(key.workspace_id);
        workspace.active_tab = key.tab_id;
        tab.focused_pane = key.pane_id;
        self.sync_visibility_and_geometry();
        self.request_chrome_redraw();
        true
    }

    fn activate_pane(&mut self, window_id: WindowId) -> bool {
        self.end_split_drag();
        if !self.select_pane(window_id) {
            return false;
        }
        self.focus_active_pane();
        true
    }

    fn alternative_tab_pane(&self, source: WindowId) -> Option<WindowId> {
        let source_key = self.pane_index.get(&source)?;
        self.workspaces.iter().find_map(|workspace| {
            workspace.tabs.iter().find_map(|tab| {
                (workspace.id != source_key.workspace_id || tab.id != source_key.tab_id)
                    .then(|| tab.focused_window_id())
                    .flatten()
            })
        })
    }

    fn focused_pane_id(&self) -> Option<WindowId> {
        self.active_workspace()
            .and_then(Workspace::active_tab)
            .and_then(|tab| tab.focused_window_id())
    }

    #[cfg(target_os = "linux")]
    fn embedded_pane_at(&self, position: PhysicalPosition<f64>) -> Option<WindowId> {
        if self.settings_menu_open
            && self
                .chrome_hits
                .settings_menu
                .contains(position.x, position.y)
        {
            return None;
        }
        if ((self.name_context_menu.is_some()
            || self.recovery_menu.is_some()
            || self.launch_menu.is_some())
            && self
                .chrome_hits
                .context_menu
                .contains(position.x, position.y))
            || (self.name_editor.is_some()
                && self
                    .chrome_hits
                    .rename_editor
                    .contains(position.x, position.y))
        {
            return None;
        }
        self.pane_rects.iter().find_map(|(window_id, rect)| {
            rect.contains(position.x, position.y).then_some(*window_id)
        })
    }

    #[cfg(target_os = "linux")]
    fn sync_embedded_focus(&mut self) {
        let next = self.focused_pane_id();
        if next == self.embedded_focused_pane {
            return;
        }
        if let Some(previous) = self.embedded_focused_pane.take() {
            self.route_embedded_event(previous, WindowEvent::Focused(false));
        }
        if let Some(next) = next {
            self.route_embedded_event(next, WindowEvent::Focused(true));
            self.embedded_focused_pane = Some(next);
        }
    }

    #[cfg(target_os = "linux")]
    fn clear_embedded_focus(&mut self) {
        if let Some(previous) = self.embedded_focused_pane.take() {
            self.route_embedded_event(previous, WindowEvent::Focused(false));
        }
    }

    #[cfg(target_os = "linux")]
    fn route_embedded_event(&mut self, window_id: WindowId, event: WindowEvent) {
        self.processor
            .handle_embedded_window_event(window_id, event);
        self.sync_embedded_input_state(window_id);
        if self.processor.has_pending_embedded_redraw() {
            self.request_chrome_redraw();
        }
    }

    #[cfg(target_os = "linux")]
    fn sync_embedded_input_state(&self, window_id: WindowId) {
        let (Some(chrome), Some(state), Some(rect)) = (
            &self.chrome_window,
            self.processor.embedded_input_state(window_id),
            self.pane_rects.get(&window_id),
        ) else {
            return;
        };
        // Only the pane the pointer is actually over (or one it captured) owns the chrome's
        // cursor icon. Applying the focused pane's cursor unconditionally on every redraw would
        // stomp the resize-border arrow the instant a terminal blink or other redraw fires while
        // the pointer sits in the chrome's own resize gutter or tab strip.
        let pointer_owns_cursor = !self.sidebar_pointer_down
            && (self.embedded_pointer_capture == Some(window_id)
                || self
                    .cursor_position
                    .is_some_and(|position| rect.contains(position.x, position.y)));
        if pointer_owns_cursor {
            chrome.set_cursor(state.cursor);
            chrome.set_cursor_visible(state.cursor_visible);
        }
        chrome.set_ime_allowed(state.ime_allowed);
        if let Some((position, size)) = state.ime_cursor_area {
            chrome.set_ime_cursor_area(
                PhysicalPosition::new(
                    position.x + f64::from(rect.x),
                    position.y + f64::from(rect.y),
                ),
                size,
            );
        }
    }

    fn reap_closed_panes(&mut self, handle: ShellLoop<'_>) {
        let closed = self
            .pane_index
            .keys()
            .copied()
            .filter(|window_id| self.processor.window(*window_id).is_none())
            .collect::<Vec<_>>();
        if closed.is_empty() {
            return;
        }

        self.end_split_drag();
        for window_id in closed {
            self.pane_rects.remove(&window_id);
            let Some(key) = self.pane_index.remove(&window_id) else {
                continue;
            };
            remove_owned_pane(&mut self.workspaces, key);
        }
        for workspace in &mut self.workspaces {
            workspace.remove_empty_tabs();
        }

        let empty_workspaces = self
            .workspaces
            .iter()
            .filter(|workspace| workspace.pane_count() == 0)
            .map(|workspace| workspace.id)
            .collect::<Vec<_>>();
        for workspace_id in empty_workspaces {
            self.remove_empty_workspace(workspace_id);
        }

        if self.workspaces.is_empty() {
            handle.exit();
            return;
        }
        if self.active_workspace.is_none_or(|active| {
            !self
                .workspaces
                .iter()
                .any(|workspace| workspace.id == active)
        }) {
            self.active_workspace = self.workspaces.first().map(|workspace| workspace.id);
        }
        self.after_topology_change(handle);
    }

    fn remove_empty_workspace(&mut self, workspace_id: WorkspaceId) {
        self.closing_workspaces.remove(&workspace_id);
        self.workspaces
            .retain(|workspace| workspace.id != workspace_id);
        if self.active_workspace == Some(workspace_id) {
            self.active_workspace = self.workspaces.first().map(|workspace| workspace.id);
        }
    }

    fn render_chrome(&mut self) {
        self.processor.draw_pending_embedded_windows();
        let Some(chrome) = &self.chrome_window else {
            return;
        };
        #[cfg(target_os = "linux")]
        if let Some(window_id) = self.focused_pane_id() {
            self.sync_embedded_input_state(window_id);
        }
        if self.settings_menu_open
            && self.settings_menu_window.is_none()
            && let (Some(renderer), Some(size)) = (
                &mut self.settings_menu_renderer,
                self.settings_menu_embedded_size,
            )
            && let Err(error) = renderer.render(size, self.settings_menu_hover, self.locale)
        {
            eprintln!("failed to render embedded settings menu: {error}");
        }
        if self.shortcuts_open
            && self.shortcuts_window.is_none()
            && let (Some(renderer), Some(size)) =
                (&mut self.shortcuts_renderer, self.shortcuts_embedded_size)
            && let Err(error) = renderer.render(
                size,
                ShortcutsRenderState {
                    locale: self.locale,
                    scroll: self.shortcuts_scroll,
                    hovered_close: self.shortcuts_hover_close,
                    about: self.about_open,
                },
            )
        {
            eprintln!("failed to render embedded shortcuts: {error}");
        }
        let mut embedded_frames = self
            .pane_rects
            .iter()
            .filter_map(|(window_id, rect)| {
                let frame = self.processor.embedded_frame(*window_id)?;
                Some(EmbeddedFramePlacement {
                    frame,
                    origin: PhysicalPosition::new(
                        u32::try_from(rect.x).ok()?,
                        u32::try_from(rect.y).ok()?,
                    ),
                })
            })
            .collect::<Vec<_>>();
        if self.settings_menu_open
            && self.settings_menu_window.is_none()
            && let Some(frame) = self
                .settings_menu_renderer
                .as_ref()
                .and_then(SettingsMenuRenderer::embedded_frame)
        {
            let frame_width = frame.size.width;
            embedded_frames.push(EmbeddedFramePlacement {
                frame,
                origin: PhysicalPosition::new(
                    u32::try_from(
                        self.chrome_hits
                            .gear
                            .right()
                            .saturating_sub(i32::try_from(frame_width).unwrap_or(i32::MAX)),
                    )
                    .unwrap_or_default(),
                    u32::try_from(self.chrome_hits.gear.bottom()).unwrap_or_default(),
                ),
            });
        }
        if self.shortcuts_open
            && self.shortcuts_window.is_none()
            && let Some(frame) = self
                .shortcuts_renderer
                .as_ref()
                .and_then(ShortcutsRenderer::embedded_frame)
        {
            let panel = self.chrome_hits.shortcuts;
            embedded_frames.push(EmbeddedFramePlacement {
                frame,
                origin: PhysicalPosition::new(
                    u32::try_from(panel.x).unwrap_or_default(),
                    u32::try_from(panel.y).unwrap_or_default(),
                ),
            });
        }
        let context_menu = self
            .launch_menu
            .map(|menu| ContextMenuRenderState {
                anchor: menu.anchor,
                recovery_actions: false,
                reset_title: false,
                launch_entries: self.launch_entries.as_deref(),
                selected: menu.selected,
            })
            .or_else(|| {
                self.recovery_menu
                    .map(|menu| ContextMenuRenderState {
                        anchor: menu.anchor,
                        recovery_actions: true,
                        reset_title: false,
                        launch_entries: None,
                        selected: None,
                    })
                    .or_else(|| {
                        self.name_context_menu.map(|menu| ContextMenuRenderState {
                            anchor: menu.anchor,
                            recovery_actions: false,
                            reset_title: matches!(menu.target, NameTarget::Tab { .. }),
                            launch_entries: None,
                            selected: None,
                        })
                    })
            });
        let editor_display = self.name_editor.as_ref().map(NameEditor::display_value);
        let rename_editor = self
            .name_editor
            .as_ref()
            .zip(editor_display.as_deref())
            .filter(|_| self.rename_editor_window.is_none())
            .map(|(editor, display_value)| RenameEditorRenderState {
                label: match editor.target {
                    NameTarget::Workspace(_) => Label::RenameSpace.t(self.locale),
                    NameTarget::Tab { .. } => Label::RenameTab.t(self.locale),
                },
                display_value,
                error: editor.error.as_deref(),
            });
        let split_highlight = self.split_highlight();
        let Some(renderer) = &mut self.chrome_renderer else {
            return;
        };
        match renderer.render(
            chrome.inner_size(),
            ChromeRenderState {
                cursor: self.cursor_position,
                split_highlight,
                sidebar_mode: self.sidebar_mode,
                sidebar_width: self.sidebar_width,
                workspaces: &self.workspaces,
                active_workspace: self.active_workspace,
                hovered_workspace: self.hovered_workspace,
                fullscreen: chrome.fullscreen().is_some(),
                #[cfg(target_os = "linux")]
                maximized: chrome.is_maximized(),
                settings_menu_open: self.settings_menu_open && self.settings_menu_window.is_none(),
                settings_menu_hover: self.settings_menu_hover,
                update_available: self.update_available,
                shortcuts: (self.shortcuts_open && self.shortcuts_window.is_none()).then_some(
                    ShortcutsRenderState {
                        locale: self.locale,
                        scroll: self.shortcuts_scroll,
                        hovered_close: self.shortcuts_hover_close,
                        about: self.about_open,
                    },
                ),
                context_menu,
                rename_editor,
                embedded_frames: &embedded_frames,
                locale: self.locale,
            },
        ) {
            Ok((layout, hit_map, presented)) => {
                self.chrome_layout = layout;
                let menu_moved = self.settings_menu_open
                    && self.settings_menu_window.is_none()
                    && self.chrome_hits.gear != hit_map.gear;
                self.chrome_hits = hit_map;
                self.chrome_redraw.complete(presented, Instant::now());
                if menu_moved {
                    self.request_chrome_redraw();
                }
                self.sync_settings_menu_window();
            }
            Err(error) => eprintln!("failed to render chrome: {error}"),
        }
    }

    fn request_chrome_redraw(&self) {
        if let Some(chrome) = &self.chrome_window {
            self.chrome_redraw.request(chrome);
        }
    }

    fn initialize_settings_menu(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<(), Box<dyn Error>> {
        let Some(chrome) = &self.chrome_window else {
            return Ok(());
        };
        let (width, height) = settings_menu_logical_size();
        let attributes = Window::default_attributes()
            .with_title("vivida settings menu")
            .with_inner_size(LogicalSize::new(width, height))
            .with_resizable(false)
            .with_visible(false);
        let Some(attributes) = popup_window_attributes(chrome, attributes, PopupFocus::None)?
        else {
            let size = LogicalSize::new(width, height).to_physical(chrome.scale_factor());
            self.settings_menu_renderer = Some(SettingsMenuRenderer::new_embedded(
                size,
                &self.config,
                chrome.scale_factor(),
            )?);
            self.settings_menu_embedded_size = Some(size);
            return Ok(());
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        let renderer =
            SettingsMenuRenderer::new(Arc::clone(&window), &self.config, window.scale_factor())?;
        self.settings_menu_id = Some(window.id());
        self.settings_menu_window = Some(window);
        self.settings_menu_renderer = Some(renderer);
        Ok(())
    }

    fn initialize_shortcuts_window(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<(), Box<dyn Error>> {
        let Some(chrome) = &self.chrome_window else {
            return Ok(());
        };
        let (width, height) = shortcuts_logical_size();
        let attributes = Window::default_attributes()
            .with_title("vivida shortcuts")
            .with_inner_size(LogicalSize::new(width, height))
            .with_resizable(false)
            .with_visible(false);
        let Some(attributes) = popup_window_attributes(chrome, attributes, PopupFocus::Keyboard)?
        else {
            let size = LogicalSize::new(width, height).to_physical(chrome.scale_factor());
            self.shortcuts_renderer = Some(ShortcutsRenderer::new_embedded(
                size,
                &self.config,
                chrome.scale_factor(),
            )?);
            self.shortcuts_embedded_size = Some(size);
            return Ok(());
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        let renderer =
            ShortcutsRenderer::new(Arc::clone(&window), &self.config, window.scale_factor())?;
        self.shortcuts_id = Some(window.id());
        self.shortcuts_window = Some(window);
        self.shortcuts_renderer = Some(renderer);
        Ok(())
    }

    fn open_info_panel(&mut self, about: bool) {
        self.set_shortcuts_open(false);
        self.about_open = about;
        let (width, height) = if about {
            chrome::about_logical_size()
        } else {
            shortcuts_logical_size()
        };
        let scale = self
            .shortcuts_window
            .as_ref()
            .or(self.chrome_window.as_ref())
            .map_or(1.0, |window| window.scale_factor());
        let size = LogicalSize::new(width, height).to_physical(scale);
        if let Some(window) = &self.shortcuts_window {
            window.set_title(if about {
                Label::AboutVivida.t(self.locale)
            } else {
                Label::ShortcutsWindowTitle.t(self.locale)
            });
            let _ = window.request_inner_size(size);
        } else {
            self.shortcuts_embedded_size = Some(size);
        }
        if let Some(renderer) = &mut self.shortcuts_renderer {
            renderer.resize(size, scale, &self.config);
        }
        self.set_shortcuts_open(true);
    }

    fn click_about_link(&self, cursor: PhysicalPosition<f64>) -> bool {
        if self.about_open
            && self.shortcuts_panel().is_some_and(|(panel, scale)| {
                about_link_rect(panel, scale).contains(cursor.x, cursor.y)
            })
        {
            platform::open_url("https://vivido.dev");
            return true;
        }
        false
    }

    fn set_shortcuts_open(&mut self, open: bool) {
        if self.shortcuts_open == open {
            if open {
                // Picking Shortcuts again raises and re-focuses the panel rather than doing
                // nothing, which would look like the menu had failed.
                self.sync_shortcuts_window();
            }
            return;
        }
        self.shortcuts_open = open;
        // Closing after a focus transfer must not pull focus back from another pane or app.
        let restore_focus = !open
            && self
                .shortcuts_window
                .as_ref()
                .is_none_or(|window| window.has_focus());
        self.shortcuts_scroll = 0.0;
        self.shortcuts_cursor = None;
        self.shortcuts_hover_close = false;
        self.sync_shortcuts_window();
        if restore_focus {
            self.focus_active_pane();
        }
        self.request_chrome_redraw();
    }

    fn sync_shortcuts_window(&self) {
        let (Some(chrome), Some(window)) = (&self.chrome_window, &self.shortcuts_window) else {
            return;
        };
        if self.shortcuts_open {
            // Show before positioning, as the rename editor does: `position_popup` hands over the
            // keyboard, which a window that is not on screen yet cannot accept.
            set_popup_visible(window, true);
            position_popup(
                chrome,
                window,
                centered_popup_origin(chrome.inner_size(), window.inner_size()),
                PopupFocus::Keyboard,
            );
            window.request_redraw();
        } else {
            set_popup_visible(window, false);
        }
    }

    fn render_shortcuts(&mut self) {
        // Winit can deliver a redraw queued before the popup was hidden (including at
        // creation). A hidden surface cannot present; retrying it would keep the loop awake.
        if !self.shortcuts_open {
            return;
        }
        let state = ShortcutsRenderState {
            locale: self.locale,
            scroll: self.shortcuts_scroll,
            hovered_close: self.shortcuts_hover_close,
            about: self.about_open,
        };
        let (Some(window), Some(renderer)) = (&self.shortcuts_window, &mut self.shortcuts_renderer)
        else {
            return;
        };
        match renderer.render(window.inner_size(), state) {
            Ok(presented) => self.shortcuts_redraw.complete(presented, Instant::now()),
            Err(error) => eprintln!("failed to render shortcuts: {error}"),
        }
    }

    /// Height of the shortcuts list actually on screen, which the scroll offset is clamped to.
    fn shortcuts_viewport(&self) -> (f64, f64) {
        let (size, scale) = match &self.shortcuts_window {
            Some(window) => (window.inner_size(), window.scale_factor()),
            None => {
                let scale = self
                    .chrome_window
                    .as_ref()
                    .map_or(1.0, |window| window.scale_factor());
                match self.shortcuts_embedded_size {
                    Some(size) => (size, scale),
                    None => return (0.0, 0.0),
                }
            }
        };
        let header = shortcuts_header_height(scale);
        let viewport = f64::from(size.height) - header;
        (shortcuts_content_height(scale), viewport.max(0.0))
    }

    /// Whether an in-chrome shortcuts panel is open under the pointer.
    fn shortcuts_over_chrome(&self) -> bool {
        self.shortcuts_open
            && self.shortcuts_window.is_none()
            && self
                .cursor_position
                .is_some_and(|cursor| self.chrome_hits.shortcuts.contains(cursor.x, cursor.y))
    }

    /// Panel rect the shortcuts pointer is hit-tested against, in that surface's own coordinates.
    fn shortcuts_panel(&self) -> Option<(PhysicalRect, f64)> {
        match &self.shortcuts_window {
            Some(window) => {
                let size = window.inner_size();
                Some((
                    PhysicalRect {
                        x: 0,
                        y: 0,
                        width: size.width,
                        height: size.height,
                    },
                    window.scale_factor(),
                ))
            }
            // The in-chrome fallback is hit-tested against the chrome's own map instead.
            None => (self.chrome_hits.shortcuts.height > 0).then(|| {
                (
                    self.chrome_hits.shortcuts,
                    self.chrome_window
                        .as_ref()
                        .map_or(1.0, |window| window.scale_factor()),
                )
            }),
        }
    }

    fn hover_shortcuts_close(&mut self) {
        let hovered = match (self.shortcuts_cursor, self.shortcuts_panel()) {
            (Some(cursor), Some((panel, scale))) => {
                shortcuts_close_rect(panel, scale).contains(cursor.x, cursor.y)
            }
            _ => false,
        };
        if self.shortcuts_hover_close == hovered {
            return;
        }
        self.shortcuts_hover_close = hovered;
        match &self.shortcuts_window {
            Some(window) => window.request_redraw(),
            None => self.request_chrome_redraw(),
        }
    }

    /// One wheel notch or arrow press moves the list by a row.
    fn shortcuts_scroll_step(&self) -> f64 {
        let scale = self
            .shortcuts_window
            .as_ref()
            .or(self.chrome_window.as_ref())
            .map_or(1.0, |window| window.scale_factor());
        shortcuts_row_height(scale)
    }

    /// Drive an open shortcuts panel from the keyboard, reporting whether the key was consumed.
    ///
    /// An in-chrome panel shares the chrome's keyboard with the terminal panes underneath it, so
    /// anything the panel does not use has to keep travelling to the focused pane.
    fn handle_shortcuts_key(&mut self, key: PhysicalKey) -> bool {
        if !self.shortcuts_open {
            return false;
        }
        let (content, viewport) = self.shortcuts_viewport();
        let step = self.shortcuts_scroll_step();
        match key {
            PhysicalKey::Code(KeyCode::Escape) => self.set_shortcuts_open(false),
            PhysicalKey::Code(KeyCode::ArrowDown) => self.scroll_shortcuts(step),
            PhysicalKey::Code(KeyCode::ArrowUp) => self.scroll_shortcuts(-step),
            PhysicalKey::Code(KeyCode::PageDown) => self.scroll_shortcuts(viewport),
            PhysicalKey::Code(KeyCode::PageUp) => self.scroll_shortcuts(-viewport),
            PhysicalKey::Code(KeyCode::Home) => self.scroll_shortcuts(-content),
            PhysicalKey::Code(KeyCode::End) => self.scroll_shortcuts(content),
            _ => return false,
        }
        true
    }

    fn scroll_shortcuts(&mut self, delta: f64) {
        if self.about_open {
            return;
        }
        let (content, viewport) = self.shortcuts_viewport();
        let scroll = clamp_scroll(self.shortcuts_scroll + delta, content, viewport);
        if (scroll - self.shortcuts_scroll).abs() < f64::EPSILON {
            return;
        }
        self.shortcuts_scroll = scroll;
        match &self.shortcuts_window {
            Some(window) => window.request_redraw(),
            None => self.request_chrome_redraw(),
        }
    }

    fn initialize_rename_editor(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<(), Box<dyn Error>> {
        let Some(chrome) = &self.chrome_window else {
            return Ok(());
        };
        let (width, height) = rename_editor_logical_size();
        let attributes = Window::default_attributes()
            .with_title("vivida rename")
            .with_inner_size(LogicalSize::new(width, height))
            .with_resizable(false)
            .with_visible(false);
        let Some(attributes) = popup_window_attributes(chrome, attributes, PopupFocus::Keyboard)?
        else {
            return Ok(());
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        let renderer =
            RenameEditorRenderer::new(Arc::clone(&window), &self.config, window.scale_factor())?;
        self.rename_editor_id = Some(window.id());
        self.rename_editor_window = Some(window);
        self.rename_editor_renderer = Some(renderer);
        Ok(())
    }

    fn set_settings_menu_open(&mut self, open: bool) {
        if self.settings_menu_open == open {
            return;
        }
        self.settings_menu_open = open;
        if !open {
            self.settings_menu_hover = None;
        }
        self.sync_settings_menu_window();
        self.request_chrome_redraw();
    }

    fn name_target_at(&self, position: PhysicalPosition<f64>) -> Option<NameTarget> {
        if let Some(tab_id) = self
            .chrome_hits
            .tab_rows
            .iter()
            .find_map(|(id, rect)| rect.contains(position.x, position.y).then_some(*id))
            && let Some(workspace_id) = self.active_workspace
        {
            return Some(NameTarget::Tab {
                workspace_id,
                tab_id,
            });
        }
        self.chrome_hits
            .workspace_rows
            .iter()
            .find_map(|(id, rect)| {
                rect.contains(position.x, position.y)
                    .then_some(NameTarget::Workspace(*id))
            })
    }

    fn open_name_context_menu(&mut self, target: NameTarget, anchor: PhysicalPosition<f64>) {
        self.close_launch_menu();
        self.close_recovery_menu();
        self.set_settings_menu_open(false);
        self.name_editor = None;
        #[cfg(any(windows, target_os = "macos"))]
        {
            // The compact sidebar is narrower than a menu. Native tracking keeps the actions
            // above terminal children even when the menu extends into the pane area.
            let labels = name_context_labels(target, self.locale);
            let result = self
                .chrome_window
                .as_ref()
                .map(|chrome| platform::show_context_menu(chrome, &labels, anchor.cast()));
            match result {
                Some(Ok(Some(index))) => self.activate_name_action(target, index),
                Some(Err(error)) => eprintln!("failed to show name menu: {error}"),
                _ => self.focus_active_pane(),
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            // Keep the two tab actions side by side inside the tab strip.
            let anchor = name_context_anchor(target, anchor);
            self.name_context_menu = Some(NameContextMenu { target, anchor });
            self.request_chrome_redraw();
        }
    }

    fn activate_name_action(&mut self, target: NameTarget, index: usize) {
        self.name_context_menu = None;
        match (target, index) {
            (target, 0) => self.start_name_editor(target),
            (
                NameTarget::Tab {
                    workspace_id,
                    tab_id,
                },
                1,
            ) => {
                if let Err(error) = self.host_reset_tab_title(TabTarget {
                    workspace_id: Some(workspace_id.0),
                    workspace_name: None,
                    tab_id: Some(tab_id.0),
                    tab_name: None,
                    from_window_id: None,
                }) {
                    eprintln!("failed to reset tab title: {}", error.message);
                }
                self.request_chrome_redraw();
            }
            _ => self.request_chrome_redraw(),
        }
    }

    fn open_recovery_menu(&mut self, pane: WindowId) {
        self.close_launch_menu();
        self.close_recovery_menu();
        self.set_settings_menu_open(false);
        self.name_context_menu = None;
        self.name_editor = None;
        let anchor =
            self.chrome_window
                .as_ref()
                .map_or(PhysicalPosition::new(0.0, 0.0), |window| {
                    let size = window.inner_size();
                    PhysicalPosition::new(f64::from(size.width) / 2.0, f64::from(size.height) / 3.0)
                });
        self.recovery_menu = Some(RecoveryMenu { pane, anchor });
        self.set_native_pane_visibility(pane, false);
        self.request_chrome_redraw();
    }

    fn close_recovery_menu(&mut self) {
        if self.recovery_menu.take().is_some() {
            self.sync_visibility_and_geometry();
            self.focus_active_pane();
            self.request_chrome_redraw();
        }
    }

    fn open_launch_menu(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(any(windows, target_os = "macos"))]
        {
            self.close_recovery_menu();
            self.set_settings_menu_open(false);
            self.name_context_menu = None;
            self.close_name_editor();
            let entries = self.launch_entries.get_or_insert_with(launch_entries);
            if let Some(chrome) = &self.chrome_window {
                let anchor = PhysicalPosition::new(
                    self.chrome_hits.new_tab_menu.x,
                    self.chrome_hits.new_tab_menu.bottom(),
                );
                match platform::show_launch_menu(chrome, entries, anchor) {
                    Ok(Some(index)) => self.activate_launch_entry(event_loop, index),
                    Ok(None) => self.focus_active_pane(),
                    Err(error) => eprintln!("failed to show launch menu: {error}"),
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = event_loop;
            if self.launch_menu.is_some() {
                self.close_launch_menu();
                return;
            }
            self.close_recovery_menu();
            self.set_settings_menu_open(false);
            self.name_context_menu = None;
            self.name_editor = None;
            let entries = self.launch_entries.get_or_insert_with(launch_entries);
            if entries.is_empty() || self.chrome_hits.new_tab_menu.width == 0 {
                return;
            }
            let anchor = PhysicalPosition::new(
                f64::from(self.chrome_hits.new_tab_menu.x),
                f64::from(self.chrome_hits.new_tab_menu.bottom()),
            );
            self.launch_menu = Some(LaunchMenu {
                anchor,
                selected: None,
            });
            #[cfg(target_os = "linux")]
            self.clear_embedded_focus();
            if let Some(chrome) = &self.chrome_window {
                focus_chrome_input(chrome);
            }
            self.sync_visibility_and_geometry();
            self.request_chrome_redraw();
        }
    }

    fn close_launch_menu(&mut self) {
        if self.launch_menu.take().is_some() {
            self.sync_visibility_and_geometry();
            self.focus_active_pane();
            self.request_chrome_redraw();
        }
    }

    fn activate_launch_entry(&mut self, event_loop: &ActiveEventLoop, index: usize) {
        let action = self
            .launch_entries
            .as_ref()
            .and_then(|entries| entries.get(index))
            .map(|entry| entry.action.clone());
        self.close_launch_menu();
        if let Some(action) = action {
            self.activate_launch_action(event_loop, action);
        }
    }

    fn activate_launch_action(&mut self, event_loop: &ActiveEventLoop, action: LaunchAction) {
        match action {
            LaunchAction::NewTab(program) => {
                let mut options = WindowOptions::default();
                options.terminal_options = self.terminal_options.clone();
                options.terminal_options.working_directory = Some(self.active_pane_cwd());
                if let Some(program) = &program {
                    program.apply_to(&mut options.terminal_options);
                }
                self.create_tab_with_options(ShellLoop::Winit(event_loop), Some(options));
            }
            LaunchAction::NewWindow => self.spawn_new_instance(),
        }
    }

    fn spawn_new_instance(&self) {
        let result = std::env::current_exe().and_then(|executable| {
            std::process::Command::new(executable)
                .args(std::env::args_os().skip(1))
                .spawn()
                .map(|_| ())
        });
        if let Err(error) = result {
            eprintln!("failed to create Vivida window: {error}");
        }
    }

    fn recover_pane(&mut self, pane: WindowId, restart: bool) {
        let Some(ipc_window_id) = self
            .processor
            .window(pane)
            .map(|window| window.ipc_window_id())
        else {
            self.close_recovery_menu();
            return;
        };
        let result = if restart {
            self.processor.restart_terminal(ipc_window_id)
        } else {
            self.processor.reset_terminal(ipc_window_id).map(|_| ())
        };
        if let Err(error) = result {
            eprintln!("terminal recovery failed: {}", error.message);
        }
        self.close_recovery_menu();
    }

    fn start_name_editor(&mut self, target: NameTarget) {
        let current = match target {
            NameTarget::Workspace(workspace_id) => self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == workspace_id)
                .map(|workspace| workspace.label.clone()),
            NameTarget::Tab {
                workspace_id,
                tab_id,
            } => self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == workspace_id)
                .and_then(|workspace| workspace.tabs.iter().find(|tab| tab.id == tab_id))
                .map(|tab| tab.title.clone()),
        };
        let Some(current) = current else {
            self.name_context_menu = None;
            return;
        };
        self.name_context_menu = None;
        self.name_editor = Some(NameEditor::new(target, current));
        #[cfg(target_os = "linux")]
        self.clear_embedded_focus();
        if let (Some(chrome), Some(editor)) = (&self.chrome_window, &self.rename_editor_window) {
            editor.set_ime_allowed(true);
            set_popup_visible(editor, true);
            position_popup(
                chrome,
                editor,
                centered_popup_origin(chrome.inner_size(), editor.inner_size()),
                PopupFocus::Keyboard,
            );
            editor.request_redraw();
        } else if let Some(chrome) = &self.chrome_window {
            chrome.set_ime_allowed(true);
            focus_chrome_input(chrome);
        }
        self.request_chrome_redraw();
    }

    fn close_name_editor(&mut self) {
        if self.name_editor.take().is_none() {
            return;
        }
        if let Some(editor) = &self.rename_editor_window {
            editor.set_ime_allowed(false);
            set_popup_visible(editor, false);
        }
        if let Some(chrome) = &self.chrome_window {
            chrome.set_ime_allowed(false);
        }
        self.focus_active_pane();
        self.request_chrome_redraw();
    }

    fn commit_name_editor(&mut self) {
        let Some(editor) = &self.name_editor else {
            return;
        };
        let target = editor.target;
        let name = editor.text.clone();
        let result = match target {
            NameTarget::Workspace(workspace_id) => self
                .host_rename_workspace(RenameWorkspaceOptions {
                    target: WorkspaceTarget {
                        workspace_id: Some(workspace_id.0),
                        workspace_name: None,
                        from_window_id: None,
                    },
                    name,
                })
                .map(|_| ()),
            NameTarget::Tab {
                workspace_id,
                tab_id,
            } => self
                .host_rename_tab(RenameTabOptions {
                    target: TabTarget {
                        workspace_id: Some(workspace_id.0),
                        workspace_name: None,
                        tab_id: Some(tab_id.0),
                        tab_name: None,
                        from_window_id: None,
                    },
                    name,
                })
                .map(|_| ()),
        };
        match result {
            Ok(()) => self.close_name_editor(),
            Err(error) => {
                if let Some(editor) = &mut self.name_editor {
                    editor.error = Some(error.message);
                }
                self.request_rename_editor_redraw();
                self.request_chrome_redraw();
            }
        }
    }

    fn handle_name_editor_key(&mut self, event: &winit::event::KeyEvent) -> bool {
        if self.name_editor.is_none() || event.state != ElementState::Pressed {
            return false;
        }
        match &event.logical_key {
            Key::Named(NamedKey::Enter) => self.commit_name_editor(),
            Key::Named(NamedKey::Escape) => self.close_name_editor(),
            Key::Named(NamedKey::Backspace) => {
                if let Some(editor) = &mut self.name_editor {
                    editor.backspace();
                }
            }
            Key::Named(NamedKey::Delete) => {
                if let Some(editor) = &mut self.name_editor {
                    editor.delete();
                }
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if let Some(editor) = &mut self.name_editor {
                    editor.move_left();
                }
            }
            Key::Named(NamedKey::ArrowRight) => {
                if let Some(editor) = &mut self.name_editor {
                    editor.move_right();
                }
            }
            Key::Named(NamedKey::Home) => {
                let editor = self.name_editor.as_mut().unwrap();
                editor.select_all = false;
                editor.cursor = 0;
            }
            Key::Named(NamedKey::End) => {
                let editor = self.name_editor.as_mut().unwrap();
                editor.select_all = false;
                editor.cursor = editor.text.len();
            }
            Key::Named(NamedKey::Space) => {
                if let Some(editor) = &mut self.name_editor {
                    editor.insert(" ");
                }
            }
            Key::Character(text)
                if shell_modifier_pressed(self.modifiers) && text.eq_ignore_ascii_case("a") =>
            {
                if let Some(editor) = &mut self.name_editor {
                    editor.select_all = true;
                }
            }
            Key::Character(text) if !shell_modifier_pressed(self.modifiers) => {
                if let Some(editor) = &mut self.name_editor {
                    editor.insert(text);
                }
            }
            _ => return true,
        }
        self.request_chrome_redraw();
        self.request_rename_editor_redraw();
        true
    }

    fn handle_name_editor_ime(&mut self, ime: Ime) -> bool {
        let Some(editor) = &mut self.name_editor else {
            return false;
        };
        match ime {
            Ime::Preedit(text, _) => editor.preedit = text,
            Ime::Commit(text) => {
                editor.preedit.clear();
                editor.insert(&text);
            }
            Ime::Enabled | Ime::Disabled => editor.preedit.clear(),
        }
        self.request_chrome_redraw();
        self.request_rename_editor_redraw();
        true
    }

    fn request_rename_editor_redraw(&self) {
        if let Some(window) = &self.rename_editor_window {
            window.request_redraw();
        }
    }

    fn render_rename_editor(&mut self) {
        let (Some(window), Some(renderer), Some(editor)) = (
            &self.rename_editor_window,
            &mut self.rename_editor_renderer,
            &self.name_editor,
        ) else {
            return;
        };
        let display_value = editor.display_value();
        let state = RenameEditorRenderState {
            label: match editor.target {
                NameTarget::Workspace(_) => Label::RenameSpace.t(self.locale),
                NameTarget::Tab { .. } => Label::RenameTab.t(self.locale),
            },
            display_value: &display_value,
            error: editor.error.as_deref(),
        };
        match renderer.render(window.inner_size(), state) {
            Ok(presented) => self
                .rename_editor_redraw
                .complete(presented, Instant::now()),
            Err(error) => eprintln!("failed to render rename editor: {error}"),
        }
    }

    fn sync_settings_menu_window(&self) {
        let (Some(chrome), Some(menu)) = (&self.chrome_window, &self.settings_menu_window) else {
            return;
        };
        if self.settings_menu_open {
            let menu_width = menu.inner_size().width;
            let x = self
                .chrome_hits
                .gear
                .right()
                .saturating_sub(i32::try_from(menu_width).unwrap_or(i32::MAX))
                .max(0);
            position_popup(
                chrome,
                menu,
                PhysicalPosition::new(x, self.chrome_hits.gear.bottom()),
                PopupFocus::None,
            );
            set_popup_visible(menu, true);
            menu.request_redraw();
        } else {
            set_popup_visible(menu, false);
        }
    }

    fn hover_settings_menu(&mut self, position: Option<PhysicalPosition<f64>>) {
        let Some(window) = &self.settings_menu_window else {
            return;
        };
        let hovered = position.and_then(|position| {
            settings_menu_item_at(window.inner_size(), window.scale_factor(), position)
        });
        if self.settings_menu_hover != hovered {
            self.settings_menu_hover = hovered;
            window.request_redraw();
        }
    }

    fn activate_settings_item(&mut self, event_loop: &ActiveEventLoop, item: SettingsMenuItem) {
        match item {
            SettingsMenuItem::Settings => self.open_config_in_editor(event_loop),
            SettingsMenuItem::Shortcuts => self.open_info_panel(false),
            SettingsMenuItem::CheckForUpdates => request_update_check(&self.event_sink),
            SettingsMenuItem::Documentation => platform::open_url(DOCUMENTATION_URL),
            #[cfg(any(windows, target_os = "linux"))]
            SettingsMenuItem::About => self.open_info_panel(true),
        }
    }

    /// Open the Vivido configuration in the user's editor, in a tab of this window.
    fn open_config_in_editor(&mut self, event_loop: &ActiveEventLoop) {
        let path = self
            .config
            .config_paths
            .first()
            .cloned()
            .or_else(vivido::config::installed_config)
            .or_else(default_config_path);
        let Some(path) = path else {
            eprintln!("cannot locate a vivido.toml to edit");
            return;
        };
        if let Err(error) = ensure_config_file(&path) {
            eprintln!("failed to create {}: {error}", path.display());
            return;
        }
        let mut options = WindowOptions::default();
        options.terminal_options = self.terminal_options.clone();
        options.terminal_options.working_directory = path.parent().map(Path::to_owned);
        options
            .terminal_options
            .set_command(&editor_program(configured_editor().as_deref(), &path));
        self.create_tab_with_options(ShellLoop::Winit(event_loop), Some(options));
    }

    fn render_settings_menu(&mut self) {
        // Ignore startup and stale redraws while closed. Opening the menu requests a frame.
        if !self.settings_menu_open {
            return;
        }
        let hovered = self.settings_menu_hover;
        let (Some(window), Some(renderer)) =
            (&self.settings_menu_window, &mut self.settings_menu_renderer)
        else {
            return;
        };
        match renderer.render(window.inner_size(), hovered, self.locale) {
            Ok(presented) => self
                .settings_menu_redraw
                .complete(presented, Instant::now()),
            Err(error) => eprintln!("failed to render settings menu: {error}"),
        }
    }

    fn drain_host_requests(&mut self, handle: ShellLoop<'_>) {
        for request in self.processor.take_host_requests() {
            let result = match request.method.as_str() {
                "create_window" => serde_json::from_value::<WindowOptions>(request.params.clone())
                    .map_err(|error| {
                        vivido::host::IpcError::new("invalid_params", error.to_string())
                    })
                    .and_then(|options| {
                        self.host_create_tab(
                            handle,
                            CreateTabOptions {
                                workspace_id: self.active_workspace.map(|id| id.0),
                                workspace_name: None,
                                from_window_id: None,
                                name: None,
                                options,
                            },
                        )
                    }),
                "vivida_layout" => serde_json::from_value::<LayoutOptions>(request.params.clone())
                    .map_err(|error| {
                        vivido::host::IpcError::new("invalid_params", error.to_string())
                    })
                    .map(|params| self.layout_json(params.window_id)),
                "vivida_resolve_pane" => {
                    serde_json::from_value::<ResolvePaneOptions>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|params| self.host_resolve_pane(params))
                }
                "vivida_activate_pane" => {
                    serde_json::from_value::<WindowTarget>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|target| {
                            let window_id =
                                self.platform_window_id(target.window_id).ok_or_else(|| {
                                    vivido::host::IpcError::new(
                                        "window_not_found",
                                        "target pane not found",
                                    )
                                })?;
                            if !self.select_pane(window_id) {
                                return Err(vivido::host::IpcError::new(
                                    "window_not_found",
                                    "target pane not found",
                                ));
                            }
                            Ok(serde_json::json!({
                                "window_id": target.window_id,
                                "selected_in_host": true,
                                "visible": true,
                                "os_focus_requested": false,
                            }))
                        })
                }
                "vivida_create_workspace" => {
                    serde_json::from_value::<CreateWorkspaceOptions>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|options| self.host_create_workspace(handle, options))
                }
                "vivida_create_tab" => {
                    serde_json::from_value::<CreateTabOptions>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|params| self.host_create_tab(handle, params))
                }
                "vivida_split_pane" => {
                    serde_json::from_value::<SplitPaneOptions>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|params| self.host_split_pane(handle, params))
                }
                "vivida_close_pane" => {
                    serde_json::from_value::<WindowTarget>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|target| self.host_close_pane(target.window_id))
                }
                "vivida_close_tab" => serde_json::from_value::<TabTarget>(request.params.clone())
                    .map_err(|error| {
                        vivido::host::IpcError::new("invalid_params", error.to_string())
                    })
                    .and_then(|target| self.host_close_tab(handle, target)),
                "vivida_close_workspace" => serde_json::from_value::<WorkspaceTarget>(
                    request.params.clone(),
                )
                .map_err(|error| vivido::host::IpcError::new("invalid_params", error.to_string()))
                .and_then(|target| {
                    let caller = self.caller_key(target.from_window_id)?;
                    let workspace_id = self.resolve_workspace_id(
                        target.workspace_id,
                        target.workspace_name.as_deref(),
                        None,
                        caller,
                    )?;
                    self.close_workspace(handle, workspace_id);
                    Ok(serde_json::json!({"accepted": true, "workspace_id": workspace_id.0}))
                }),
                "vivida_rename_workspace" => {
                    serde_json::from_value::<RenameWorkspaceOptions>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|params| self.host_rename_workspace(params))
                }
                "vivida_rename_tab" => {
                    serde_json::from_value::<RenameTabOptions>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|params| self.host_rename_tab(params))
                }
                "vivida_reset_tab_title" => {
                    serde_json::from_value::<TabTarget>(request.params.clone())
                        .map_err(|error| {
                            vivido::host::IpcError::new("invalid_params", error.to_string())
                        })
                        .and_then(|target| self.host_reset_tab_title(target))
                }
                unknown => Err(vivido::host::IpcError::new(
                    "unsupported",
                    format!("Vivida does not answer {unknown}"),
                )),
            };
            match result {
                Ok(result) => request.connection.reply(request.id, result),
                Err(error) => request.connection.error(request.id, error),
            }
        }
    }

    fn drain_shell_actions(&mut self, handle: ShellLoop<'_>) {
        for request in self.processor.take_shell_actions() {
            match request.action {
                ShellAction::CreateTab(options) => {
                    if let Some(key) = self.pane_index.get(&request.source).copied() {
                        let _ = self.host_create_tab(
                            handle,
                            CreateTabOptions {
                                workspace_id: Some(key.workspace_id.0),
                                workspace_name: None,
                                from_window_id: None,
                                name: None,
                                options: *options,
                            },
                        );
                    }
                }
                action @ (ShellAction::SelectNextTab | ShellAction::SelectPreviousTab) => {
                    if self.activate_pane(request.source) {
                        let direction = if matches!(action, ShellAction::SelectNextTab) {
                            1
                        } else {
                            -1
                        };
                        self.cycle_tab(handle, direction);
                    }
                }
                ShellAction::SelectTab(index) => {
                    if self.activate_pane(request.source)
                        && let Some(tab_id) = self
                            .active_workspace()
                            .and_then(|workspace| workspace.tabs.get(index))
                            .map(|tab| tab.id)
                    {
                        self.switch_tab(handle, tab_id);
                    }
                }
                ShellAction::SelectLastTab => {
                    if self.activate_pane(request.source)
                        && let Some(tab_id) = self
                            .active_workspace()
                            .and_then(|workspace| workspace.tabs.last())
                            .map(|tab| tab.id)
                    {
                        self.switch_tab(handle, tab_id);
                    }
                }
                ShellAction::Minimize => {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_minimized(true);
                    }
                }
                ShellAction::ToggleMaximized => {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_maximized(!chrome.is_maximized());
                    }
                }
                ShellAction::ToggleFullscreen => {
                    if let Some(chrome) = &self.chrome_window {
                        let fullscreen = chrome
                            .fullscreen()
                            .is_none()
                            .then_some(Fullscreen::Borderless(None));
                        chrome.set_fullscreen(fullscreen);
                    }
                }
                ShellAction::Hide => {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_visible(false);
                    }
                }
                ShellAction::Activate => {
                    self.activate_pane(request.source);
                }
                ShellAction::Resize { width, height } => {
                    self.activate_pane(request.source);
                    if let Some(rect) =
                        self.resize_active_pane_layout(handle, request.source, width, height)
                        && let Some(chrome) = &self.chrome_window
                    {
                        let current = chrome.inner_size();
                        let requested = winit::dpi::PhysicalSize::new(
                            current
                                .width
                                .saturating_add(width)
                                .saturating_sub(rect.width),
                            current
                                .height
                                .saturating_add(height)
                                .saturating_sub(rect.height),
                        );
                        let _ = chrome.request_inner_size(requested);
                    }
                }
                ShellAction::SetPosition { x, y } => {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
                    }
                }
                ShellAction::SetVisible(visible) => {
                    if visible {
                        self.activate_pane(request.source);
                    } else if let Some(alternative) = self.alternative_tab_pane(request.source) {
                        self.activate_pane(alternative);
                    }
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_visible(
                            visible || self.alternative_tab_pane(request.source).is_some(),
                        );
                    }
                }
                ShellAction::SetLevel(level) => {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_window_level(level);
                    }
                }
            }
        }
    }

    fn handle_chrome_click(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let Some(cursor) = self.cursor_position else {
            return false;
        };
        if self.shortcuts_open && self.shortcuts_window.is_none() {
            if self.shortcuts_hover_close {
                self.set_shortcuts_open(false);
                return true;
            }
            if self.click_about_link(cursor) {
                return true;
            }
            if self.chrome_hits.shortcuts.contains(cursor.x, cursor.y) {
                return true;
            }
        }
        if self.name_editor.is_some() {
            if !self.chrome_hits.rename_editor.contains(cursor.x, cursor.y) {
                self.close_name_editor();
            }
            return true;
        }
        if self.launch_menu.is_some() {
            let item = self
                .chrome_hits
                .context_items
                .iter()
                .position(|rect| rect.contains(cursor.x, cursor.y));
            if let Some(index) = item {
                self.activate_launch_entry(event_loop, index);
            } else {
                self.close_launch_menu();
            }
            return true;
        }
        if let Some(menu) = self.recovery_menu {
            let item = self
                .chrome_hits
                .context_items
                .iter()
                .position(|rect| rect.contains(cursor.x, cursor.y));
            match item {
                Some(0) => self.recover_pane(menu.pane, false),
                Some(1) => self.recover_pane(menu.pane, true),
                _ => self.close_recovery_menu(),
            }
            return true;
        }
        if let Some(menu) = self.name_context_menu {
            let item = self
                .chrome_hits
                .context_items
                .iter()
                .position(|rect| rect.contains(cursor.x, cursor.y));
            if let Some(index) = item {
                self.activate_name_action(menu.target, index);
            } else {
                self.name_context_menu = None;
                self.request_chrome_redraw();
            }
            return true;
        }
        if self.settings_menu_open {
            match settings_menu_click(&self.chrome_hits, cursor) {
                SettingsMenuClick::Item(index) => {
                    self.set_settings_menu_open(false);
                    if let Some(item) = SettingsMenuItem::from_index(index) {
                        self.activate_settings_item(event_loop, item);
                    }
                    return true;
                }
                SettingsMenuClick::Outside => {
                    self.set_settings_menu_open(false);
                    return true;
                }
                SettingsMenuClick::MenuBackground => return true,
                SettingsMenuClick::Gear => (),
            }
        }
        if self.chrome_hits.toggle.contains(cursor.x, cursor.y) {
            self.set_sidebar_mode(self.sidebar_mode.next());
            return true;
        }
        if self
            .chrome_hits
            .split_horizontal
            .contains(cursor.x, cursor.y)
        {
            self.split_active_pane(ShellLoop::Winit(event_loop), Axis::Horizontal);
            return true;
        }
        if self.chrome_hits.split_vertical.contains(cursor.x, cursor.y) {
            self.split_active_pane(ShellLoop::Winit(event_loop), Axis::Vertical);
            return true;
        }
        if self.chrome_hits.gear.contains(cursor.x, cursor.y) {
            let now = Instant::now();
            let toggle = gear_toggle_allowed(self.last_gear_click, now);
            self.last_gear_click = Some(now);
            if toggle {
                self.set_settings_menu_open(!self.settings_menu_open);
            }
            return true;
        }
        if let Some(action) = window_frame_action(&self.chrome_hits, cursor) {
            match action {
                WindowFrameAction::Minimize => {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_minimized(true);
                    }
                }
                WindowFrameAction::ToggleMaximize => {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_maximized(!chrome.is_maximized());
                    }
                }
                WindowFrameAction::Close => self.quit(event_loop),
            }
            return true;
        }
        if self.chrome_hits.new_tab_menu.contains(cursor.x, cursor.y) {
            self.open_launch_menu(event_loop);
            return true;
        }
        if self.chrome_hits.new_tab.contains(cursor.x, cursor.y) {
            self.create_tab(ShellLoop::Winit(event_loop));
            return true;
        }
        if let Some(tab_id) = self
            .chrome_hits
            .tab_rows
            .iter()
            .find_map(|(id, rect)| rect.contains(cursor.x, cursor.y).then_some(*id))
        {
            self.switch_tab(ShellLoop::Winit(event_loop), tab_id);
            return true;
        }
        if let Some(workspace_id) = self
            .chrome_hits
            .close_buttons
            .iter()
            .find_map(|(id, rect)| rect.contains(cursor.x, cursor.y).then_some(*id))
        {
            self.request_close_workspace(ShellLoop::Winit(event_loop), workspace_id);
            return true;
        }
        if self.chrome_hits.new_workspace.contains(cursor.x, cursor.y) {
            let cwd = self.active_pane_cwd();
            if let Err(error) = self.create_workspace(ShellLoop::Winit(event_loop), cwd) {
                eprintln!("failed to create workspace: {error}");
            }
            return true;
        }
        if let Some(workspace_id) = self
            .chrome_hits
            .workspace_rows
            .iter()
            .find_map(|(id, rect)| rect.contains(cursor.x, cursor.y).then_some(*id))
        {
            self.switch_workspace(workspace_id);
            return true;
        }
        false
    }

    fn begin_chrome_resize(&self) -> bool {
        // macOS leaves edge presses to the native frame's live resize; the shell only mirrors
        // its cursor.
        if cfg!(target_os = "macos") {
            return false;
        }
        let (Some(chrome), Some(cursor)) = (&self.chrome_window, self.cursor_position) else {
            return false;
        };
        if let Some(direction) = chrome_resize_direction(chrome, cursor) {
            let _ = chrome.drag_resize_window(direction);
            return true;
        }
        false
    }

    fn begin_chrome_drag(&mut self) {
        let (Some(chrome), Some(cursor)) = (&self.chrome_window, self.cursor_position) else {
            return;
        };
        if self.chrome_layout.tab_bar.contains(cursor.x, cursor.y) {
            let now = Instant::now();
            let is_double_click = self.last_title_click.is_some_and(|(at, position)| {
                now.duration_since(at) <= Duration::from_millis(500)
                    && (position.x - cursor.x).abs() <= 4.0
                    && (position.y - cursor.y).abs() <= 4.0
            });
            if is_double_click {
                self.last_title_click = None;
                chrome.set_maximized(!chrome.is_maximized());
                return;
            }
            self.last_title_click = Some((now, cursor));
            let _ = chrome.drag_window();
        }
    }

    fn update_chrome_cursor(&self, position: PhysicalPosition<f64>) {
        let Some(chrome) = &self.chrome_window else {
            return;
        };
        let icon = self
            .sidebar_cursor(position)
            .or_else(|| self.split_cursor(position))
            .or_else(|| chrome_resize_direction(chrome, position).map(resize_cursor))
            .unwrap_or(CursorIcon::Default);
        platform::set_chrome_cursor(chrome, icon);
    }

    fn update_hovered_workspace(&mut self, position: PhysicalPosition<f64>) {
        let hovered = self
            .chrome_hits
            .workspace_rows
            .iter()
            .find_map(|(id, rect)| rect.contains(position.x, position.y).then_some(*id));
        if hovered != self.hovered_workspace {
            self.hovered_workspace = hovered;
            self.request_chrome_redraw();
        }
    }

    fn active_panes_have_native_parent(&self) -> bool {
        let Some(workspace) = self.active_workspace() else {
            return false;
        };
        let Some(tab) = workspace.active_tab() else {
            return false;
        };
        tab.panes
            .values()
            .copied()
            .all(|window_id| self.native_parent_is_chrome(window_id))
    }

    fn native_parent_is_chrome(&self, pane_id: WindowId) -> bool {
        self.chrome_window.as_ref().is_some_and(|chrome| {
            NativePaneHost::new(Arc::clone(chrome)).is_attached(&self.processor, pane_id)
        })
    }

    fn handle_chrome_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        if self.handle_launch_menu_key(event_loop, &event) {
            return;
        }
        if self.name_editor.is_none() && self.handle_shell_shortcut(event_loop, &event) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => self.quit(event_loop),
            // AppKit can relocate child windows independently during a display/Space change.
            // Reassert the shell's offsets even when the destination has the same scale.
            #[cfg(target_os = "macos")]
            WindowEvent::Moved(_) => {
                self.sync_pane_geometry();
            }
            WindowEvent::Resized(size) => {
                if let Some(chrome) = &self.chrome_window {
                    finalize_chrome_window(chrome);
                }
                if let Some(renderer) = &mut self.chrome_renderer {
                    let scale = self
                        .chrome_window
                        .as_ref()
                        .map_or(1.0, |window| window.scale_factor());
                    renderer.resize(size, scale, &self.config);
                }
                self.sync_pane_geometry();
                self.request_chrome_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(chrome) = &self.chrome_window {
                    finalize_chrome_window(chrome);
                }
                if let (Some(renderer), Some(chrome)) =
                    (&mut self.chrome_renderer, &self.chrome_window)
                {
                    renderer.resize(chrome.inner_size(), scale_factor, &self.config);
                }
                self.sync_pane_geometry();
                self.request_chrome_redraw();
            }
            // Activating the top-level host gives its HWND keyboard focus. Restore focus to the
            // remembered terminal child so activation, task switching, and startup all type into
            // the pane rather than the chrome surface.
            WindowEvent::Focused(true)
                if self.name_editor.is_none()
                    && self.launch_menu.is_none()
                    && !self.shortcuts_open =>
            {
                self.focus_active_pane();
            }
            WindowEvent::Focused(false) => {
                #[cfg(target_os = "linux")]
                self.clear_embedded_focus();
                // A detached settings menu is its own window, so showing it can itself cost the
                // chrome its focus. Let that popup dismiss on its own focus loss instead; only an
                // in-chrome menu is bound to the chrome's focus.
                if self.settings_menu_window.is_none() {
                    self.set_settings_menu_open(false);
                }
                self.name_context_menu = None;
                if self.launch_menu.take().is_some() {
                    self.sync_visibility_and_geometry();
                    self.request_chrome_redraw();
                }
                if self.recovery_menu.take().is_some() {
                    self.sync_visibility_and_geometry();
                }
                if self.rename_editor_window.is_none() && self.name_editor.take().is_some() {
                    if let Some(chrome) = &self.chrome_window {
                        chrome.set_ime_allowed(false);
                    }
                    self.request_chrome_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.render_chrome(),
            WindowEvent::CursorMoved {
                device_id,
                position,
            } => {
                #[cfg(not(target_os = "linux"))]
                let _ = device_id;
                if self.chrome_hits.hovered_tab_action(self.cursor_position)
                    != self.chrome_hits.hovered_tab_action(Some(position))
                {
                    self.request_chrome_redraw();
                }
                self.cursor_position = Some(position);
                self.update_hovered_workspace(position);
                self.update_chrome_cursor(position);
                if self.shortcuts_open && self.shortcuts_window.is_none() {
                    self.shortcuts_cursor = Some(position);
                    self.hover_shortcuts_close();
                }
                if let Some(menu) = &mut self.launch_menu {
                    let selected = self
                        .chrome_hits
                        .context_items
                        .iter()
                        .position(|rect| rect.contains(position.x, position.y));
                    if menu.selected != selected {
                        menu.selected = selected;
                        self.request_chrome_redraw();
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    let target = self
                        .embedded_pointer_capture
                        .or_else(|| self.embedded_pane_at(position));
                    if self.embedded_pointer_capture.is_none()
                        && target != self.embedded_hovered_pane
                    {
                        if let Some(previous) = self.embedded_hovered_pane {
                            self.route_embedded_event(
                                previous,
                                WindowEvent::CursorLeft { device_id },
                            );
                        }
                        if let Some(next) = target {
                            self.route_embedded_event(
                                next,
                                WindowEvent::CursorEntered { device_id },
                            );
                        }
                        self.embedded_hovered_pane = target;
                    }
                    if let Some(window_id) = target
                        && let Some(rect) = self.pane_rects.get(&window_id)
                    {
                        self.route_embedded_event(
                            window_id,
                            WindowEvent::CursorMoved {
                                device_id,
                                position: translated_pane_position(*rect, position),
                            },
                        );
                    }
                }
            }
            WindowEvent::CursorLeft { device_id } => {
                #[cfg(not(target_os = "linux"))]
                let _ = device_id;
                #[cfg(target_os = "linux")]
                if let Some(window_id) = self.embedded_hovered_pane.take() {
                    self.route_embedded_event(window_id, WindowEvent::CursorLeft { device_id });
                }
                platform::release_chrome_cursor();
                self.cursor_position = None;
                self.hovered_workspace = None;
                self.request_chrome_redraw();
            }
            WindowEvent::MouseInput {
                device_id,
                state,
                button,
            } => {
                #[cfg(not(target_os = "linux"))]
                let _ = device_id;
                if state == ElementState::Pressed && button == MouseButton::Right {
                    if let Some(position) = self.cursor_position
                        && let Some(target) = self.name_target_at(position)
                    {
                        self.open_name_context_menu(target, position);
                        return;
                    }
                    let closed_recovery = self.recovery_menu.is_some();
                    let closed_launch = self.launch_menu.is_some();
                    if closed_launch {
                        self.close_launch_menu();
                    }
                    if closed_recovery {
                        self.close_recovery_menu();
                    }
                    if self.name_context_menu.take().is_some()
                        || closed_launch
                        || closed_recovery
                        || self.name_editor.is_some()
                    {
                        self.close_name_editor();
                        self.request_chrome_redraw();
                        return;
                    }
                }
                // The frame controls extend to the window edge. Give resize drags the border
                // before any chrome control (including Close) can claim the same press.
                if state == ElementState::Pressed
                    && button == MouseButton::Left
                    && self.begin_chrome_resize()
                {
                    return;
                }
                #[cfg(target_os = "linux")]
                {
                    if state == ElementState::Pressed
                        && button == MouseButton::Left
                        && self.settings_menu_open
                        && self.handle_chrome_click(event_loop)
                    {
                        return;
                    }
                    let target = self.embedded_pointer_capture.or_else(|| {
                        self.cursor_position
                            .and_then(|position| self.embedded_pane_at(position))
                    });
                    if let Some(window_id) = target {
                        if state == ElementState::Pressed {
                            self.focus_clicked_pane(window_id);
                            if button == MouseButton::Left {
                                self.embedded_pointer_capture = Some(window_id);
                            }
                        }
                        self.route_embedded_event(
                            window_id,
                            WindowEvent::MouseInput {
                                device_id,
                                state,
                                button,
                            },
                        );
                        if state == ElementState::Released && button == MouseButton::Left {
                            self.embedded_pointer_capture = None;
                        }
                        return;
                    }
                }
                if state == ElementState::Pressed
                    && button == MouseButton::Left
                    && !self.handle_chrome_click(event_loop)
                {
                    self.begin_chrome_drag();
                }
            }
            WindowEvent::MouseWheel {
                device_id,
                delta,
                phase,
            } if self.shortcuts_over_chrome() => {
                let _ = (device_id, phase);
                let step = self.shortcuts_scroll_step();
                self.scroll_shortcuts(wheel_scroll_delta(delta, step));
            }
            WindowEvent::MouseWheel {
                device_id,
                delta,
                phase,
            } => {
                #[cfg(not(target_os = "linux"))]
                let _ = (device_id, delta, phase);
                #[cfg(target_os = "linux")]
                if let Some(window_id) =
                    self.embedded_pointer_capture.or(self.embedded_hovered_pane)
                {
                    self.route_embedded_event(
                        window_id,
                        WindowEvent::MouseWheel {
                            device_id,
                            delta,
                            phase,
                        },
                    );
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                #[cfg(target_os = "linux")]
                if let Some(window_id) = self.focused_pane_id() {
                    self.route_embedded_event(window_id, WindowEvent::ModifiersChanged(modifiers));
                }
            }
            WindowEvent::Ime(ime) => {
                if self.handle_name_editor_ime(ime.clone()) {
                    return;
                }
                #[cfg(not(target_os = "linux"))]
                let _ = ime;
                #[cfg(target_os = "linux")]
                if let Some(window_id) = self.focused_pane_id() {
                    self.route_embedded_event(window_id, WindowEvent::Ime(ime));
                }
            }
            WindowEvent::Touch(touch) => {
                #[cfg(not(target_os = "linux"))]
                let _ = touch;
                #[cfg(target_os = "linux")]
                {
                    let mut touch = touch;
                    let touch_id = touch.id;
                    let touch_phase = touch.phase;
                    let window_id = if touch.phase == TouchPhase::Started {
                        let window_id = self.embedded_pane_at(touch.location);
                        if let Some(window_id) = window_id {
                            self.embedded_touch_capture.insert(touch.id, window_id);
                            self.focus_clicked_pane(window_id);
                        }
                        window_id
                    } else {
                        self.embedded_touch_capture.get(&touch.id).copied()
                    };
                    if let Some(window_id) = window_id
                        && let Some(rect) = self.pane_rects.get(&window_id)
                    {
                        touch.location = translated_pane_position(*rect, touch.location);
                        self.route_embedded_event(window_id, WindowEvent::Touch(touch));
                    }
                    if matches!(touch_phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                        self.embedded_touch_capture.remove(&touch_id);
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } if self.handle_name_editor_key(&event) => {}
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.physical_key == PhysicalKey::Code(KeyCode::Escape)
                    && self.settings_menu_open =>
            {
                self.set_settings_menu_open(false);
            }
            // An in-chrome shortcuts panel has no window of its own to route keys and wheel
            // events to, so the chrome drives it while it is open.
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && self.shortcuts_window.is_none()
                    && self.handle_shortcuts_key(event.physical_key) => {}
            WindowEvent::KeyboardInput {
                device_id,
                event,
                is_synthetic,
            } => {
                #[cfg(not(target_os = "linux"))]
                let _ = (device_id, event, is_synthetic);
                #[cfg(target_os = "linux")]
                if let Some(window_id) = self.focused_pane_id() {
                    self.route_embedded_event(
                        window_id,
                        WindowEvent::KeyboardInput {
                            device_id,
                            event,
                            is_synthetic,
                        },
                    );
                }
            }
            _ => (),
        }
    }

    fn handle_shell_shortcut(&mut self, event_loop: &ActiveEventLoop, event: &WindowEvent) -> bool {
        let WindowEvent::KeyboardInput {
            event,
            is_synthetic,
            ..
        } = event
        else {
            return false;
        };
        if !shell_shortcut_press(event.state, *is_synthetic) {
            return false;
        }
        if event.physical_key == PhysicalKey::Code(KeyCode::F12)
            && self.modifiers.control_key()
            && self.modifiers.shift_key()
        {
            if let Some(pane) = self.focused_pane_id() {
                self.open_recovery_menu(pane);
            }
            return true;
        }
        if !shell_modifier_pressed(self.modifiers) {
            return false;
        }
        match event.physical_key {
            PhysicalKey::Code(KeyCode::KeyT) => {
                self.create_tab(ShellLoop::Winit(event_loop));
                true
            }
            PhysicalKey::Code(KeyCode::KeyD) => {
                let axis = if self.modifiers.shift_key() {
                    Axis::Vertical
                } else {
                    Axis::Horizontal
                };
                self.split_active_pane(ShellLoop::Winit(event_loop), axis);
                true
            }
            PhysicalKey::Code(KeyCode::KeyN) if self.modifiers.shift_key() => {
                let cwd = self.active_pane_cwd();
                if let Err(error) = self.create_workspace(ShellLoop::Winit(event_loop), cwd) {
                    eprintln!("failed to create workspace: {error}");
                }
                true
            }
            PhysicalKey::Code(KeyCode::KeyB) if self.modifiers.shift_key() => {
                self.set_sidebar_mode(self.sidebar_mode.next());
                true
            }
            PhysicalKey::Code(KeyCode::KeyW) if self.modifiers.shift_key() => {
                if let Some(workspace_id) = self.active_workspace {
                    self.request_close_workspace(ShellLoop::Winit(event_loop), workspace_id);
                }
                true
            }
            PhysicalKey::Code(KeyCode::KeyW) => {
                self.close_active_pane();
                true
            }
            PhysicalKey::Code(KeyCode::BracketRight) if self.modifiers.shift_key() => {
                self.cycle_tab(ShellLoop::Winit(event_loop), 1);
                true
            }
            PhysicalKey::Code(KeyCode::BracketLeft) if self.modifiers.shift_key() => {
                self.cycle_tab(ShellLoop::Winit(event_loop), -1);
                true
            }
            PhysicalKey::Code(code) => workspace_shortcut_index(code)
                .and_then(|index| self.workspaces.get(index).map(|workspace| workspace.id))
                .is_some_and(|workspace_id| {
                    self.switch_workspace(workspace_id);
                    true
                }),
            _ => false,
        }
    }

    fn handle_launch_menu_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: &WindowEvent,
    ) -> bool {
        let Some(menu) = &mut self.launch_menu else {
            return false;
        };
        let WindowEvent::KeyboardInput { event, .. } = event else {
            return false;
        };
        if event.state != ElementState::Pressed {
            return true;
        }
        let len = self.launch_entries.as_ref().map_or(0, Vec::len);
        match event.logical_key {
            Key::Named(NamedKey::Escape) => self.close_launch_menu(),
            Key::Named(NamedKey::ArrowDown) if len > 0 => {
                menu.selected = Some(menu.selected.map_or(0, |index| (index + 1) % len));
                self.request_chrome_redraw();
            }
            Key::Named(NamedKey::ArrowUp) if len > 0 => {
                menu.selected = Some(
                    menu.selected
                        .map_or(len - 1, |index| (index + len - 1) % len),
                );
                self.request_chrome_redraw();
            }
            Key::Named(NamedKey::Enter) => {
                if let Some(index) = menu.selected {
                    self.activate_launch_entry(event_loop, index);
                }
            }
            _ => {}
        }
        true
    }

    fn cycle_tab(&mut self, handle: ShellLoop<'_>, direction: isize) {
        let Some(workspace) = self.active_workspace() else {
            return;
        };
        let Some(index) = workspace
            .tabs
            .iter()
            .position(|tab| tab.id == workspace.active_tab)
        else {
            return;
        };
        let len = workspace.tabs.len();
        if len < 2 {
            return;
        }
        let next = (index as isize + direction).rem_euclid(len as isize) as usize;
        let tab_id = workspace.tabs[next].id;
        self.switch_tab(handle, tab_id);
    }

    /// Mirror each pane's OSC 9;4 progress onto its tab, its workspace's badge, and the window.
    ///
    /// Panes draw their own bar; this is what shows progress for tabs and workspaces that are
    /// not on screen. The chrome window's taskbar button shows the most urgent of all of them.
    fn refresh_progress(&mut self) {
        let mut changed = false;
        for tab in self
            .workspaces
            .iter_mut()
            .flat_map(|workspace| workspace.tabs.iter_mut())
        {
            let progress = most_urgent(tab.panes.values().filter_map(|window_id| {
                self.processor
                    .window(*window_id)
                    .and_then(|pane| pane.progress())
            }));
            if tab.progress != progress {
                tab.progress = progress;
                changed = true;
            }
        }
        #[cfg(windows)]
        if let Some(chrome) = &self.chrome_window {
            let progress = most_urgent(self.workspaces.iter().filter_map(Workspace::progress));
            if progress != self.taskbar_progress {
                vivido::display::progress_indicator::set_taskbar_progress(&**chrome, progress);
                self.taskbar_progress = progress;
            }
        }
        if changed {
            self.request_chrome_redraw();
        }
    }

    fn refresh_tab_titles(&mut self) {
        let updates = self
            .workspaces
            .iter()
            .flat_map(|workspace| {
                workspace.tabs.iter().filter_map(|tab| {
                    if tab.is_title_custom() {
                        return None;
                    }
                    let window = tab.focused_window_id()?;
                    let cwd = self
                        .processor
                        .window(window)?
                        .display_directory()
                        .unwrap_or_else(|| self.launch_cwd.clone());
                    let title = directory_tab_title(&cwd);
                    Some((workspace.id, tab.id, title))
                })
            })
            .collect::<Vec<_>>();
        let mut changed = false;
        for (workspace_id, tab_id, title) in updates {
            if let Some(tab) = self
                .workspaces
                .iter_mut()
                .find(|workspace| workspace.id == workspace_id)
                .and_then(|workspace| workspace.tabs.iter_mut().find(|tab| tab.id == tab_id))
            {
                changed |= tab.set_context_title(&title);
            }
        }
        for workspace in &mut self.workspaces {
            changed |= workspace.refresh_tab_display_titles();
        }
        if changed {
            self.request_chrome_redraw();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowFrameAction {
    Minimize,
    ToggleMaximize,
    Close,
}

fn directory_tab_title(directory: &std::path::Path) -> String {
    let path = directory.to_string_lossy();
    // Handle both native Windows and WSL paths, including trailing separators.
    let name = path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    model::automatic_name(name, "root")
}

#[test]
fn automatic_tab_labels_use_only_the_current_folder() {
    for (path, expected) in [
        (r"C:\Users\dev\project", "project"),
        ("/home/dev/project/", "project"),
        (r"\\wsl.localhost\Ubuntu\home\dev\project\", "project"),
        ("/", "root"),
        (r"C:\", "C:"),
    ] {
        assert_eq!(directory_tab_title(std::path::Path::new(path)), expected);
    }
}

#[test]
fn automatic_tab_label_follows_directory_changes_after_reset() {
    let mut workspace = Workspace::new(
        WorkspaceId(1),
        "test".into(),
        "/home/dev".into(),
        WindowId::from(10),
    );
    for path in ["/home/dev/project", "/home/dev/another"] {
        workspace.tabs[0].set_context_title(&directory_tab_title(Path::new(path)));
        workspace.refresh_tab_display_titles();
        assert_eq!(workspace.tabs[0].title, path.rsplit('/').next().unwrap());
    }
    workspace.tabs[0].set_custom_title("Pinned".into());
    let changed = directory_tab_title(Path::new("/home/dev/third"));
    workspace.tabs[0].set_context_title(&changed);
    workspace.refresh_tab_display_titles();
    assert_eq!(workspace.tabs[0].title, "Pinned");
    workspace.tabs[0].reset_title();
    workspace.tabs[0].set_context_title(&changed);
    workspace.refresh_tab_display_titles();
    assert_eq!(workspace.tabs[0].title, "third");
}

#[cfg(any(windows, target_os = "macos", test))]
fn name_context_labels(target: NameTarget, locale: Locale) -> Vec<&'static str> {
    let mut labels = vec![Label::Rename.t(locale)];
    if matches!(target, NameTarget::Tab { .. }) {
        labels.push(Label::Reset.t(locale));
    }
    labels
}

#[cfg(any(target_os = "linux", test))]
fn name_context_anchor(
    target: NameTarget,
    requested: PhysicalPosition<f64>,
) -> PhysicalPosition<f64> {
    match target {
        NameTarget::Tab { .. } => PhysicalPosition::new(requested.x, 0.0),
        NameTarget::Workspace(_) => requested,
    }
}

#[cfg(any(target_os = "linux", test))]
fn translated_pane_position(
    rect: PhysicalRect,
    position: PhysicalPosition<f64>,
) -> PhysicalPosition<f64> {
    PhysicalPosition::new(
        position.x - f64::from(rect.x),
        position.y - f64::from(rect.y),
    )
}

const DOCUMENTATION_URL: &str = "https://vivido.dev/docs";

/// Written into a Vivido configuration the shell had to create, so the editor never opens on an
/// empty buffer with no hint of what belongs there.
const CONFIG_STUB: &str = "# Vivido configuration.\n# Reference: https://vivido.dev/docs\n";

/// Where a Vivido configuration belongs when the user has none yet.
fn default_config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .map(|home| home.join(".config"));
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        });
    Some(base?.join("vivido").join("vivido.toml"))
}

fn ensure_config_file(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, CONFIG_STUB)
}

fn configured_editor() -> Option<String> {
    std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .ok()
        .filter(|editor| !editor.trim().is_empty())
}

/// Editor command for `path`.
///
/// `editor` is split on whitespace rather than handed to a shell, so `EDITOR="code -w"` works
/// without inheriting a shell's quoting rules.
fn editor_program(editor: Option<&str>, path: &Path) -> Program {
    let fallback = if cfg!(windows) { "notepad" } else { "vi" };
    let mut words = editor
        .unwrap_or(fallback)
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let program = if words.is_empty() {
        fallback.to_owned()
    } else {
        words.remove(0)
    };
    words.push(path.to_string_lossy().into_owned());
    Program::WithArgs {
        program,
        args: words,
    }
}

/// Scroll distance a wheel event asks for. Winit reports upward scrolling as positive, while the
/// list offset grows downward.
fn wheel_scroll_delta(delta: MouseScrollDelta, step: f64) -> f64 {
    match delta {
        MouseScrollDelta::LineDelta(_, lines) => -f64::from(lines) * step,
        MouseScrollDelta::PixelDelta(position) => -position.y,
    }
}

/// Keep a scroll offset inside a list, allowing none at all when the content already fits.
fn clamp_scroll(offset: f64, content: f64, viewport: f64) -> f64 {
    offset.clamp(0.0, (content - viewport).max(0.0))
}

/// A double-click on the gear must leave the menu open, so the repeat click is swallowed rather
/// than toggling the menu shut again. A later, deliberate click still closes it.
const GEAR_REPEAT_CLICK: Duration = Duration::from_millis(400);

fn gear_toggle_allowed(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= GEAR_REPEAT_CLICK)
}

/// Origin, relative to the chrome's client area, that centres a popup horizontally and sets it a
/// third of the way down. Shared by the rename editor and the shortcuts window.
fn centered_popup_origin(
    chrome: winit::dpi::PhysicalSize<u32>,
    popup: winit::dpi::PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let x = chrome.width.saturating_sub(popup.width) / 2;
    let y = chrome.height.saturating_sub(popup.height) / 3;
    PhysicalPosition::new(
        i32::try_from(x).unwrap_or_default(),
        i32::try_from(y).unwrap_or_default(),
    )
}

fn window_frame_action(
    hit_map: &ChromeHitMap,
    position: PhysicalPosition<f64>,
) -> Option<WindowFrameAction> {
    if hit_map.minimize.contains(position.x, position.y) {
        Some(WindowFrameAction::Minimize)
    } else if hit_map.maximize.contains(position.x, position.y) {
        Some(WindowFrameAction::ToggleMaximize)
    } else if hit_map.close.contains(position.x, position.y) {
        Some(WindowFrameAction::Close)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsMenuClick {
    Item(usize),
    Gear,
    MenuBackground,
    Outside,
}

fn settings_menu_click(
    hit_map: &ChromeHitMap,
    position: PhysicalPosition<f64>,
) -> SettingsMenuClick {
    if let Some(index) = hit_map
        .settings_items
        .iter()
        .position(|item| item.contains(position.x, position.y))
    {
        SettingsMenuClick::Item(index)
    } else if hit_map.gear.contains(position.x, position.y) {
        SettingsMenuClick::Gear
    } else if hit_map.settings_menu.contains(position.x, position.y) {
        SettingsMenuClick::MenuBackground
    } else {
        SettingsMenuClick::Outside
    }
}

/// The resize-band direction under the pointer, if any.
///
/// On macOS the shell draws only the band's cursor (see `set_chrome_cursor`); presses there
/// stay with the native frame's live resize. A zoomed window still shows its resize band on
/// macOS, while the other platforms resize through `begin_chrome_resize` and skip it while
/// maximized.
fn chrome_resize_direction(
    window: &Window,
    position: PhysicalPosition<f64>,
) -> Option<ResizeDirection> {
    if window.fullscreen().is_some() {
        return None;
    }
    #[cfg(not(target_os = "macos"))]
    if window.is_maximized() {
        return None;
    }
    resize_direction_at(window.inner_size(), window.scale_factor(), position)
}

fn resize_direction_at(
    size: winit::dpi::PhysicalSize<u32>,
    scale_factor: f64,
    position: PhysicalPosition<f64>,
) -> Option<ResizeDirection> {
    let edge = (RESIZE_EDGE_LOGICAL * scale_factor).max(1.0);
    let left = position.x < edge;
    let right = position.x >= f64::from(size.width) - edge;
    let top = position.y < edge;
    let bottom = position.y >= f64::from(size.height) - edge;
    match (left, right, top, bottom) {
        (true, false, true, false) => Some(ResizeDirection::NorthWest),
        (false, true, true, false) => Some(ResizeDirection::NorthEast),
        (true, false, false, true) => Some(ResizeDirection::SouthWest),
        (false, true, false, true) => Some(ResizeDirection::SouthEast),
        (true, false, false, false) => Some(ResizeDirection::West),
        (false, true, false, false) => Some(ResizeDirection::East),
        (false, false, true, false) => Some(ResizeDirection::North),
        (false, false, false, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

fn resize_cursor(direction: ResizeDirection) -> CursorIcon {
    match direction {
        ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
        ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::NeswResize,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::NwseResize,
    }
}

fn request_update_check(event_sink: &EventSink) {
    let _ = event_sink.send_event(Event::new(
        EventType::Update(UpdateEvent::CheckRequested),
        None,
    ));
}

fn update_availability(event: &EventType) -> Option<bool> {
    match event {
        EventType::Update(UpdateEvent::Available { .. }) => Some(true),
        EventType::Update(UpdateEvent::UpToDate { .. } | UpdateEvent::Failed { .. }) => Some(false),
        _ => None,
    }
}

impl ApplicationHandler<Event> for Shell {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause == StartCause::Init
            && let Err(error) = self.initialize(event_loop)
        {
            eprintln!("failed to initialize vivida: {error}");
            event_loop.exit();
            return;
        }
        self.processor
            .handle_winit_event(event_loop, WinitEvent::NewEvents(cause));
        #[cfg(target_os = "macos")]
        if cause == StartCause::Init {
            platform::configure_about_menu();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        #[cfg(windows)]
        if (Some(window_id) == self.chrome_id
            || Some(window_id) == self.settings_menu_id
            || Some(window_id) == self.shortcuts_id)
            && let Some(events) = vivido::shell::touch_click_events(&event)
        {
            for event in events {
                self.window_event(event_loop, window_id, event);
            }
            return;
        }
        let redraw = if Some(window_id) == self.chrome_id {
            self.chrome_window
                .as_deref()
                .map(|window| (window, &mut self.chrome_redraw))
        } else if Some(window_id) == self.settings_menu_id {
            self.settings_menu_window
                .as_deref()
                .map(|window| (window, &mut self.settings_menu_redraw))
        } else if Some(window_id) == self.shortcuts_id {
            self.shortcuts_window
                .as_deref()
                .map(|window| (window, &mut self.shortcuts_redraw))
        } else if Some(window_id) == self.rename_editor_id {
            self.rename_editor_window
                .as_deref()
                .map(|window| (window, &mut self.rename_editor_redraw))
        } else {
            None
        };
        if let Some((window, redraw)) = redraw
            && !redraw.handle_event(window, &event)
        {
            return;
        }
        if self.handle_sidebar_event(window_id, &event)
            || self.handle_split_event(window_id, &event)
        {
            return;
        }
        if Some(window_id) == self.rename_editor_id {
            match event {
                WindowEvent::CloseRequested | WindowEvent::Focused(false) => {
                    self.close_name_editor();
                }
                WindowEvent::RedrawRequested => self.render_rename_editor(),
                WindowEvent::Resized(size) => {
                    if let Some(renderer) = &mut self.rename_editor_renderer {
                        let scale = self
                            .rename_editor_window
                            .as_ref()
                            .map_or(1.0, |window| window.scale_factor());
                        renderer.resize(size, scale, &self.config);
                    }
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    if let (Some(renderer), Some(window)) =
                        (&mut self.rename_editor_renderer, &self.rename_editor_window)
                    {
                        renderer.resize(window.inner_size(), scale_factor, &self.config);
                    }
                }
                WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
                WindowEvent::Ime(ime) => {
                    self.handle_name_editor_ime(ime);
                }
                WindowEvent::KeyboardInput { event, .. } => {
                    self.handle_name_editor_key(&event);
                }
                _ => (),
            }
            return;
        }
        if Some(window_id) == self.shortcuts_id {
            match event {
                WindowEvent::CloseRequested | WindowEvent::Focused(false) => {
                    self.set_shortcuts_open(false);
                }
                WindowEvent::RedrawRequested => self.render_shortcuts(),
                WindowEvent::Resized(size) => {
                    if let Some(renderer) = &mut self.shortcuts_renderer {
                        let scale = self
                            .shortcuts_window
                            .as_ref()
                            .map_or(1.0, |window| window.scale_factor());
                        renderer.resize(size, scale, &self.config);
                    }
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    if let (Some(renderer), Some(window)) =
                        (&mut self.shortcuts_renderer, &self.shortcuts_window)
                    {
                        renderer.resize(window.inner_size(), scale_factor, &self.config);
                    }
                }
                WindowEvent::CursorMoved { position, .. } => {
                    self.shortcuts_cursor = Some(position);
                    self.hover_shortcuts_close();
                }
                WindowEvent::CursorLeft { .. } => {
                    self.shortcuts_cursor = None;
                    self.hover_shortcuts_close();
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    let step = self.shortcuts_scroll_step();
                    self.scroll_shortcuts(wheel_scroll_delta(delta, step));
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } => {
                    if self.shortcuts_hover_close {
                        self.set_shortcuts_open(false);
                    } else if let Some(cursor) = self.shortcuts_cursor {
                        self.click_about_link(cursor);
                    }
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed =>
                {
                    let _ = self.handle_shortcuts_key(event.physical_key);
                }
                _ => (),
            }
            return;
        }
        if Some(window_id) == self.settings_menu_id {
            match event {
                WindowEvent::CloseRequested => self.set_settings_menu_open(false),
                WindowEvent::RedrawRequested => self.render_settings_menu(),
                WindowEvent::Resized(size) => {
                    if let Some(renderer) = &mut self.settings_menu_renderer {
                        let scale = self
                            .settings_menu_window
                            .as_ref()
                            .map_or(1.0, |window| window.scale_factor());
                        renderer.resize(size, scale, &self.config);
                    }
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    if let (Some(renderer), Some(window)) =
                        (&mut self.settings_menu_renderer, &self.settings_menu_window)
                    {
                        renderer.resize(window.inner_size(), scale_factor, &self.config);
                    }
                }
                WindowEvent::Focused(false) => self.set_settings_menu_open(false),
                WindowEvent::CursorMoved { position, .. } => {
                    self.hover_settings_menu(Some(position));
                }
                WindowEvent::CursorLeft { .. } => self.hover_settings_menu(None),
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } => {
                    if let Some(item) = self.settings_menu_hover {
                        self.set_settings_menu_open(false);
                        self.activate_settings_item(event_loop, item);
                    }
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed
                        && event.physical_key == PhysicalKey::Code(KeyCode::Escape) =>
                {
                    self.set_settings_menu_open(false);
                }
                _ => (),
            }
            return;
        }
        if Some(window_id) == self.chrome_id {
            self.handle_chrome_event(event_loop, event);
            return;
        }
        if self.processor.window(window_id).is_none() {
            return;
        }
        if let WindowEvent::ModifiersChanged(modifiers) = &event {
            self.modifiers = modifiers.state();
        }
        // Entering a pane ends a resize shape the chrome set, except that a divider drag keeps
        // its arrow while the pointer crosses panes.
        if matches!(event, WindowEvent::CursorEntered { .. })
            && !self.split_pointer_down
            && !self.sidebar_pointer_down
        {
            platform::release_chrome_cursor();
        }
        if matches!(
            &event,
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            }
        ) {
            self.set_settings_menu_open(false);
            self.focus_clicked_pane(window_id);
        } else if matches!(&event, WindowEvent::Focused(true)) {
            self.record_focused_pane(window_id);
        }
        if !self.handle_shell_shortcut(event_loop, &event) {
            self.processor
                .handle_winit_event(event_loop, WinitEvent::WindowEvent { window_id, event });
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        #[cfg(target_os = "macos")]
        if let Some(action) = macos_launch_action(&event) {
            self.activate_launch_action(event_loop, action);
            return;
        }
        let update_available = update_availability(event.payload());
        if matches!(event.payload(), EventType::Shutdown) {
            event_loop.exit();
        }
        let directory_may_have_changed = matches!(
            event.payload(),
            vivido::EventType::Terminal(
                vivido::terminal::event::Event::WorkingDirectory(_)
                    | vivido::terminal::event::Event::Wakeup
            )
        );
        let progress_may_have_changed = matches!(
            event.payload(),
            vivido::EventType::Terminal(
                vivido::terminal::event::Event::Progress(_)
                    | vivido::terminal::event::Event::Title(_)
                    | vivido::terminal::event::Event::ResetTitle
                    | vivido::terminal::event::Event::ChildExit(_)
                    | vivido::terminal::event::Event::ClientResetComplete(_)
            ) | vivido::EventType::ProgressTimeout
        );
        self.processor
            .handle_winit_event(event_loop, WinitEvent::UserEvent(event));
        if let Some(update_available) = update_available
            && self.update_available != update_available
        {
            self.update_available = update_available;
            self.request_chrome_redraw();
        }
        // Windows can keep dispatching PTY messages without reaching AboutToWait. Update
        // labels on the report/wakeup itself so a cd does not wait for another UI action.
        if directory_may_have_changed {
            self.refresh_tab_titles();
        }
        if progress_may_have_changed {
            self.refresh_progress();
        }
        if self.processor.has_pending_embedded_redraw() {
            self.request_chrome_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.processor
            .handle_winit_event(event_loop, WinitEvent::AboutToWait);
        self.drain_shell_actions(ShellLoop::Winit(event_loop));
        self.drain_host_requests(ShellLoop::Winit(event_loop));
        if self.processor.has_pending_embedded_redraw() {
            self.request_chrome_redraw();
        }
        self.reap_closed_panes(ShellLoop::Winit(event_loop));
        self.refresh_tab_titles();
        self.refresh_progress();
        redraw::pump(
            event_loop,
            [
                (self.chrome_window.as_deref(), &mut self.chrome_redraw),
                (
                    self.settings_menu_window
                        .as_deref()
                        .filter(|_| self.settings_menu_open),
                    &mut self.settings_menu_redraw,
                ),
                (
                    self.shortcuts_window
                        .as_deref()
                        .filter(|_| self.shortcuts_open),
                    &mut self.shortcuts_redraw,
                ),
                (
                    self.rename_editor_window
                        .as_deref()
                        .filter(|_| self.name_editor.is_some()),
                    &mut self.rename_editor_redraw,
                ),
            ],
        );
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        self.save_session();
        let pane_ids = self.pane_index.keys().copied().collect::<Vec<_>>();
        for window_id in pane_ids {
            if let Some(pane) = self.processor.window(window_id) {
                let _ = pane.signal_process_group(pane_close_signal());
            }
        }
        self.processor
            .handle_winit_event(event_loop, WinitEvent::LoopExiting);
        self.pane_index.clear();
        self.workspaces.clear();
        self.chrome_renderer = None;
        self.chrome_window = None;
        self.chrome_id = None;
    }
}

fn load_shell_config(options: &mut vivido::cli::Options) -> UiConfig {
    // Keep shell-owned window settings in the persistent overrides so config reloads also
    // apply them to future tabs and splits. Visual settings still come from the user's config.
    let overrides = vivido::cli::ParsedOptions::from_options(&[
        "window.decorations = \"None\"".into(),
        "window.resize_increments = false".into(),
    ]);
    options.config_options.extend_from_slice(&overrides);
    vivido::config::load(options)
}

fn ordinal_index(ordinal: u64) -> Option<usize> {
    usize::try_from(ordinal.checked_sub(1)?).ok()
}

fn pane_rect_json(rect: PhysicalRect) -> serde_json::Value {
    serde_json::json!({
        "x": rect.x,
        "y": rect.y,
        "width": rect.width,
        "height": rect.height,
    })
}

fn directional_neighbor(
    tab: &model::Tab,
    rects: &HashMap<PaneId, PhysicalRect>,
    source: PaneId,
    direction: PaneDirection,
) -> Option<PaneId> {
    let source_rect = rects.get(&source)?;
    tab.panes
        .keys()
        .filter(|pane_id| **pane_id != source)
        .filter_map(|pane_id| {
            let rect = rects.get(pane_id)?;
            directional_score(source_rect, rect, direction).map(|score| (score, *pane_id))
        })
        .min_by_key(|(score, pane_id)| (*score, *pane_id))
        .map(|(_, pane_id)| pane_id)
}

fn directional_score(
    source: &PhysicalRect,
    candidate: &PhysicalRect,
    direction: PaneDirection,
) -> Option<(bool, i64, i64, i64)> {
    let (primary_gap, source_orthogonal, candidate_orthogonal) = match direction {
        PaneDirection::Left if rect_right(candidate) <= i64::from(source.x) => (
            i64::from(source.x) - rect_right(candidate),
            (i64::from(source.y), rect_bottom(source)),
            (i64::from(candidate.y), rect_bottom(candidate)),
        ),
        PaneDirection::Right if i64::from(candidate.x) >= rect_right(source) => (
            i64::from(candidate.x) - rect_right(source),
            (i64::from(source.y), rect_bottom(source)),
            (i64::from(candidate.y), rect_bottom(candidate)),
        ),
        PaneDirection::Up if rect_bottom(candidate) <= i64::from(source.y) => (
            i64::from(source.y) - rect_bottom(candidate),
            (i64::from(source.x), rect_right(source)),
            (i64::from(candidate.x), rect_right(candidate)),
        ),
        PaneDirection::Down if i64::from(candidate.y) >= rect_bottom(source) => (
            i64::from(candidate.y) - rect_bottom(source),
            (i64::from(source.x), rect_right(source)),
            (i64::from(candidate.x), rect_right(candidate)),
        ),
        _ => return None,
    };
    let overlap = source_orthogonal.1.min(candidate_orthogonal.1)
        - source_orthogonal.0.max(candidate_orthogonal.0);
    let center_distance = (source_orthogonal.0 + source_orthogonal.1
        - candidate_orthogonal.0
        - candidate_orthogonal.1)
        .abs();
    Some((overlap <= 0, primary_gap, center_distance, -overlap.max(0)))
}

fn pane_neighbors_json(
    tab: &model::Tab,
    rects: &HashMap<PaneId, PhysicalRect>,
    pane_id: PaneId,
    processor: &Processor,
) -> serde_json::Value {
    let neighbor = |direction| {
        directional_neighbor(tab, rects, pane_id, direction).and_then(|neighbor_id| {
            let window_id = tab.window_id(neighbor_id)?;
            let pane = processor.window(window_id)?;
            Some(serde_json::json!({
                "pane_id": neighbor_id.0,
                "window_id": pane.ipc_window_id(),
            }))
        })
    };
    serde_json::json!({
        "left": neighbor(PaneDirection::Left),
        "right": neighbor(PaneDirection::Right),
        "up": neighbor(PaneDirection::Up),
        "down": neighbor(PaneDirection::Down),
    })
}

fn rect_right(rect: &PhysicalRect) -> i64 {
    i64::from(rect.x) + i64::from(rect.width)
}

fn rect_bottom(rect: &PhysicalRect) -> i64 {
    i64::from(rect.y) + i64::from(rect.height)
}

fn layout_node_json(
    node: &layout::Node,
    tab: &model::Tab,
    processor: &Processor,
) -> serde_json::Value {
    match node {
        layout::Node::Leaf(pane_id) => {
            let window_id = tab
                .window_id(*pane_id)
                .and_then(|window_id| processor.window(window_id))
                .map(|pane| pane.ipc_window_id());
            serde_json::json!({
                "kind": "pane",
                "pane_id": pane_id.0,
                "window_id": window_id,
            })
        }
        layout::Node::Split {
            axis,
            children,
            sizes,
        } => {
            let axis = match axis {
                Axis::Horizontal => "horizontal",
                Axis::Vertical => "vertical",
            };
            serde_json::json!({
                "kind": "split",
                "axis": axis,
                "sizes": sizes,
                "children": children
                    .iter()
                    .map(|child| layout_node_json(child, tab, processor))
                    .collect::<Vec<_>>(),
            })
        }
    }
}

// Focus changes synthesize presses for held keys on Windows. Creating a pane moves focus, so
// replaying those presses would run the shortcut again in the newly created pane.
fn shell_shortcut_press(state: ElementState, is_synthetic: bool) -> bool {
    state == ElementState::Pressed && !is_synthetic
}

fn workspace_shortcut_index(key_code: KeyCode) -> Option<usize> {
    match key_code {
        KeyCode::Digit1 => Some(0),
        KeyCode::Digit2 => Some(1),
        KeyCode::Digit3 => Some(2),
        KeyCode::Digit4 => Some(3),
        KeyCode::Digit5 => Some(4),
        KeyCode::Digit6 => Some(5),
        KeyCode::Digit7 => Some(6),
        KeyCode::Digit8 => Some(7),
        KeyCode::Digit9 => Some(8),
        _ => None,
    }
}

/// Creation belongs to the workspace shell even when chrome, rather than a pane, holds focus.
#[cfg(target_os = "macos")]
fn macos_launch_action(event: &Event) -> Option<LaunchAction> {
    use vivido::{EventType, MacOsMenuCommand};

    match event.payload() {
        EventType::MacOsMenu(MacOsMenuCommand::NewWindow) => Some(LaunchAction::NewWindow),
        EventType::MacOsMenu(MacOsMenuCommand::NewTab) => Some(LaunchAction::NewTab(None)),
        _ => None,
    }
}

fn shell_modifier_pressed(modifiers: ModifiersState) -> bool {
    #[cfg(target_os = "macos")]
    {
        modifiers.super_key()
    }
    #[cfg(not(target_os = "macos"))]
    {
        modifiers.control_key()
    }
}

fn pane_close_signal() -> IpcSignalName {
    #[cfg(windows)]
    {
        IpcSignalName::Term
    }
    #[cfg(not(windows))]
    {
        IpcSignalName::Hup
    }
}

fn send_vivida_message(options: VividaMessageOptions) -> Result<(), Box<dyn Error>> {
    let VividaMessageOptions {
        socket,
        target,
        message,
    } = options;
    if let VividaMessage::Vivido(message) = message {
        return vivido::host::send_message(MessageOptions {
            socket,
            target,
            message,
        })
        .map_err(Into::into);
    }

    let (method, params) = match message {
        VividaMessage::Layout(options) => ("vivida_layout", serde_json::to_value(options)?),
        VividaMessage::ResolvePane(options) => {
            ("vivida_resolve_pane", serde_json::to_value(options)?)
        }
        VividaMessage::ActivatePane(target) => {
            ("vivida_activate_pane", serde_json::to_value(target)?)
        }
        VividaMessage::CreateWorkspace(options) => {
            ("vivida_create_workspace", serde_json::to_value(options)?)
        }
        VividaMessage::CreateTab(options) => ("vivida_create_tab", serde_json::to_value(options)?),
        VividaMessage::SplitPane(options) => ("vivida_split_pane", serde_json::to_value(options)?),
        VividaMessage::ClosePane(target) => ("vivida_close_pane", serde_json::to_value(target)?),
        VividaMessage::CloseTab(target) => ("vivida_close_tab", serde_json::to_value(target)?),
        VividaMessage::CloseWorkspace(target) => {
            ("vivida_close_workspace", serde_json::to_value(target)?)
        }
        VividaMessage::RenameWorkspace(options) => {
            ("vivida_rename_workspace", serde_json::to_value(options)?)
        }
        VividaMessage::RenameTab(options) => ("vivida_rename_tab", serde_json::to_value(options)?),
        VividaMessage::ResetTabTitle(target) => {
            ("vivida_reset_tab_title", serde_json::to_value(target)?)
        }
        VividaMessage::Vivido(_) => unreachable!("standard messages returned above"),
    };
    let (_, result) = vivido::host::request_method(socket, target.as_deref(), method, params)?;
    serde_json::to_writer(std::io::stdout().lock(), &result)?;
    println!();
    Ok(())
}

fn list_instances(options: ListOptions) -> Result<(), Box<dyn Error>> {
    let instances = vivido::host::list_registries()?
        .into_iter()
        .filter(|instance| options.all || instance.headless)
        .collect::<Vec<_>>();
    if options.json {
        serde_json::to_writer(
            std::io::stdout().lock(),
            &serde_json::json!({"schema_version": 1, "instances": instances}),
        )?;
        println!();
    } else {
        for instance in instances {
            println!(
                "{}\tpid {}\t{}x{}\t{}",
                instance.name,
                instance.pid,
                instance.columns,
                instance.lines,
                instance.socket.display()
            );
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    // Linked with the windows subsystem, so a `msg` or `list` invocation from an existing
    // console would otherwise print to nowhere. Attach first, mirroring vivido.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(
            windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }

    let options = VividaOptions::parse();
    match options.command {
        Some(VividaCommand::Msg(options)) => return send_vivida_message(*options),
        Some(VividaCommand::List(options)) => return list_instances(options),
        None => {}
    }
    if options.headless {
        return run_headless(options);
    }
    let mut builder = EventLoop::<Event>::with_user_event();
    configure_event_loop(&mut builder);
    let event_loop = builder.build()?;
    let mut shell = Shell::new(&event_loop, options.terminal_options)?;
    event_loop.run_app(&mut shell)?;
    Ok(())
}

/// `--headless` entrypoint: offscreen split-tree host with a registered automation endpoint.
///
/// Blocks until quit; prints the endpoint first so CI can target this exact session.
fn run_headless(options: VividaOptions) -> Result<(), Box<dyn Error>> {
    let session = options
        .session
        .clone()
        .unwrap_or_else(|| format!("vivida-{}", std::process::id()));
    let (event_sink, events) = EventSink::headless();
    let mut shell = Shell::new_headless(options.terminal_options, session.clone(), event_sink)?;
    let headless = HeadlessLoop::new(
        winit::dpi::PhysicalSize::new(HEADLESS_WIDTH, HEADLESS_HEIGHT),
        HEADLESS_SCALE,
    );
    shell.initialize_headless(&headless)?;
    let socket = SessionPaths::for_session(&session)?.socket;
    println!(
        "{}",
        serde_json::json!({"session": session, "socket": socket})
    );
    run_headless_server(&mut shell, &events, &headless)
}

/// Drive an offscreen shell: pump the headless processor, then run Vivida dispatch.
///
/// Single-threaded, mirroring what winit's `about_to_wait` does for the headed shell.
fn run_headless_server(
    shell: &mut Shell,
    events: &std::sync::mpsc::Receiver<Event>,
    headless: &HeadlessLoop,
) -> Result<(), Box<dyn Error>> {
    while shell.processor.pump_headless(events, headless) {
        let handle = ShellLoop::Headless(headless);
        shell.drain_shell_actions(handle);
        shell.drain_host_requests(handle);
        shell.reap_closed_panes(handle);
        shell.refresh_tab_titles();
        shell.refresh_progress();
    }
    shell.processor.finish_headless();
    Ok(())
}

/// Every terminal pane in a workspace, across all of its tabs.
fn workspace_windows(workspace: &Workspace) -> Vec<WindowId> {
    workspace
        .tabs
        .iter()
        .flat_map(|tab| tab.panes.values().copied())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_launch_defaults_to_home_and_preserves_directory_overrides() {
        let inherited = Path::new("/");
        let home = Path::new("/Users/test");
        assert_eq!(launch_directory(None, inherited, home), home);
        assert_eq!(
            launch_directory(Some(Path::new("/tmp/project")), inherited, home),
            Path::new("/tmp/project")
        );
        let inherited = Path::new("/tmp");
        assert_eq!(
            launch_directory(Some(Path::new("project")), inherited, home),
            Path::new("/tmp/project")
        );
        assert_eq!(launch_directory(None, inherited, inherited), inherited);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_file_menu_creation_routes_to_the_shell_without_a_focused_terminal() {
        use vivido::{EventType, MacOsMenuCommand};

        for (command, expected) in [
            (MacOsMenuCommand::NewWindow, LaunchAction::NewWindow),
            (MacOsMenuCommand::NewTab, LaunchAction::NewTab(None)),
        ] {
            let event = Event::new(EventType::MacOsMenu(command), None);
            assert_eq!(macos_launch_action(&event), Some(expected));
        }
        for command in [
            MacOsMenuCommand::Copy,
            MacOsMenuCommand::Paste,
            MacOsMenuCommand::Find,
            MacOsMenuCommand::Clear,
        ] {
            let event = Event::new(EventType::MacOsMenu(command), None);
            assert_eq!(macos_launch_action(&event), None);
        }
        assert_eq!(
            macos_launch_action(&Event::new(EventType::HostWakeup, None)),
            None
        );
    }

    #[test]
    fn every_command_has_unambiguous_arguments() {
        // `split-pane` shipped with two arguments claiming `--window-id`: its own pane target and
        // the assigned ID flattened in from `WindowOptions`. clap only checks that under
        // `debug_assertions`, so a release build silently bound both to the first. This asserts it
        // for the whole CLI rather than one command, since any future flatten can repeat it.
        use clap::CommandFactory;

        VividaOptions::command().debug_assert();
    }

    #[test]
    fn split_pane_names_the_target_and_the_new_pane_separately() {
        let parsed = VividaOptions::try_parse_from([
            "vivida",
            "msg",
            "split-pane",
            "--window-id",
            "7",
            "--axis",
            "horizontal",
            "--new-window-id",
            "500",
        ])
        .expect("split-pane accepts both IDs");

        let Some(VividaCommand::Msg(message)) = parsed.command else {
            panic!("expected a msg command");
        };
        let VividaMessage::SplitPane(options) = message.message else {
            panic!("expected split-pane");
        };

        assert_eq!(
            options.window_id, 7,
            "--window-id names the pane being split"
        );
        assert_eq!(
            options.options.0.ipc_window_id,
            Some(500),
            "--new-window-id names the pane the split creates"
        );
    }

    #[test]
    fn shell_panes_stay_frameless_after_config_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vivido.toml");
        fs::write(&path, "[window]\nopacity = 0.42\n").unwrap();
        let mut options = vivido::cli::Options::default();
        options.config_file = Some(path.clone());
        load_shell_config(&mut options);

        fs::write(
            &path,
            "[window]\ndecorations = \"Full\"\nresize_increments = true\nopacity = 0.75\n",
        )
        .unwrap();
        let config = vivido::config::reload(&path, &mut options).unwrap();

        assert_eq!(config.window.decorations, Decorations::None);
        assert!(!config.window.resize_increments);
        assert!((config.window_opacity() - 0.75).abs() < f32::EPSILON);
    }

    #[test]
    fn shell_loads_vivido_window_opacity() {
        let path = std::env::temp_dir().join(format!(
            "vivida-vivido-config-opacity-{}.toml",
            std::process::id()
        ));
        fs::write(&path, "[window]\nopacity = 0.42\n").unwrap();

        let mut options = vivido::cli::Options::default();
        options.config_file = Some(path.clone());
        let config = load_shell_config(&mut options);

        assert!((config.window_opacity() - 0.42).abs() < f32::EPSILON);
        assert_eq!(config.window.decorations, Decorations::None);
        assert!(!config.window.resize_increments);
        assert_eq!(config.config_paths, vec![path.clone()]);

        fs::remove_file(path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_shell_shortcuts_use_control() {
        assert!(shell_modifier_pressed(ModifiersState::CONTROL));
        assert!(!shell_modifier_pressed(ModifiersState::SUPER));
    }

    #[test]
    fn shortcut_runs_once_across_pane_focus_changes() {
        let events = [
            (ElementState::Pressed, false),
            (ElementState::Released, true),
            (ElementState::Pressed, true),
            (ElementState::Released, false),
        ];
        assert_eq!(
            events
                .into_iter()
                .filter(|&(state, synthetic)| shell_shortcut_press(state, synthetic))
                .count(),
            1
        );
        assert!(shell_shortcut_press(ElementState::Pressed, false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_shell_shortcuts_use_command() {
        assert!(shell_modifier_pressed(ModifiersState::SUPER));
        assert!(!shell_modifier_pressed(ModifiersState::CONTROL));
    }

    #[test]
    fn pane_close_uses_the_platform_signal() {
        #[cfg(windows)]
        assert_eq!(pane_close_signal(), IpcSignalName::Term);
        #[cfg(not(windows))]
        assert_eq!(pane_close_signal(), IpcSignalName::Hup);
    }

    #[test]
    fn startup_command_uses_vivido_terminal_option_syntax() {
        let pwsh = VividaOptions::try_parse_from(["vivida", "-e", "pwsh.exe"]).unwrap();
        let command = pwsh.terminal_options.command().unwrap();
        assert_eq!(command.program(), "pwsh.exe");
        assert!(command.args().is_empty());

        let wsl = VividaOptions::try_parse_from(["vivida", "-e", "wsl.exe", "--cd", "~"]).unwrap();
        let command = wsl.terminal_options.command().unwrap();
        assert_eq!(command.program(), "wsl.exe");
        assert_eq!(command.args(), ["--cd", "~"]);
    }

    #[test]
    fn window_frame_actions_are_resolved_without_native_apis() {
        let hit_map = ChromeHitMap {
            minimize: PhysicalRect {
                x: 10,
                y: 0,
                width: 20,
                height: 35,
            },
            maximize: PhysicalRect {
                x: 30,
                y: 0,
                width: 20,
                height: 35,
            },
            close: PhysicalRect {
                x: 50,
                y: 0,
                width: 20,
                height: 35,
            },
            ..ChromeHitMap::default()
        };
        assert_eq!(
            window_frame_action(&hit_map, PhysicalPosition::new(15.0, 10.0)),
            Some(WindowFrameAction::Minimize)
        );
        assert_eq!(
            window_frame_action(&hit_map, PhysicalPosition::new(35.0, 10.0)),
            Some(WindowFrameAction::ToggleMaximize)
        );
        assert_eq!(
            window_frame_action(&hit_map, PhysicalPosition::new(55.0, 10.0)),
            Some(WindowFrameAction::Close)
        );
        assert_eq!(
            window_frame_action(&hit_map, PhysicalPosition::new(5.0, 10.0)),
            None
        );
    }

    #[test]
    fn resize_hit_regions_cover_every_edge_and_corner() {
        let size = winit::dpi::PhysicalSize::new(640, 480);
        for (position, expected) in [
            ((0.0, 0.0), ResizeDirection::NorthWest),
            ((639.0, 0.0), ResizeDirection::NorthEast),
            ((0.0, 479.0), ResizeDirection::SouthWest),
            ((639.0, 479.0), ResizeDirection::SouthEast),
            ((0.0, 240.0), ResizeDirection::West),
            ((639.0, 240.0), ResizeDirection::East),
            ((320.0, 0.0), ResizeDirection::North),
            ((320.0, 479.0), ResizeDirection::South),
        ] {
            assert_eq!(
                resize_direction_at(size, 1.0, PhysicalPosition::new(position.0, position.1)),
                Some(expected)
            );
        }
        assert_eq!(
            resize_direction_at(size, 1.0, PhysicalPosition::new(320.0, 240.0)),
            None
        );
    }

    #[test]
    fn top_right_resize_border_overlaps_the_close_button() {
        let size = winit::dpi::PhysicalSize::new(640, 480);
        let close = PhysicalRect {
            x: 590,
            y: 0,
            width: 50,
            height: 35,
        };
        let corner = PhysicalPosition::new(639.0, 1.0);

        assert!(close.contains(corner.x, corner.y));
        assert_eq!(
            resize_direction_at(size, 1.0, corner),
            Some(ResizeDirection::NorthEast)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_side_resize_targets_stay_outside_terminal_panes() {
        let size = winit::dpi::PhysicalSize::new(1200, 800);
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for sidebar in [
                SidebarMode::Expanded,
                SidebarMode::Compact,
                SidebarMode::Hidden,
            ] {
                let layout = chrome::compute_chrome_layout(
                    size,
                    scale,
                    sidebar,
                    chrome::default_sidebar_width(),
                );
                for (x, direction) in [
                    (5.0 * scale, ResizeDirection::West),
                    (f64::from(size.width) - 5.0 * scale, ResizeDirection::East),
                ] {
                    let position = PhysicalPosition::new(x, 400.0);
                    assert!(!layout.content.contains(position.x, position.y));
                    assert_eq!(resize_direction_at(size, scale, position), Some(direction));
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resize_hit_regions_overlap_the_windows_padded_frame() {
        let size = winit::dpi::PhysicalSize::new(640, 480);
        assert_eq!(
            resize_direction_at(size, 1.0, PhysicalPosition::new(8.0, 471.0)),
            Some(ResizeDirection::SouthWest)
        );
        assert_eq!(
            resize_direction_at(size, 1.0, PhysicalPosition::new(631.0, 471.0)),
            Some(ResizeDirection::SouthEast)
        );
    }

    #[test]
    fn settings_menu_items_and_dismissal_are_deterministic() {
        let hit_map = ChromeHitMap {
            gear: PhysicalRect {
                x: 300,
                y: 0,
                width: 34,
                height: 35,
            },
            settings_menu: PhysicalRect {
                x: 144,
                y: 35,
                width: 190,
                height: 136,
            },
            settings_items: vec![
                PhysicalRect {
                    x: 144,
                    y: 35,
                    width: 190,
                    height: 34,
                },
                PhysicalRect {
                    x: 144,
                    y: 69,
                    width: 190,
                    height: 34,
                },
                PhysicalRect {
                    x: 144,
                    y: 103,
                    width: 190,
                    height: 34,
                },
                PhysicalRect {
                    x: 144,
                    y: 137,
                    width: 190,
                    height: 34,
                },
            ],
            ..ChromeHitMap::default()
        };
        assert_eq!(
            settings_menu_click(&hit_map, PhysicalPosition::new(150.0, 40.0)),
            SettingsMenuClick::Item(0)
        );
        assert_eq!(
            settings_menu_click(&hit_map, PhysicalPosition::new(150.0, 75.0)),
            SettingsMenuClick::Item(1)
        );
        assert_eq!(
            settings_menu_click(&hit_map, PhysicalPosition::new(150.0, 110.0)),
            SettingsMenuClick::Item(2)
        );
        assert_eq!(
            settings_menu_click(&hit_map, PhysicalPosition::new(150.0, 145.0)),
            SettingsMenuClick::Item(3)
        );
        assert_eq!(
            settings_menu_click(&hit_map, PhysicalPosition::new(310.0, 10.0)),
            SettingsMenuClick::Gear
        );
        assert_eq!(
            settings_menu_click(&hit_map, PhysicalPosition::new(20.0, 200.0)),
            SettingsMenuClick::Outside
        );

        // The hit map's row order is what maps a click onto an action.
        assert_eq!(
            SettingsMenuItem::from_index(0),
            Some(SettingsMenuItem::Settings)
        );
        assert_eq!(
            SettingsMenuItem::from_index(1),
            Some(SettingsMenuItem::Shortcuts)
        );
        assert_eq!(
            SettingsMenuItem::from_index(2),
            Some(SettingsMenuItem::CheckForUpdates)
        );
        assert_eq!(
            SettingsMenuItem::from_index(3),
            Some(SettingsMenuItem::Documentation)
        );
        #[cfg(any(windows, target_os = "linux"))]
        assert_eq!(
            SettingsMenuItem::from_index(4),
            Some(SettingsMenuItem::About)
        );
        assert_eq!(
            SettingsMenuItem::from_index(SettingsMenuItem::ALL.len()),
            None
        );
    }

    #[test]
    fn check_for_updates_settings_item_emits_a_manual_request() {
        let (event_sink, receiver) = EventSink::headless();

        request_update_check(&event_sink);

        assert!(matches!(
            receiver.recv().unwrap().payload(),
            EventType::Update(UpdateEvent::CheckRequested)
        ));
    }

    #[test]
    fn parse_headless_options() {
        let options =
            VividaOptions::try_parse_from(["vivida", "--headless", "--session", "ci"]).unwrap();
        assert!(options.headless);
        assert_eq!(options.session, Some(String::from("ci")));
        assert!(options.command.is_none());

        // A session name only makes sense for a headless server.
        assert!(VividaOptions::try_parse_from(["vivida", "--session", "ci"]).is_err());

        let options = VividaOptions::try_parse_from(["vivida"]).unwrap();
        assert!(!options.headless);
        assert_eq!(options.session, None);
    }

    #[test]
    fn update_results_drive_the_available_badge() {
        let manifest: vivido::update::UpdateManifest = serde_json::from_value(serde_json::json!({
            "schema": 1,
            "product": "vivido",
            "version": "1.0.0",
            "publishedUtc": "2026-09-18T00:00:00Z",
            "notesUrl": null,
            "asset": {
                "name": "vivido.msi",
                "url": "https://example.com/vivido.msi",
                "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
                "bytes": 1,
                "kind": "msi",
                "publisher": "Vivido",
                "teamId": null
            }
        }))
        .unwrap();
        let available = EventType::Update(UpdateEvent::Available {
            version: manifest.version.clone(),
            bytes: manifest.asset.bytes,
            notes_url: None,
            manifest: Box::new(manifest),
            manual: false,
        });
        let current = EventType::Update(UpdateEvent::UpToDate {
            current: vivido::update::current_version(),
        });
        let failed = EventType::Update(UpdateEvent::Failed {
            message: "offline".into(),
            manual: false,
        });

        assert_eq!(update_availability(&available), Some(true));
        assert_eq!(update_availability(&current), Some(false));
        assert_eq!(update_availability(&failed), Some(false));
        assert_eq!(update_availability(&EventType::HostWakeup), None);
    }

    #[test]
    fn a_repeat_gear_click_leaves_the_menu_open() {
        let first = Instant::now();
        assert!(gear_toggle_allowed(None, first));
        // The second half of a double-click must not toggle the menu back shut.
        assert!(!gear_toggle_allowed(
            Some(first),
            first + Duration::from_millis(120)
        ));
        // A later, deliberate click still closes it.
        assert!(gear_toggle_allowed(
            Some(first),
            first + GEAR_REPEAT_CLICK + Duration::from_millis(1)
        ));
    }

    #[test]
    fn editor_program_falls_back_and_keeps_editor_arguments() {
        let path = Path::new("/tmp/vivido.toml");
        let fallback = if cfg!(windows) { "notepad" } else { "vi" };

        let Program::WithArgs { program, args } = editor_program(None, path) else {
            panic!("editor program must carry the path as an argument");
        };
        assert_eq!(program, fallback);
        assert_eq!(args, vec![path.display().to_string()]);

        let Program::WithArgs { program, args } = editor_program(Some("vim"), path) else {
            panic!("editor program must carry the path as an argument");
        };
        assert_eq!(program, "vim");
        assert_eq!(args, vec![path.display().to_string()]);

        // A configured editor may carry flags, and they must precede the path.
        let Program::WithArgs { program, args } = editor_program(Some("code -w"), path) else {
            panic!("editor program must carry the path as an argument");
        };
        assert_eq!(program, "code");
        assert_eq!(args, vec!["-w".to_owned(), path.display().to_string()]);

        let Program::WithArgs { program, .. } = editor_program(Some("   "), path) else {
            panic!("editor program must carry the path as an argument");
        };
        assert_eq!(program, fallback);
    }

    #[test]
    fn scroll_stays_inside_the_list_and_stalls_when_it_fits() {
        assert_eq!(clamp_scroll(-40.0, 600.0, 200.0), 0.0);
        assert_eq!(clamp_scroll(120.0, 600.0, 200.0), 120.0);
        assert_eq!(clamp_scroll(900.0, 600.0, 200.0), 400.0);
        // Content shorter than the viewport must never scroll.
        assert_eq!(clamp_scroll(50.0, 120.0, 400.0), 0.0);
    }

    #[test]
    fn wheel_and_pixel_scrolling_move_the_list_the_same_way() {
        assert_eq!(
            wheel_scroll_delta(MouseScrollDelta::LineDelta(0.0, -2.0), 26.0),
            52.0
        );
        assert_eq!(
            wheel_scroll_delta(MouseScrollDelta::LineDelta(0.0, 1.0), 26.0),
            -26.0
        );
        assert_eq!(
            wheel_scroll_delta(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -18.0)),
                26.0
            ),
            18.0
        );
    }

    #[test]
    fn embedded_pointer_coordinates_are_relative_to_the_owner_rect() {
        let rect = PhysicalRect {
            x: 220,
            y: 35,
            width: 400,
            height: 300,
        };
        assert_eq!(
            translated_pane_position(rect, PhysicalPosition::new(245.5, 80.25)),
            PhysicalPosition::new(25.5, 45.25)
        );
        // Pointer capture intentionally preserves coordinates outside the pane bounds.
        assert_eq!(
            translated_pane_position(rect, PhysicalPosition::new(700.0, 500.0)),
            PhysicalPosition::new(480.0, 465.0)
        );
    }

    #[test]
    fn msg_exposes_standard_vivido_and_vivida_layout_commands() {
        let standard = VividaOptions::try_parse_from([
            "vivida",
            "msg",
            "typing",
            "hello",
            "--window-id",
            "42",
        ])
        .unwrap();
        assert!(matches!(
            standard.command.as_ref(),
            Some(VividaCommand::Msg(options))
                if matches!(options.message, VividaMessage::Vivido(SocketMessage::Typing(_)))
        ));

        let plan =
            VividaOptions::try_parse_from(["vivida", "msg", "run-plan", "--file", "plan.json"])
                .unwrap();
        assert!(matches!(
            plan.command.as_ref(),
            Some(VividaCommand::Msg(options))
                if matches!(options.message, VividaMessage::Vivido(SocketMessage::RunPlan(_)))
        ));

        let layout = VividaOptions::try_parse_from(["vivida", "msg", "layout"]).unwrap();
        assert!(matches!(
            layout.command.as_ref(),
            Some(VividaCommand::Msg(options))
                if matches!(options.message, VividaMessage::Layout(_))
        ));

        let resolve = VividaOptions::try_parse_from([
            "vivida",
            "msg",
            "resolve-pane",
            "--from-window-id",
            "42",
            "--tab",
            "2",
            "--path",
            "left,down",
        ])
        .unwrap();
        assert!(matches!(
            resolve.command.as_ref(),
            Some(VividaCommand::Msg(options))
                if matches!(
                    options.message,
                    VividaMessage::ResolvePane(ResolvePaneOptions {
                        from_window_id: Some(42),
                        tab: Some(2),
                        ref path,
                        ..
                    }) if path == &[PaneDirection::Left, PaneDirection::Down]
                )
        ));

        let named = VividaOptions::try_parse_from([
            "vivida",
            "msg",
            "resolve-pane",
            "--workspace-name",
            "Project A",
            "--tab-name",
            "Logs",
            "--pane-id",
            "3",
        ])
        .unwrap();
        assert!(matches!(
            named.command.as_ref(),
            Some(VividaCommand::Msg(options))
                if matches!(
                    &options.message,
                    VividaMessage::ResolvePane(ResolvePaneOptions {
                        workspace_name: Some(workspace_name),
                        tab_name: Some(tab_name),
                        pane_id: Some(3),
                        ..
                    }) if workspace_name == "Project A" && tab_name == "Logs"
                )
        ));

        for command in ["rename-workspace", "rename-tab", "reset-tab-title"] {
            let mut arguments = vec!["vivida", "msg", command, "--workspace-name", "Project A"];
            if command != "rename-workspace" {
                arguments.extend(["--tab-name", "Logs"]);
            }
            if command != "reset-tab-title" {
                arguments.extend(["--name", "Server"]);
            }
            VividaOptions::try_parse_from(arguments).unwrap();
        }

        let activate =
            VividaOptions::try_parse_from(["vivida", "msg", "activate-pane", "--window-id", "42"])
                .unwrap();
        assert!(matches!(
            activate.command.as_ref(),
            Some(VividaCommand::Msg(options))
                if matches!(
                    options.message,
                    VividaMessage::ActivatePane(WindowTarget { window_id: 42 })
                )
        ));

        let list = VividaOptions::try_parse_from(["vivida", "list", "--all", "--json"]).unwrap();
        assert!(matches!(
            list.command,
            Some(VividaCommand::List(ListOptions {
                all: true,
                json: true
            }))
        ));
    }

    #[test]
    fn split_axis_uses_stable_snake_case_wire_values() {
        assert_eq!(
            serde_json::to_value(SplitAxis::Horizontal).unwrap(),
            "horizontal"
        );
        assert_eq!(
            serde_json::to_value(SplitAxis::Vertical).unwrap(),
            "vertical"
        );
    }

    #[test]
    fn directional_paths_navigate_deeply_nested_split_trees() {
        let mut tab = model::Tab::new(TabId(1), WindowId::from(10));
        tab.split(Axis::Horizontal, WindowId::from(20)).unwrap();
        tab.split(Axis::Vertical, WindowId::from(30)).unwrap();
        tab.focused_pane = PaneId(1);
        tab.split(Axis::Vertical, WindowId::from(40)).unwrap();
        let rects = compute_rects(
            &tab.root,
            PhysicalRect {
                x: 0,
                y: 0,
                width: 404,
                height: 404,
            },
            1.0,
        );

        assert_eq!(
            directional_neighbor(&tab, &rects, PaneId(1), PaneDirection::Right),
            Some(PaneId(2))
        );
        assert_eq!(
            directional_neighbor(&tab, &rects, PaneId(1), PaneDirection::Down),
            Some(PaneId(4))
        );
        let right = directional_neighbor(&tab, &rects, PaneId(1), PaneDirection::Right).unwrap();
        assert_eq!(
            directional_neighbor(&tab, &rects, right, PaneDirection::Down),
            Some(PaneId(3))
        );
        assert_eq!(
            directional_neighbor(&tab, &rects, PaneId(3), PaneDirection::Left),
            Some(PaneId(4))
        );
    }

    #[test]
    fn name_editor_replaces_selection_and_edits_unicode_by_character() {
        let mut editor = NameEditor::new(NameTarget::Workspace(WorkspaceId(1)), "Old Name".into());
        editor.insert("界a");
        assert_eq!(editor.text, "界a");
        editor.backspace();
        assert_eq!(editor.text, "界");
        editor.move_left();
        editor.delete();
        assert!(editor.text.is_empty());
    }

    #[test]
    fn inactive_tab_rename_action_stays_in_the_chrome_tab_strip() {
        let requested = PhysicalPosition::new(640.0, 28.0);
        let tab_anchor = name_context_anchor(
            NameTarget::Tab {
                workspace_id: WorkspaceId(1),
                tab_id: TabId(2),
            },
            requested,
        );
        assert_eq!(tab_anchor, PhysicalPosition::new(640.0, 0.0));
        assert_eq!(
            name_context_anchor(NameTarget::Workspace(WorkspaceId(1)), requested),
            requested
        );
    }

    #[test]
    fn native_name_menu_preserves_rename_and_tab_reset_order() {
        assert_eq!(
            name_context_labels(NameTarget::Workspace(WorkspaceId(1)), Locale::En),
            vec![Label::Rename.t(Locale::En)],
        );
        assert_eq!(
            name_context_labels(
                NameTarget::Tab {
                    workspace_id: WorkspaceId(1),
                    tab_id: TabId(2)
                },
                Locale::En,
            ),
            vec![Label::Rename.t(Locale::En), Label::Reset.t(Locale::En)],
        );
    }

    #[test]
    fn one_based_ordinals_are_checked_before_indexing() {
        assert_eq!(ordinal_index(1), Some(0));
        assert_eq!(ordinal_index(2), Some(1));
        assert_eq!(ordinal_index(0), None);
        assert_eq!(ordinal_index(u64::MAX), usize::try_from(u64::MAX - 1).ok());
    }
}
