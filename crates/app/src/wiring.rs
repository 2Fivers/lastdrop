//! Start-up and the main thread's event handlers: the glue between the threads, the Slint
//! windows, the tray icon and `lastdrop-core`'s models (ARCHITECTURE "Threads", "Messages between
//! threads").
//!
//! Event sources, all handled on the main thread:
//! - refresh results from [`crate::scheduler`] (via `slint::invoke_from_event_loop`);
//! - readout events from `lastdrop_win::readout` (hover, leave, click, right click, placement,
//!   system broadcasts; via `slint::invoke_from_event_loop`);
//! - tray icon input from `lastdrop_win::tray` (our own `NOTIFYICON_VERSION_4` icon: select, key
//!   select, context menu, hover-card popup open/close, re-created after an Explorer restart); the
//!   context menu is shown with `Tray::show_menu` and returns the chosen command id;
//! - the optional global hotkey (`lastdrop_win::hotkey`, R§10);
//! - the second-instance listener (`lastdrop_win::single_instance`: open the flyout);
//! - the settings-changed listener (`lastdrop_win::single_instance`): the dialog process
//!   ([`crate::dialog`]) wrote `settings.json` or the Meshy key ([`on_settings_changed`]);
//! - Slint callbacks of the flyout and the hover card (settings and about run in the dialog
//!   process, which [`open_dialog`] starts);
//! - the minute tick: a `slint::Timer` at the next local minute boundary + 250 ms (R§12), re-armed
//!   after every tick, resume and time change;
//! - the refresh timer: one `slint::Timer` for the scheduler's next wake-up;
//! - the heap release: one `slint::Timer` shortly after a settled refresh round, the flyout shown
//!   or a popup hidden ([`release_free_heap_soon`]).
//!
//! On each new reading and each minute tick: evaluate (`lastdrop_core::stats::evaluate`), then
//! build the readout model (handed to the readout thread as an `Arc`), the tray model (icon image +
//! tooltip), and — only while visible — the hover card and the flyout (F§1.4: "Hidden: no timers,
//! no redraws").
//!
//! Re-entrancy: Win32 callbacks (window procedures of the tray, the hotkey, the listener and the
//! subclassed Slint windows) never touch [`App`] directly; they defer with
//! `slint::Timer::single_shot(Duration::ZERO, …)`. Handlers take short `RefCell` borrows of the
//! state and release them before any Win32 or Slint call that could run another handler.
//!
//! In modules of their own: the flyout ([`open_flyout`]), the hover card ([`show_hover_card`]), and
//! the models as Slint's structs ([`set_flyout`]).

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use lastdrop_core::consts::{ADAPTIVE_IDLE_AFTER, MINUTE_TICK_OFFSET};
use lastdrop_core::flyout::CardAction;
use lastdrop_core::grammar::{Msg, Strings};
use lastdrop_core::model::{MeterKey, SourceKey};
use lastdrop_core::notify::NotificationModel;
use lastdrop_core::readout::{
    BuildContext, HoverAnchor, ReadoutForm, ReadoutModel, TrayModel, build_hover_card,
    build_readout, build_tray,
};
use lastdrop_core::refresh::{Activity, CredentialFingerprint, manual_allowed};
use lastdrop_core::settings::{Pause, ReadoutContent, Settings};
use lastdrop_win::backdrop::{Backdrop, PopupStyle};
use lastdrop_win::flyout_pos::{Anchor, MonitorInfo};
use lastdrop_win::geom::{Point, Rect};
use lastdrop_win::hotkey::HotkeyRegistration;
use lastdrop_win::placement::{HiddenReason, Placement};
use lastdrop_win::readout::{
    ReadoutConfig, ReadoutEvent, ReadoutHandle, SystemEvent, TaskbarTarget,
};
use lastdrop_win::render::RenderFactory;
use lastdrop_win::single_instance::{InstanceGuard, Listener};
use lastdrop_win::theme::ThemeInfo;
use lastdrop_win::tray::{MenuItem, NoticeIcon, Tray, TrayInput};
use lastdrop_win::{backdrop, single_instance};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, TimerMode};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
use windows::Win32::System::SystemServices::{
    HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
};
use windows::Win32::UI::HiDpi::GetDpiForSystem;

use crate::dialog::{Changes, DialogKind};
use crate::history::HistoryStore;
use crate::persist::Paths;
use crate::scheduler::{IdentityRead, Job, JobResult, Scheduler, WorkerIo};
use crate::settings_sync::{SettingsFile, TraySync};
use crate::state::{AppState, SourceRuntime};
use crate::writer::Writer;
use crate::{AppError, Args, bench, dialog, persist, ui};

use flyout::{
    connect_flyout, on_flyout_notice, readout_anchor, refresh_flyout_content, replace_open_flyout,
    resize_open_flyout,
};
use hover::place_hover_card;

mod convert;
mod flyout;
mod hover;

pub use convert::{
    bar_geom, card_data, glyph_data, meter_data, set_flyout, set_hover_card, set_theme,
    severity_glyph, spark_data, tone, tray_icon_image, wrapping,
};
pub(crate) use flyout::tray_anchor;
pub use flyout::{
    card_menu, flyout_content_height, hide_flyout, open_flyout, set_flyout_labels, toggle_flyout,
    toggle_in,
};
pub use hover::{hide_hover_card, hover_card_content_height, show_hover_card};

/// What `main` hands over.
pub struct Startup {
    /// Command-line flags.
    pub args: Args,
    /// The single-instance mutex, held for the app's lifetime.
    pub guard: InstanceGuard,
    /// Folders.
    pub paths: Paths,
    /// Loaded settings.
    pub settings: Settings,
    /// There was no settings file: the first run (accounts-spec §6).
    pub first_run: bool,
}

thread_local! {
    /// The running app, main thread only. Callbacks look it up instead of capturing an `Rc`, so
    /// shutdown can take it back.
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
    /// The next Slint window created is a popup (flyout, hover card): the winit attributes hook
    /// reads it. Slint creates the window adapter synchronously in `Component::new()`.
    static NEXT_WINDOW_IS_POPUP: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` with the app, if it is running. The `Rc` is cloned out first, so `f` may itself call
/// `with_app` (no `RefCell` borrow is held while it runs).
pub fn with_app(f: impl FnOnce(&App)) {
    let app = APP.with(|a| a.borrow().clone());
    if let Some(app) = app {
        f(&app);
    }
}

/// Runs `f` with the app on the next turn of the event loop (from window procedures, which must
/// not re-enter Slint synchronously).
pub fn defer(f: impl FnOnce(&App) + 'static) {
    slint::Timer::single_shot(Duration::ZERO, move || with_app(f));
}

/// Creates a Slint window with the popup attributes (flyout, hover card) or the default ones
/// (settings and about, in the dialog process).
pub(crate) fn create_window<T>(
    popup: bool,
    new: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, AppError> {
    NEXT_WINDOW_IS_POPUP.with(|p| p.set(popup));
    let made = new();
    NEXT_WINDOW_IS_POPUP.with(|p| p.set(false));
    Ok(made?)
}

/// Selects the Slint backend of both processes: winit with the software renderer. Windows made
/// with [`create_window`]`(true, …)` get the spike's popup attributes (not active, no taskbar
/// entry, no decorations, always on top, off-screen, acrylic, round corners); the others winit's
/// defaults.
pub(crate) fn select_backend() -> Result<(), AppError> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(|attrs| {
            use slint::winit_030::winit;
            use winit::platform::windows::{
                BackdropType, CornerPreference, WindowAttributesExtWindows,
            };
            if !NEXT_WINDOW_IS_POPUP.with(Cell::get) {
                return attrs;
            }
            attrs
                .with_active(false)
                .with_skip_taskbar(true)
                .with_decorations(false)
                .with_resizable(false)
                .with_window_level(winit::window::WindowLevel::AlwaysOnTop)
                .with_position(winit::dpi::PhysicalPosition::new(-32000, -32000))
                .with_system_backdrop(BackdropType::TransientWindow)
                .with_corner_preference(CornerPreference::Round)
        })
        .select()?;
    Ok(())
}

/// Runs the app until "Quit Lastdrop": DPI awareness (the manifest's per-monitor v2), dark menus,
/// theme and locale, history, the Slint backend (winit + software renderer, the spike's window
/// attributes: not active, no taskbar entry, no decorations, always on top, off-screen, acrylic,
/// round corners), the windows created hidden and kept alive, the tray icon, the readout thread,
/// the workers, the timers; then the event loop; then an orderly shutdown (tray icon removed,
/// readout and workers joined, history flushed).
pub fn run(startup: Startup) -> Result<(), AppError> {
    let Startup {
        args,
        guard,
        paths,
        settings,
        first_run,
    } = startup;
    let bench = args
        .bench
        .clone()
        .map(|out| Rc::new(bench::Bench::new(out)));
    if let Some(b) = &bench {
        b.phase("mainEntered");
    }

    // COM on the main thread (Direct2D/WIC for the tray icon, UISettings for the theme). winit
    // initializes OLE on the same apartment later; S_FALSE and a mode mismatch are fine.
    // SAFETY: called once on this thread before any COM object is created on it.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    backdrop::allow_dark_menus();

    let theme_data = crate::themes::load(&paths.themes, settings.theme.as_deref());
    log::info!("theme: {}", theme_data.name);
    let theme = lastdrop_win::theme::apply(lastdrop_win::theme::read(), &theme_data);
    let locale = lastdrop_win::locale::read(TimeZone::system());
    let ui_languages = lastdrop_win::locale::ui_languages();
    let now = Timestamp::now();
    // Every file write from here on goes through the writer thread, never the UI thread.
    let writer = Writer::start()?;
    let history = HistoryStore::open(&paths.history, now, writer.handle())?;
    let readout_enabled = settings.readout.enabled && !args.no_readout;
    let hotkey_setting = settings.hotkey.clone();
    let settings_sync = TraySync::new(
        SettingsFile::new(paths.settings.clone()),
        writer.handle(),
        &settings,
    );
    let mut state = AppState::new(settings, history, theme, locale, ui_languages);
    state.restore_saved(&persist::load_state(&paths.state), now);
    log::info!("strings: {}", state.strings.language());
    let strings = state.strings;
    let state = Rc::new(RefCell::new(state));

    // The Slint backend: winit with the software renderer. Popups get the spike's attributes.
    select_backend()?;

    let flyout = create_window(true, ui::Flyout::new)?;
    let hover_card = create_window(true, ui::HoverCard::new)?;
    set_theme(&flyout.global::<ui::Theme>(), &theme);
    set_theme(&hover_card.global::<ui::Theme>(), &theme);
    set_flyout_labels(&flyout, strings);
    connect_flyout(&flyout);
    hover_card.on_clicked(|| with_app(hide_hover_card));

    // The readout thread (its events come back through the event loop).
    let readout = ReadoutHandle::spawn(
        ReadoutConfig {
            enabled: readout_enabled,
            hover_delay: None,
            theme,
            target: TaskbarTarget::Primary,
        },
        Box::new(|event| {
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| on_readout_event(app, event));
            });
        }),
    )?;

    // The refresh workers.
    let scheduler = Scheduler::start(
        Arc::new(WorkerIo::new()),
        Arc::new(|result: JobResult| {
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| on_job_result(app, result));
            });
        }),
    )?;

    // The tray icon, drawn from the first evaluation (LOADING: the drop).
    let render = RenderFactory::new()?;
    let (tray_model, tray_dpi) = {
        let mut st = state.borrow_mut();
        st.evaluate(now);
        let st = &*st;
        let model = st.evaluation.as_ref().map(|eval| {
            let cx = BuildContext {
                text: st.text_context(now),
                settings: &st.settings,
            };
            build_tray(eval, &cx)
        });
        // SAFETY: GetDpiForSystem has no preconditions.
        (model, unsafe { GetDpiForSystem() })
    };
    let tray_model = tray_model.unwrap_or_else(|| TrayModel {
        icon: lastdrop_core::readout::TrayIcon::Drop,
        tooltip: "Lastdrop".to_owned(),
    });
    let image = tray_icon_image(&tray_model, tray_dpi, &theme, &render)?;
    let tray = Tray::create(
        &image,
        &tray_model.tooltip,
        Box::new(|input| defer(move |app| on_tray_input(app, input))),
    )?;
    if let Some(b) = &bench {
        b.phase("trayCreated");
    }

    let listener = guard.listen(Box::new(|| {
        defer(|app| {
            let anchor = tray_anchor(app);
            open_flyout(app, anchor, false);
        });
    }))?;
    // The dialog process says what it changed (settings.json, the Meshy key).
    let settings_listener = single_instance::listen_settings_changed(Box::new(|flags| {
        defer(move |app| on_settings_changed(app, Changes::from_wparam(flags)));
    }))?;

    let menu = {
        let st = state.borrow();
        TrayMenu::build(st.strings, &MenuState::of(&st.settings, Timestamp::now()))
    };
    let app = Rc::new(App {
        state,
        windows: Windows { flyout, hover_card },
        readout,
        secondary: RefCell::new(Vec::new()),
        scheduler,
        tray,
        menu: RefCell::new(menu),
        render,
        listener,
        settings_listener,
        hotkey: RefCell::new(None),
        args: args.clone(),
        paths,
        writer,
        settings_sync,
        rt: Runtime {
            bench: bench.clone(),
            theme_data: RefCell::new(theme_data),
            ..Runtime::default()
        },
    });
    *app.rt.last_tray.borrow_mut() = Some((tray_model, tray_dpi, theme));
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));

    if let Some(hotkey) = hotkey_setting {
        register_hotkey(&app, &hotkey);
    }
    crate::secondary::sync(&app);
    crate::updater::plan(&app);
    crate::updater::remove_used_installer_later();

    // Keep-alive windows: shown off-screen and inactive so winit creates them, then styled and
    // hidden with Win32 (F§1.1, R§8.1).
    app.windows.flyout.show()?;
    app.windows.hover_card.show()?;
    let open_on_start = !args.autostart && args.smoke.is_none() && args.bench.is_none();
    setup_popup(app.windows.flyout.as_weak(), false, open_on_start);
    setup_popup(app.windows.hover_card.as_weak(), true, false);

    // First evaluation, the readout model, the first refresh round and the timers.
    rebuild(&app, Timestamp::now());
    replan(&app);
    arm_minute_tick(&app);
    // The first run found more Claude Code or Codex folders than the default ones: the accounts
    // section lists them, and none is read before the user adds it (accounts-spec §6).
    if first_run && open_on_start && extra_folders_found() {
        // Written once, so the next start is not a first run and the window does not come back.
        save_settings(&app);
        open_dialog(&app, DialogKind::SettingsAccounts);
    }
    if let Some(after) = args.smoke {
        slint::Timer::single_shot(after, || {
            log::info!("smoke run finished");
            let _ = slint::quit_event_loop();
        });
    }
    if let Some(b) = &bench {
        bench::schedule(b.clone());
    }
    drop(app);

    slint::run_event_loop_until_quit()?;

    shutdown();
    Ok(())
}

/// Whether Claude Code or Codex has folders on this PC besides its default one (a listing of the
/// profile folder and a few `metadata` calls, start-up only).
fn extra_folders_found() -> bool {
    crate::settings_accounts::SERVICES.iter().any(|p| {
        lastdrop_providers::discover::candidates(
            *p,
            &lastdrop_providers::real::RealEnv,
            &lastdrop_providers::real::RealFs,
        )
        .iter()
        .any(|c| c.source != lastdrop_core::settings::SourceSettings::Default)
    })
}

/// The orderly shutdown after the event loop: windows hidden, hotkey unregistered, tray icon
/// removed (`NIM_DELETE` on drop), the second-instance and settings-changed listeners closed,
/// readout joined, queued refreshes dropped and running ones given `scheduler::SHUTDOWN_WAIT`.
fn shutdown() {
    let Some(app) = APP.with(|a| a.borrow_mut().take()) else {
        return;
    };
    if let Some(b) = &app.rt.bench {
        b.phase("exit");
        b.write(&app, false);
    }
    app.rt.minute.stop();
    app.rt.refresh.stop();
    if let Some(hotkey) = app.hotkey.borrow_mut().take() {
        hotkey.unregister();
    }
    crate::secondary::stop_all(&app);
    match Rc::try_unwrap(app) {
        Ok(app) => {
            let App {
                tray,
                readout,
                scheduler,
                windows,
                listener,
                settings_listener,
                writer,
                ..
            } = app;
            // The tray icon and the readout go first: a slow disk below must not leave them
            // on screen for a process that is ending.
            drop(tray);
            // A second launch from now on finds no listener and exits; it must not signal an
            // instance whose event loop has ended. Nor may the dialog process.
            drop(listener);
            drop(settings_listener);
            readout.shutdown();
            // Every queued write (history, settings, state) reaches the disk, within
            // `writer::SHUTDOWN_WAIT`, before the threads end.
            writer.shutdown();
            scheduler.shutdown();
            drop(windows);
        }
        Err(app) => {
            app.writer.shutdown();
            log::warn!("shutdown: the app is still referenced; threads end with the process");
        }
    }
    log::info!("stopped");
}

/// Styles a keep-alive popup once winit has created its window: DWM backdrop and corners, tool
/// window, then hidden (`backdrop::apply`); the flyout also gets the deactivation watch.
fn setup_popup<T: ComponentHandle + 'static>(weak: slint::Weak<T>, hover: bool, open_after: bool) {
    let spawned = slint::spawn_local(async move {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if let Err(e) = window.window().winit_window().await {
            log::error!("window not created: {e}");
            return;
        }
        let Some(hwnd) = hwnd_of_window(window.window()) else {
            log::error!("no Win32 window handle");
            return;
        };
        with_app(|app| {
            let theme = app.state.borrow().theme;
            let style = PopupStyle {
                backdrop: if theme.high_contrast.is_some() {
                    Backdrop::None
                } else {
                    Backdrop::Acrylic
                },
                round_corners: true,
                dark: theme.taskbar_dark,
                no_activate: hover,
            };
            if let Err(e) = backdrop::apply(hwnd, &style) {
                log::warn!("popup style: {e}");
            }
            let raw = hwnd.0 as isize;
            if hover {
                app.rt.hover_hwnd.set(raw);
                return;
            }
            app.rt.flyout_hwnd.set(raw);
            if let Err(e) = backdrop::watch(
                hwnd,
                Box::new(|notice| defer(move |app| on_flyout_notice(app, notice))),
            ) {
                log::warn!("flyout watch: {e}");
            }
            if let Some(b) = &app.rt.bench {
                bench::watch_paint(hwnd, b.clone());
                b.phase("windowPrecreatedHidden");
            }
            if open_after {
                let anchor = tray_anchor(app);
                open_flyout(app, anchor, false);
            }
        });
    });
    if let Err(e) = spawned {
        log::error!("cannot set up a window: {e}");
    }
}

/// The Win32 handle of a Slint window (winit backend).
pub(crate) fn hwnd_of_window(window: &slint::Window) -> Option<HWND> {
    let handle = window.window_handle();
    let raw = handle.window_handle().ok()?.as_raw();
    match raw {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut core::ffi::c_void)),
        _ => None,
    }
}

/// A stored window handle (0 = not created yet).
fn hwnd(raw: isize) -> Option<HWND> {
    (raw != 0).then_some(HWND(raw as *mut core::ffi::c_void))
}

/// The tray process's Slint windows, created hidden at start-up and kept alive (F§1.1: "open in a
/// few ms"). Settings and about are windows of the dialog process ([`crate::dialog`]).
pub struct Windows {
    /// The flyout.
    pub flyout: ui::Flyout,
    /// The hover card.
    pub hover_card: ui::HoverCard,
}

/// A tray menu command (R§10 context menu).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MenuCommand {
    /// Refresh now.
    Refresh,
    /// Pause updates ▸ For 1 hour.
    PauseHour,
    /// Pause updates ▸ Until I resume.
    PauseUntilResume,
    /// Resume updates (shown instead of Pause while paused).
    Resume,
    /// Taskbar readout ▸ Auto.
    ReadoutAuto,
    /// Taskbar readout ▸ Pinned meters… (opens settings at the pins, in the dialog process).
    ReadoutPinned,
    /// Taskbar readout ▸ Off.
    ReadoutOff,
    /// Usage history… (charts-spec §1; the dialog process).
    History,
    /// Settings… (the dialog process).
    Settings,
    /// About Lastdrop (required by Slint's licence; the dialog process).
    About,
    /// Quit Lastdrop.
    Quit,
}

/// What the tray menu reflects: pause state and the readout mode (check marks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MenuState {
    /// Updates are paused now: the menu offers "Resume updates" instead of "Pause updates ▸".
    pub paused: bool,
    /// The readout is on.
    pub readout_on: bool,
    /// The readout shows pinned meters (else auto).
    pub readout_pinned: bool,
}

impl MenuState {
    /// The menu state of `settings` at `now`.
    pub fn of(settings: &Settings, now: Timestamp) -> MenuState {
        MenuState {
            paused: settings.paused_at(now),
            readout_on: settings.readout.enabled,
            readout_pinned: matches!(settings.readout.content, ReadoutContent::Pinned(_)),
        }
    }
}

/// The tray context menu (Win32 popup menu through `lastdrop_win::tray::Tray::show_menu`, dark-mode
/// aware through `lastdrop_win::backdrop::allow_dark_menus`).
pub struct TrayMenu {
    /// The items handed to `Tray::show_menu`.
    pub items: Vec<MenuItem>,
    /// Item ids → commands.
    pub ids: Vec<(u32, MenuCommand)>,
}

impl TrayMenu {
    /// Builds the R§10 menu with localized labels (`Msg::Menu*`): **Refresh now** · **Pause
    /// updates** ▸ (for 1 hour / until I resume), or **Resume updates** while paused ·
    /// **Taskbar readout** ▸ (Auto / Pinned meters… / Off, the current one checked) ·
    /// **Settings…** · **About Lastdrop** · **Quit Lastdrop**.
    pub fn build(strings: &dyn Strings, state: &MenuState) -> TrayMenu {
        let mut ids = Vec::new();
        let mut command = |command: MenuCommand, msg: Msg, checked: bool| {
            let id = u32::try_from(ids.len() + 1).unwrap_or(u32::MAX);
            ids.push((id, command));
            MenuItem::Command {
                id,
                label: strings.template(msg).to_owned(),
                checked,
                enabled: true,
                default: false,
            }
        };
        let mut items = vec![command(MenuCommand::Refresh, Msg::MenuRefresh, false)];
        if state.paused {
            items.push(command(MenuCommand::Resume, Msg::MenuResume, false));
        } else {
            let hour = command(MenuCommand::PauseHour, Msg::MenuPauseHour, false);
            let until = command(
                MenuCommand::PauseUntilResume,
                Msg::MenuPauseUntilResume,
                false,
            );
            items.push(MenuItem::Submenu {
                label: strings.template(Msg::MenuPause).to_owned(),
                items: vec![hour, until],
            });
        }
        let auto = command(
            MenuCommand::ReadoutAuto,
            Msg::MenuReadoutAuto,
            state.readout_on && !state.readout_pinned,
        );
        let pinned = command(
            MenuCommand::ReadoutPinned,
            Msg::MenuReadoutPinned,
            state.readout_on && state.readout_pinned,
        );
        let off = command(
            MenuCommand::ReadoutOff,
            Msg::MenuReadoutOff,
            !state.readout_on,
        );
        items.push(MenuItem::Submenu {
            label: strings.template(Msg::MenuReadout).to_owned(),
            items: vec![auto, pinned, off],
        });
        items.push(MenuItem::Separator);
        items.push(command(MenuCommand::History, Msg::MenuHistory, false));
        items.push(command(MenuCommand::Settings, Msg::MenuSettings, false));
        items.push(command(MenuCommand::About, Msg::MenuAbout, false));
        items.push(MenuItem::Separator);
        items.push(command(MenuCommand::Quit, Msg::MenuQuit, false));
        TrayMenu { items, ids }
    }

    /// The command of a menu event's id.
    pub fn command(&self, id: u32) -> Option<MenuCommand> {
        self.ids.iter().find(|(i, _)| *i == id).map(|(_, c)| *c)
    }
}

/// What one flyout card's actions refer to (the card index → source, message action, pins).
#[derive(Clone, Debug, PartialEq)]
pub struct CardRef {
    /// The card's source.
    pub source: SourceKey,
    /// The message line's link action.
    pub action: Option<CardAction>,
    /// The meters of the card's "Show in taskbar readout ▸" checklist, in order.
    pub pins: Vec<MeterKey>,
}

/// The per-card menu data (F§9 card menu) that the flyout model does not carry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CardMenu {
    /// `Refresh Claude`.
    pub refresh_label: String,
    /// The service has a usage page.
    pub has_usage_page: bool,
    /// `(meter name, pinned)` for every meter of the card.
    pub pins: Vec<(String, bool)>,
}

/// Main-thread runtime bookkeeping besides [`AppState`].
#[derive(Default)]
pub struct Runtime {
    /// Updates (updates-spec): what is known, the daily check, and whether a check runs. The
    /// version a notification announced is in [`AppState::update_announced`] (state file).
    pub update: RefCell<crate::updater::UpdateState>,
    /// See [`Runtime::update`].
    pub update_timer: slint::Timer,
    /// See [`Runtime::update`].
    pub update_checking: Cell<bool>,
    /// Settings ▸ Check now waits for the answer of the check that runs (or runs next).
    pub update_asked: Cell<bool>,
    /// The Lastdrop theme of the settings (themes-spec), applied over Windows' theme.
    pub theme_data: RefCell<lastdrop_core::theme::Theme>,
    /// The flyout's `HWND` (0 until winit created it).
    pub flyout_hwnd: Cell<isize>,
    /// The hover card's `HWND`.
    pub hover_hwnd: Cell<isize>,
    /// Where the open flyout is (device px), for bottom-anchored resizes.
    pub flyout_rect: Cell<Option<Rect>>,
    /// The monitor the open flyout is on.
    pub flyout_monitor: Cell<Option<MonitorInfo>>,
    /// The visible hover card: what it shows and the rect it is centred on.
    pub hover: Cell<Option<(HoverAnchor, Rect)>>,
    /// The readout's slot on screen (flyout anchor for readout clicks).
    pub readout_rect: Cell<Option<Rect>>,
    /// The readout's slot while it floats over the work area (no room on the taskbar): the
    /// flyout keeps clear of it (`flyout_pos::flyout_max_height`).
    pub readout_floating: Cell<Option<Rect>>,
    /// What the open flyout was placed at, for resizes.
    pub flyout_anchor: Cell<Option<Anchor>>,
    /// The last readout model (its compact row, R§8.2 rows).
    pub last_readout: RefCell<Option<Arc<ReadoutModel>>>,
    /// The tray model, DPI and theme the current icon was drawn for.
    pub last_tray: RefCell<Option<(TrayModel, u32, ThemeInfo)>>,
    /// The cards the flyout shows.
    pub cards: RefCell<Vec<CardRef>>,
    /// The card to focus when the flyout opens by a click (sign-in, R§10).
    pub focus_card: Cell<Option<usize>>,
    /// Sources of a running manual refresh (the refresh button shows progress, F§3).
    pub manual: RefCell<BTreeSet<SourceKey>>,
    /// The minute tick (R§12).
    pub minute: slint::Timer,
    /// The scheduler's next wake-up.
    pub refresh: slint::Timer,
    /// While a menu of our own has the foreground, polls whether the user left the flyout.
    pub foreground: slint::Timer,
    /// Clears the flyout's live-region announcement.
    pub announce: slint::Timer,
    /// xorshift state for the reset jitter (R§3.9).
    pub rng: Cell<u64>,
    /// The local date history files were last compacted.
    pub last_compact: Cell<Option<jiff::civil::Date>>,
    /// Whether the user was idle when the refresh was last planned ([`user_idle`]); the minute
    /// tick replans when that changes.
    pub planned_idle: Cell<bool>,
    /// Gives the heaps' free blocks back once a burst of activity is over
    /// ([`release_free_heap_soon`]).
    pub heap_release: slint::Timer,
    /// `--bench`.
    pub bench: Option<Rc<bench::Bench>>,
}

/// Everything the handlers need, shared by the closures of the event loop (main thread only).
pub struct App {
    /// The state.
    pub state: Rc<RefCell<AppState>>,
    /// The windows.
    pub windows: Windows,
    /// The readout thread.
    pub readout: ReadoutHandle,
    /// The readouts on the secondary taskbars (every-taskbar-spec), main thread only.
    pub secondary: RefCell<Vec<crate::secondary::SecondaryReadout>>,
    /// The refresh workers.
    pub scheduler: Scheduler,
    /// The tray icon (dropping it removes it: `NIM_DELETE`); input arrives as [`TrayInput`].
    pub tray: Tray,
    /// The tray menu ids of the menu shown last.
    pub menu: RefCell<TrayMenu>,
    /// Direct2D/DirectWrite/WIC of the main thread (tray icon images).
    pub render: RenderFactory,
    /// The second-instance listener.
    pub listener: Listener,
    /// The settings-changed listener (the dialog process wrote settings or the Meshy key).
    pub settings_listener: Listener,
    /// The global hotkey, when set in settings (R§10).
    pub hotkey: RefCell<Option<HotkeyRegistration>>,
    /// Command-line flags.
    pub args: Args,
    /// Folders.
    pub paths: Paths,
    /// The file writer thread: history, settings and state writes, in queue order.
    pub writer: Writer,
    /// This process's side of the settings write coordination (settings-spec §6).
    pub settings_sync: TraySync,
    /// Runtime bookkeeping.
    pub rt: Runtime,
}

impl App {
    /// The readout is allowed in this run (`--no-readout` forbids it).
    pub fn readout_allowed(&self, settings: &Settings) -> bool {
        settings.readout.enabled && !self.args.no_readout
    }

    /// A uniform value in `[0, 1)` for the reset jitter.
    fn jitter_unit(&self) -> f64 {
        let mut x = self.rt.rng.get();
        if x == 0 {
            x = Timestamp::now().as_nanosecond().unsigned_abs() as u64 | 1;
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rt.rng.set(x);
        (x >> 11) as f64 / (1u64 << 53) as f64
    }
}

// ---- Refreshes ------------------------------------------------------------------------------------

/// A refresh result arrived: apply it, record history, rebuild the models, re-plan the timer.
/// The last result of a round (no job running or queued) also gives the heaps' free blocks back.
pub fn on_job_result(app: &App, result: JobResult) {
    let source = result.source.clone();
    app.rt.manual.borrow_mut().remove(&source);
    {
        let mut st = app.state.borrow_mut();
        st.apply_result(result);
        st.refreshing = !app.rt.manual.borrow().is_empty();
    }
    rebuild(app, Timestamp::now());
    replan(app);
    let settled = !app
        .state
        .borrow()
        .sources
        .values()
        .any(|s| s.refresh.in_flight);
    if settled {
        release_free_heap_soon(app);
    }
}

/// How long the heaps' free blocks wait after a settled refresh round, the flyout shown or a popup
/// hidden: past the first frame, so a burst (a round ending as the flyout opens) ends in one call.
const HEAP_RELEASE_DELAY: Duration = Duration::from_secs(1);

/// Gives the heaps' free blocks back [`HEAP_RELEASE_DELAY`] from now ([`release_free_heap`]);
/// calling it again before then moves the call, so there is one per burst.
fn release_free_heap_soon(app: &App) {
    app.rt
        .heap_release
        .start(TimerMode::SingleShot, HEAP_RELEASE_DELAY, release_free_heap);
}

/// Decommits the free blocks the heaps keep committed (`HeapOptimizeResources`, every heap of the
/// process; a real decommit, not a working-set trim). Start-up's fetches and parsing leave about
/// 1.4 MB of free blocks committed and the flyout's first frame a little more; giving back what
/// it can (about 0.6 MB, measured 2026-10-16) keeps the tray process under its 10 MB budget
/// (ARCHITECTURE "Processes"). One call per settled refresh round, flyout shown or popup hidden:
/// cheap.
fn release_free_heap() {
    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    // SAFETY: no heap handle means every heap of the process; `info` is a properly laid out
    // HEAP_OPTIMIZE_RESOURCES_INFORMATION of the size passed and outlives the call.
    let result = unsafe {
        HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some((&raw const info).cast()),
            size_of::<HEAP_OPTIMIZE_RESOURCES_INFORMATION>(),
        )
    };
    if let Err(e) = result {
        log::debug!("HeapOptimizeResources failed: {e}");
    }
}

/// The user is idle for the adaptive refresh ("slower when idle"): no keyboard or mouse input
/// for [`ADAPTIVE_IDLE_AFTER`]. Unknown counts as not idle.
fn user_idle() -> bool {
    lastdrop_win::idle::since_last_input().is_some_and(|d| d >= ADAPTIVE_IDLE_AFTER)
}

/// Marks `source` as being read and gives the job that reads it.
fn start_job(
    key: &SourceKey,
    source: &mut SourceRuntime,
    manual: bool,
    probe: Option<CredentialFingerprint>,
    identity: IdentityRead,
) -> Job {
    source.refresh.in_flight = true;
    Job {
        source: key.clone(),
        provider: source.provider.clone(),
        account: source.source.clone(),
        manual,
        probe,
        identity,
    }
}

/// Asks the scheduler what is due, submits the jobs, records `next_try` per source and arms the
/// refresh timer for the next wake-up.
pub fn replan(app: &App) {
    let now = Timestamp::now();
    let idle = user_idle();
    app.rt.planned_idle.set(idle);
    let plan = {
        let st = app.state.borrow();
        let activity = Activity {
            flyout_open: st.flyout.open,
            user_idle: idle,
        };
        crate::scheduler::plan(&st, now, activity, &mut || app.jitter_unit())
    };
    let mut jobs = Vec::new();
    {
        let mut st = app.state.borrow_mut();
        for (key, source) in st.sources.iter_mut() {
            source.status.next_try = plan.next_try.get(key).copied();
        }
        for key in &plan.due {
            if let Some(source) = st.sources.get_mut(key) {
                let identity = crate::state::identity_read_for(source, now);
                jobs.push(start_job(key, source, false, None, identity));
            }
        }
        for key in &plan.probes {
            if let Some(source) = st.sources.get_mut(key) {
                let identity = crate::state::identity_read_for(source, now);
                let probe = source.refresh.auth_stopped.clone();
                jobs.push(start_job(key, source, false, probe, identity));
            }
        }
        for key in &plan.identity_checks {
            if let Some(source) = st.sources.get_mut(key) {
                jobs.push(start_job(key, source, false, None, IdentityRead::Only));
            }
        }
    }
    for job in jobs {
        app.scheduler.submit(job);
    }
    match plan.next_wake {
        Some(at) => {
            let delay = Duration::try_from(at.duration_since(Timestamp::now()))
                .unwrap_or(Duration::ZERO)
                .max(Duration::from_millis(250));
            app.rt
                .refresh
                .start(TimerMode::SingleShot, delay, || with_app(replan));
        }
        None => app.rt.refresh.stop(),
    }
}

/// "Refresh now", F5, the refresh button, `Retry` and the card menu (F§3): every source (or only
/// `only`) whose provider allows it now (`refresh::manual_allowed`: minimum interval and back-off;
/// a source that cannot be refreshed yet keeps its timer).
pub fn refresh_now(app: &App, only: Option<&SourceKey>) {
    let now = Timestamp::now();
    let mut jobs = Vec::new();
    {
        let mut st = app.state.borrow_mut();
        for (key, source) in st.sources.iter_mut() {
            if only.is_some_and(|o| o != key) {
                continue;
            }
            // A duplicate is read through the account it duplicates (accounts-spec §3).
            if source.duplicate_of.is_some()
                || !manual_allowed(&source.refresh, now, source.provider.min_interval())
            {
                continue;
            }
            let identity = crate::state::identity_read_for(source, now);
            jobs.push(start_job(key, source, true, None, identity));
        }
        if !jobs.is_empty() {
            st.refreshing = true;
        }
    }
    if jobs.is_empty() {
        return;
    }
    for job in jobs {
        app.rt.manual.borrow_mut().insert(job.source.clone());
        app.scheduler.submit(job);
    }
    rebuild(app, now);
}

// ---- Minute tick ------------------------------------------------------------------------------------

/// Arms the minute tick for the next local minute boundary + 250 ms (R§12).
fn arm_minute_tick(app: &App) {
    let now = Timestamp::now();
    let tz = app.state.borrow().locale.tz.clone();
    let at = next_minute_tick(now, &tz);
    let delay = Duration::try_from(at.duration_since(now)).unwrap_or(Duration::from_secs(60));
    app.rt
        .minute
        .start(TimerMode::SingleShot, delay, || with_app(on_minute_tick));
}

/// The minute tick (R§12): recompute `N` and severities (a WARNING can turn CRITICAL by runway
/// between readings), then freshness, then redraw; trim history memory; re-arm. Also replans
/// when the user went idle or came back since the last plan, so the adaptive interval follows
/// within a minute without a wake-up of its own (an idle wait can be up to 30 minutes).
pub fn on_minute_tick(app: &App) {
    let now = Timestamp::now();
    let mut pause_ended = false;
    {
        let mut st = app.state.borrow_mut();
        if st.settings.pause.is_some() && !st.settings.paused_at(now) {
            st.settings.pause = None;
            pause_ended = true;
        }
        st.history.trim_memory(now);
        let today = now.to_zoned_datetime(st.locale.tz.clone()).date();
        if app.rt.last_compact.get() != Some(today) {
            app.rt.last_compact.set(Some(today));
            // Queued behind the appends so far; the writer thread runs it.
            st.history.compact(now);
        }
    }
    if pause_ended {
        save_settings(app);
    }
    if pause_ended || user_idle() != app.rt.planned_idle.get() {
        replan(app);
    }
    rebuild(app, now);
    arm_minute_tick(app);
}

/// The next minute tick: the next local minute boundary after `now` in `tz`, plus
/// `MINUTE_TICK_OFFSET` (250 ms) (R§12).
pub fn next_minute_tick(now: Timestamp, tz: &TimeZone) -> Timestamp {
    let zoned = now.to_zoned_datetime(tz.clone());
    let into_minute = SignedDuration::new(i64::from(zoned.second()), zoned.subsec_nanosecond());
    let offset = SignedDuration::try_from(MINUTE_TICK_OFFSET).unwrap_or(SignedDuration::ZERO);
    now.checked_sub(into_minute)
        .and_then(|t| t.checked_add(SignedDuration::from_secs(60)))
        .and_then(|t| t.checked_add(offset))
        .unwrap_or(now)
}

// ---- Readout and tray input ---------------------------------------------------------------------

/// A readout event (R§10): hover → hover card after the delay; leave → hide (100 ms grace);
/// click → toggle the flyout (sign-in card focused when a service needs sign-in); UIA invoke →
/// open as a keyboard open; right click → the context menu at the point; placement → remember
/// form/rows/monitor/edge, re-render the tray icon if the DPI changed, rebuild; system → theme
/// (read once, then `ReadoutHandle::set_theme`, tray icon, Slint `Theme` globals), locale,
/// re-arm the minute tick.
pub fn on_readout_event(app: &App, event: ReadoutEvent) {
    match event {
        ReadoutEvent::Hover { rect } => show_hover_card(app, HoverAnchor::Readout, rect),
        ReadoutEvent::Leave => hide_hover_card(app),
        ReadoutEvent::Click => {
            hide_hover_card(app);
            let anchor = readout_anchor(app);
            toggle_flyout(app, anchor, false);
        }
        ReadoutEvent::Invoked => {
            hide_hover_card(app);
            let anchor = readout_anchor(app);
            open_flyout(app, anchor, true);
        }
        ReadoutEvent::RightClick { pt } => {
            hide_hover_card(app);
            show_tray_menu(app, pt);
        }
        ReadoutEvent::PlacementChanged {
            placement,
            form,
            monitor,
            taskbar,
            edge,
        } => {
            if placement == Placement::Hidden(HiddenReason::FullScreen) {
                // The card is topmost too, and a pointer at rest on the tray icon would keep it
                // over the game or film.
                hide_hover_card(app);
            }
            app.rt.readout_rect.set(match placement {
                Placement::Docked { rect, .. } | Placement::Floating { rect, .. } => Some(rect),
                Placement::Hidden(_) => None,
            });
            let floating = match placement {
                Placement::Floating { rect, .. } => Some(rect),
                Placement::Docked { .. } | Placement::Hidden(_) => None,
            };
            let floating_changed = app.rt.readout_floating.replace(floating) != floating;
            {
                let mut st = app.state.borrow_mut();
                let rows = shown_rows(&st, app.rt.last_readout.borrow().as_deref(), form);
                st.readout = crate::state::ReadoutState {
                    form,
                    rows,
                    monitor: Some(monitor),
                    taskbar,
                    edge,
                };
            }
            // A readout that starts (or stops) floating while the flyout is open moves the edge
            // the flyout keeps clear of it (F§1.2, F§1.3).
            if floating_changed {
                replace_open_flyout(app);
            }
            update_tray(app, false);
        }
        ReadoutEvent::System(system) => on_system_event(app, system),
    }
}

/// The rows the readout draws in `form` (the compact form shows one, hidden none), for the
/// hover card (R§8.2).
fn shown_rows(st: &AppState, model: Option<&ReadoutModel>, form: ReadoutForm) -> Vec<MeterKey> {
    match (form, model) {
        (ReadoutForm::Hidden, _) => Vec::new(),
        (ReadoutForm::Compact, Some(m)) => m
            .rows
            .get(m.compact_row)
            .map(|r| vec![r.key.clone()])
            .unwrap_or_default(),
        (_, Some(m)) => m.rows.iter().map(|r| r.key.clone()).collect(),
        (_, None) => st
            .evaluation
            .as_ref()
            .map(|e| e.readout_rows.clone())
            .unwrap_or_default(),
    }
}

/// System broadcasts seen by the readout thread.
fn on_system_event(app: &App, event: SystemEvent) {
    match event {
        SystemEvent::Theme(_) => apply_theme(app),
        SystemEvent::Locale => {
            let tz = TimeZone::system();
            let strings = {
                let mut st = app.state.borrow_mut();
                st.locale = lastdrop_win::locale::read(tz);
                st.set_ui_languages(lastdrop_win::locale::ui_languages());
                st.strings
            };
            set_flyout_labels(&app.windows.flyout, strings);
            rebuild(app, Timestamp::now());
        }
        SystemEvent::TimeChanged => {
            let tz = TimeZone::system();
            app.state.borrow_mut().locale.tz = tz;
            rebuild(app, Timestamp::now());
            arm_minute_tick(app);
        }
        SystemEvent::Resumed => {
            rebuild(app, Timestamp::now());
            arm_minute_tick(app);
            replan(app);
        }
        SystemEvent::Taskbars => crate::secondary::sync(app),
    }
}

/// Re-reads the theme once and hands the same value to the readout, the tray icon, the popups
/// and their DWM attributes, so they cannot disagree.
///
/// One switch of light/dark, accent or contrast arrives as several messages (`WM_SETTINGCHANGE`
/// "ImmersiveColorSet", `WM_DWMCOLORIZATIONCOLORCHANGED`, `WM_THEMECHANGED`, `WM_SYSCOLORCHANGE`,
/// to the readout's host window and to each popup): only the first that finds a different theme
/// applies it, the rest change nothing and return here.
fn apply_theme(app: &App) {
    let theme =
        lastdrop_win::theme::apply(lastdrop_win::theme::read(), &app.rt.theme_data.borrow());
    if app.state.borrow().theme == theme {
        return;
    }
    app.state.borrow_mut().theme = theme;
    app.readout.set_theme(theme);
    crate::secondary::set_theme(app, theme);
    set_theme(&app.windows.flyout.global::<ui::Theme>(), &theme);
    set_theme(&app.windows.hover_card.global::<ui::Theme>(), &theme);
    let backdrop_kind = if theme.high_contrast.is_some() {
        Backdrop::None
    } else {
        Backdrop::Acrylic
    };
    for raw in [app.rt.flyout_hwnd.get(), app.rt.hover_hwnd.get()] {
        if let Some(h) = hwnd(raw)
            && let Err(e) = backdrop::set_theme(h, theme.taskbar_dark, backdrop_kind)
        {
            log::warn!("popup theme: {e}");
        }
    }
    update_tray(app, true);
    rebuild(app, Timestamp::now());
}

/// Tray icon input (R§10): `PopupOpen`/`PopupClose` → hover card (`HoverAnchor::TrayIcon`);
/// `Select` → toggle the flyout (300 ms debounce after a deactivation hide, F§1.4); `KeySelect` →
/// open with focus on the first card; `ContextMenu` → `Tray::show_menu` at the point, then
/// [`on_menu_command`]; `Recreated` → re-render and re-apply the icon (the DPI may have changed);
/// `NotificationClicked` → open the flyout (N§4).
pub fn on_tray_input(app: &App, input: TrayInput) {
    match input {
        TrayInput::PopupOpen { pt } => {
            let rect = app.tray.icon_rect().unwrap_or(Rect {
                left: pt.x,
                top: pt.y,
                right: pt.x + 1,
                bottom: pt.y + 1,
            });
            let readout_visible = app.state.borrow().readout.form != ReadoutForm::Hidden;
            show_hover_card(app, HoverAnchor::TrayIcon { readout_visible }, rect);
        }
        TrayInput::PopupClose => hide_hover_card(app),
        TrayInput::Select => {
            hide_hover_card(app);
            let anchor = tray_anchor(app);
            toggle_flyout(app, anchor, false);
        }
        TrayInput::KeySelect => {
            hide_hover_card(app);
            let anchor = tray_anchor(app);
            open_flyout(app, anchor, true);
        }
        TrayInput::ContextMenu { pt } => {
            hide_hover_card(app);
            show_tray_menu(app, pt);
        }
        TrayInput::Recreated => update_tray(app, true),
        TrayInput::NotificationClicked => {
            hide_hover_card(app);
            let anchor = tray_anchor(app);
            open_flyout(app, anchor, false);
        }
    }
}

/// Shows the R§10 context menu at `pt` and runs the chosen command.
pub(crate) fn show_tray_menu(app: &App, pt: Point) {
    let menu = {
        let st = app.state.borrow();
        TrayMenu::build(st.strings, &MenuState::of(&st.settings, Timestamp::now()))
    };
    let items = menu.items.clone();
    *app.menu.borrow_mut() = menu;
    let chosen = app.tray.show_menu(pt, &items);
    let command = chosen.and_then(|id| app.menu.borrow().command(id));
    if let Some(command) = command {
        on_menu_command(app, command);
    }
}

/// A tray menu command.
pub fn on_menu_command(app: &App, command: MenuCommand) {
    let now = Timestamp::now();
    match command {
        MenuCommand::Refresh => refresh_now(app, None),
        MenuCommand::PauseHour | MenuCommand::PauseUntilResume => {
            let until = (command == MenuCommand::PauseHour)
                .then(|| now.checked_add(SignedDuration::from_hours(1)).ok())
                .flatten();
            app.state.borrow_mut().settings.pause = Some(Pause { until });
            save_settings(app);
            rebuild(app, now);
            replan(app);
        }
        MenuCommand::Resume => resume(app),
        MenuCommand::ReadoutAuto | MenuCommand::ReadoutOff => {
            let enabled = command == MenuCommand::ReadoutAuto;
            let allowed = {
                let mut st = app.state.borrow_mut();
                st.settings.readout.enabled = enabled;
                if enabled {
                    st.settings.readout.content = ReadoutContent::Auto;
                }
                app.readout_allowed(&st.settings)
            };
            app.readout.set_enabled(allowed);
            crate::secondary::sync(app);
            save_settings(app);
            rebuild(app, now);
        }
        MenuCommand::ReadoutPinned => open_dialog(app, DialogKind::SettingsPins),
        MenuCommand::History => open_dialog(app, DialogKind::History(None)),
        MenuCommand::Settings => open_dialog(app, DialogKind::Settings),
        MenuCommand::About => open_dialog(app, DialogKind::About),
        MenuCommand::Quit => quit(app),
    }
}

/// Quits: the popups hidden, then the event loop ends and `shutdown` runs (menu "Quit", and the
/// installer replacing `lastdrop.exe`, updates-spec §2).
pub fn quit(app: &App) {
    hide_flyout(app, false);
    hide_hover_card(app);
    let _ = slint::quit_event_loop();
}

/// Ends a pause (menu "Resume updates", the message line's and the footer's `Resume`).
fn resume(app: &App) {
    app.state.borrow_mut().settings.pause = None;
    save_settings(app);
    rebuild(app, Timestamp::now());
    replan(app);
}

/// Saves what this process changed in its settings since its last save: the writer thread
/// applies it onto `settings.json` as it is when the job runs, under the settings lock
/// (settings-spec §6; failures are logged there).
pub fn save_settings(app: &App) {
    app.settings_sync.save(&app.state.borrow().settings);
}

/// Registers the global hotkey (R§10); a failure is logged (the dialog process tested the
/// combination before saving it, so this fails only when another program took it since).
pub fn register_hotkey(app: &App, hotkey: &lastdrop_core::settings::Hotkey) -> Option<String> {
    if let Some(old) = app.hotkey.borrow_mut().take() {
        old.unregister();
    }
    let registered = lastdrop_win::hotkey::register(
        hotkey,
        Box::new(|| {
            defer(|app| {
                let anchor = tray_anchor(app);
                toggle_flyout(app, anchor, true);
            });
        }),
    );
    match registered {
        Ok(registration) => {
            *app.hotkey.borrow_mut() = Some(registration);
            None
        }
        Err(e) => {
            log::warn!("hotkey: {e}");
            Some(e.to_string())
        }
    }
}

/// Settings and About (R§10): starts the dialog process ([`dialog::spawn`]; a dialog process
/// that runs already opens the dialog or brings it to the front), then hides the flyout. In that
/// order: while the flyout (or the tray menu's window) is still in front this process holds the
/// foreground right it passes on to the dialog.
pub fn open_dialog(app: &App, kind: DialogKind) {
    if let Err(e) = dialog::spawn(kind) {
        log::error!("cannot start the dialog process ({}): {e}", kind.flag());
    }
    hide_flyout(app, false);
}

/// The dialog process changed something (already deferred to the event loop):
/// - `settings`: re-read `settings.json` once every writer job queued so far is done — a barrier
///   job, whose read comes back to [`on_settings_written`]; nothing here waits for the writer
///   (settings-spec §6). The file is not saved again here (it is the dialog's write).
/// - an API key (Meshy, OpenCode Go, a described service): lift that service's sign-in stop
///   ([`crate::state::lift_sign_in_stop`]) and re-plan; the other's back-off stays.
pub fn on_settings_changed(app: &App, changes: Changes) {
    log::info!("the dialog process changed {changes:?}");
    if changes.quit {
        log::info!("the installer asks to quit");
        quit(app);
        return;
    }
    if changes.check_updates {
        crate::updater::check(app, true);
    }
    if changes.settings {
        let current = app.state.borrow().settings.clone();
        app.settings_sync.barrier(&current, |token, read| {
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| on_settings_written(app, token, read));
            });
        });
    }
    for provider in changes.keys() {
        crate::state::lift_sign_in_stop(&mut app.state.borrow_mut().sources, provider);
    }
    rebuild(app, Timestamp::now());
    replan(app);
}

/// The barrier queued for the dialog's write was reached and read the file: apply it, with this
/// process's changes since the barrier rebased onto it ([`TraySync::reload`]): hotkey
/// re-registered when it changed, providers and sources rebuilt, readout on or off, models
/// rebuilt, refreshes re-planned. A missing or broken file is ignored; a barrier a
/// later one superseded does nothing (the later one's read follows).
fn on_settings_written(app: &App, token: u64, read: crate::settings_sync::BarrierRead) {
    let current = app.state.borrow().settings.clone();
    let Some(settings) = app.settings_sync.reload(token, &current, read) else {
        return;
    };
    apply_reloaded(app, &current, settings);
    rebuild(app, Timestamp::now());
    replan(app);
}

/// Applies settings the dialog process saved: hotkey (when it changed), state, readout.
fn apply_reloaded(app: &App, previous: &Settings, settings: Settings) {
    if settings.hotkey != previous.hotkey {
        match &settings.hotkey {
            Some(hotkey) => {
                // A failure is logged there.
                let _ = register_hotkey(app, hotkey);
            }
            None => {
                if let Some(old) = app.hotkey.borrow_mut().take() {
                    old.unregister();
                }
            }
        }
    }
    let allowed = app.readout_allowed(&settings);
    let strings = {
        let mut st = app.state.borrow_mut();
        st.apply_settings(settings);
        st.strings
    };
    // The language may have changed; the models follow with the next rebuild.
    set_flyout_labels(&app.windows.flyout, strings);
    app.readout.set_enabled(allowed);
    crate::secondary::sync(app);
    crate::updater::plan(app);
    // The theme, or its file, may have changed (Theme Studio saves, then applies).
    let theme_data = {
        let st = app.state.borrow();
        crate::themes::load(&app.paths.themes, st.settings.theme.as_deref())
    };
    if *app.rt.theme_data.borrow() != theme_data {
        log::info!("theme: {}", theme_data.name);
        *app.rt.theme_data.borrow_mut() = theme_data;
        apply_theme(app);
    }
}

// ---- Models → windows -----------------------------------------------------------------------------

/// Evaluates at `now` and pushes every model: readout (`Arc` to the readout thread), tray icon
/// image and tooltip (only when changed), hover card and flyout (only while visible).
pub fn rebuild(app: &App, now: Timestamp) {
    // Evaluate exactly once per pass: the evaluation's live changes (R§11 announcements, F§10,
    // window resets for notifications, N§1) are consumed by the surfaces built from it.
    let (readout, notification) = {
        let mut st = app.state.borrow_mut();
        st.evaluate(now);
        let notification = st.take_notification(now);
        // A meter seen for the first time, and what notifications announced, are remembered
        // across restarts (state file).
        if let Some(bytes) = st.state_to_save() {
            app.writer
                .handle()
                .replace(app.paths.state.clone(), bytes, "state");
        }
        let st = &*st;
        let Some(eval) = st.evaluation.as_ref() else {
            return;
        };
        let cx = BuildContext {
            text: st.text_context(now),
            settings: &st.settings,
        };
        (Arc::new(build_readout(eval, &cx)), notification)
    };
    let (flyout_open, hover) = {
        let mut st = app.state.borrow_mut();
        // The readout's rows can change with the data, not only with its placement.
        let form = st.readout.form;
        st.readout.rows = shown_rows(&st, Some(&readout), form);
        let st = &*st;
        let hover = st.evaluation.as_ref().and_then(|eval| {
            let cx = BuildContext {
                text: st.text_context(now),
                settings: &st.settings,
            };
            app.rt
                .hover
                .get()
                .map(|(anchor, _)| build_hover_card(eval, anchor, &st.readout.rows, &cx))
        });
        (st.flyout.open, hover)
    };
    app.readout.update(readout.clone());
    crate::secondary::update(app, &readout);
    *app.rt.last_readout.borrow_mut() = Some(readout);
    update_tray(app, false);
    if flyout_open {
        refresh_flyout_content(app, now);
        resize_open_flyout(app);
    }
    if let (Some(model), Some((_, rect))) = (hover, app.rt.hover.get()) {
        place_hover_card(app, &model, rect);
    }
    if let Some(notification) = notification {
        show_notification(app, &notification);
    }
}

/// Shows a notification from the tray icon (N§4). A failure (the icon is not in the notification
/// area yet) is logged; the notice stays announced and is not retried.
fn show_notification(app: &App, notification: &NotificationModel) {
    let icon = if notification.warning {
        NoticeIcon::Warning
    } else {
        NoticeIcon::Info
    };
    if let Err(e) = app
        .tray
        .notify(&notification.title, &notification.body, icon)
    {
        log::warn!("notification not shown: {e}");
    }
}

/// Rebuilds the tray icon image and tooltip from the current evaluation when they changed (or
/// always with `force`: theme change, Explorer restart).
fn update_tray(app: &App, force: bool) {
    let now = Timestamp::now();
    let (model, dpi, theme) = {
        let st = app.state.borrow();
        let Some(eval) = st.evaluation.as_ref() else {
            return;
        };
        let cx = BuildContext {
            text: st.text_context(now),
            settings: &st.settings,
        };
        // SAFETY: GetDpiForSystem has no preconditions.
        let dpi = st
            .readout
            .monitor
            .map_or_else(|| unsafe { GetDpiForSystem() }, |m| m.dpi);
        (build_tray(eval, &cx), dpi, st.theme)
    };
    let previous = app.rt.last_tray.borrow().clone();
    let image_changed = force
        || previous
            .as_ref()
            .is_none_or(|(m, d, t)| m.icon != model.icon || *d != dpi || *t != theme);
    let tip_changed = force
        || previous
            .as_ref()
            .is_none_or(|(m, _, _)| m.tooltip != model.tooltip);
    // What failed is not remembered as shown, so the next evaluation sets it again.
    let mut shown = true;
    if image_changed {
        match tray_icon_image(&model, dpi, &theme, &app.render) {
            Ok(image) => {
                if let Err(e) = app.tray.set_image(&image) {
                    log::warn!("tray icon: {e}");
                    shown = false;
                }
            }
            Err(e) => {
                log::warn!("tray icon image: {e}");
                shown = false;
            }
        }
    }
    if tip_changed && let Err(e) = app.tray.set_tooltip(&model.tooltip) {
        log::warn!("tray tooltip: {e}");
        shown = false;
    }
    *app.rt.last_tray.borrow_mut() = shown.then_some((model, dpi, theme));
}

#[cfg(test)]
mod tests {
    use super::*;
    use lastdrop_core::grammar::English;

    #[test]
    fn minute_tick_is_the_next_boundary_plus_250_ms() {
        let tz = TimeZone::fixed(jiff::tz::offset(2));
        let now: Timestamp = "2026-10-10T10:42:30.5Z".parse().expect("valid");
        let next = next_minute_tick(now, &tz);
        assert_eq!(next.to_string(), "2026-10-10T10:43:00.25Z");
        // Exactly on a boundary: the next one.
        let on: Timestamp = "2026-10-10T10:42:00Z".parse().expect("valid");
        assert_eq!(
            next_minute_tick(on, &tz).to_string(),
            "2026-10-10T10:43:00.25Z"
        );
    }

    #[test]
    fn tray_menu_follows_the_state() {
        let menu = TrayMenu::build(&English, &MenuState::default());
        let labels: Vec<String> = menu
            .items
            .iter()
            .map(|i| match i {
                MenuItem::Command { label, .. } | MenuItem::Submenu { label, .. } => label.clone(),
                MenuItem::Separator => "-".to_owned(),
            })
            .collect();
        assert_eq!(
            labels,
            [
                "Refresh now",
                "Pause updates",
                "Taskbar readout",
                "-",
                "Usage history…",
                "Settings…",
                "About Lastdrop",
                "-",
                "Quit Lastdrop"
            ]
        );
        assert_eq!(menu.command(1), Some(MenuCommand::Refresh));
        assert!(menu.ids.iter().all(|(id, _)| *id != 0));
        let ids: BTreeSet<u32> = menu.ids.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids.len(), menu.ids.len(), "ids are unique");

        let paused = TrayMenu::build(
            &English,
            &MenuState {
                paused: true,
                readout_on: false,
                readout_pinned: false,
            },
        );
        assert!(paused.ids.iter().any(|(_, c)| *c == MenuCommand::Resume));
        assert!(!paused.ids.iter().any(|(_, c)| *c == MenuCommand::PauseHour));
        let off_checked = paused.items.iter().any(|i| match i {
            MenuItem::Submenu { items, .. } => items.iter().any(
                |s| matches!(s, MenuItem::Command { label, checked: true, .. } if label == "Off"),
            ),
            _ => false,
        });
        assert!(off_checked);
    }

    #[test]
    fn pause_is_active_until_its_end() {
        let now: Timestamp = "2026-10-10T10:42:00Z".parse().expect("valid");
        let mut s = Settings::default();
        assert!(!s.paused_at(now));
        s.pause = Some(Pause { until: None });
        assert!(s.paused_at(now));
        s.pause = Some(Pause {
            until: Some("2026-10-10T10:43:00Z".parse().expect("valid")),
        });
        assert!(s.paused_at(now));
        s.pause = Some(Pause {
            until: Some("2026-10-10T10:42:00Z".parse().expect("valid")),
        });
        assert!(!s.paused_at(now));
    }
}
