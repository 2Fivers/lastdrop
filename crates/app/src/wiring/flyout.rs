//! The flyout: opening, placing, resizing and hiding it, and what its cards, menus and links do
//! (F§1, F§3).

use std::time::{Duration, Instant};

use jiff::Timestamp;
use lastdrop_core::consts::FLYOUT_TOGGLE_DEBOUNCE;
use lastdrop_core::consts::layout::{FLYOUT_MAX_H, FLYOUT_W};
use lastdrop_core::flyout::{CardAction, CardModel, FlyoutModel, build_flyout};
use lastdrop_core::grammar::strings::text;
use lastdrop_core::grammar::{Msg, Strings};
use lastdrop_core::model::{MeterKey, SourceKey};
use lastdrop_core::readout::BuildContext;
use lastdrop_core::settings::ReadoutContent;
use lastdrop_win::backdrop::WindowNotice;
use lastdrop_win::flyout_pos::{Anchor, MonitorInfo};
use lastdrop_win::geom::{Point, Rect, Size};
use lastdrop_win::placement::TaskbarEdge;
use lastdrop_win::{backdrop, flyout_pos};
use slint::{ComponentHandle, SharedString, TimerMode};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
};

use super::{
    App, CardMenu, CardRef, apply_theme, hide_hover_card, hwnd, open_dialog, rebuild, refresh_now,
    release_free_heap_soon, replan, resume, save_settings, set_flyout, with_app,
};
use crate::dialog::DialogKind;
use crate::state::AppState;
use crate::ui;

/// The tray icon's anchor (`Shell_NotifyIconGetRect`), else the cursor position.
pub(crate) fn tray_anchor(app: &App) -> Anchor {
    if let Some(rect) = app
        .tray
        .icon_rect()
        .filter(|r| r.width() > 0 && r.height() > 0)
    {
        return Anchor::Rect(rect);
    }
    let mut pt = POINT::default();
    // SAFETY: `pt` is a valid out pointer for the duration of the call.
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        Anchor::Point(Point { x: pt.x, y: pt.y })
    } else {
        Anchor::Point(Point::default())
    }
}

/// The readout's slot, else the tray icon.
pub(super) fn readout_anchor(app: &App) -> Anchor {
    match app.rt.readout_rect.get() {
        Some(rect) => Anchor::Rect(rect),
        None => tray_anchor(app),
    }
}

/// Toggles the flyout from `anchor` (F§1.3–F§1.4): position on the anchor's monitor, size from
/// `content-height`, `show_and_activate`, repaint tick; or hide.
pub fn toggle_flyout(app: &App, anchor: Anchor, by_keyboard: bool) {
    let (open, last_auto_hide) = {
        let st = app.state.borrow();
        (st.flyout.open, st.flyout.last_auto_hide)
    };
    if open {
        hide_flyout(app, false);
        return;
    }
    // The click that deactivated (and so hid) the flyout was meant to close it (F§1.4).
    if !by_keyboard && last_auto_hide.is_some_and(|t| t.elapsed() < FLYOUT_TOGGLE_DEBOUNCE) {
        app.state.borrow_mut().flyout.last_auto_hide = None;
        return;
    }
    open_flyout(app, anchor, by_keyboard);
}

/// Opens (or re-focuses) the flyout at `anchor`.
pub fn open_flyout(app: &App, anchor: Anchor, by_keyboard: bool) {
    let Some(h) = hwnd(app.rt.flyout_hwnd.get()) else {
        // Not created yet (the first frames after start-up).
        return;
    };
    hide_hover_card(app);
    let was_open = {
        let mut st = app.state.borrow_mut();
        let was = st.flyout.open;
        st.flyout.open = true;
        st.flyout.opened_by_keyboard = by_keyboard;
        was
    };
    let monitor = flyout_pos::monitor_for(anchor);
    app.rt.flyout_monitor.set(Some(monitor));
    // One evaluation for every surface; the flyout content is set because it is open now.
    rebuild(app, Timestamp::now());
    let focus_card = app.rt.focus_card.get();

    if !was_open {
        let edge = app.state.borrow().readout.edge;
        place_flyout(app, h, anchor, &monitor, edge);
        let window = &app.windows.flyout;
        window.set_repaint_tick(!window.get_repaint_tick());
        match &app.rt.bench {
            Some(_) => backdrop::show_no_activate(h),
            None => backdrop::show_and_activate(h),
        }
    }
    let window = &app.windows.flyout;
    match (by_keyboard, focus_card) {
        (true, _) => window.invoke_focus_card_at(0, true),
        (false, Some(i)) => window.invoke_focus_card_at(i32::try_from(i).unwrap_or(0), false),
        (false, None) => window.invoke_reset_focus(),
    }
    if !was_open {
        replan(app);
        release_free_heap_soon(app);
    }
}

/// Builds the flyout model from the current evaluation at `now` and sets it; remembers the card
/// to focus (sign-in, R§10) in `Runtime::focus_card`.
pub(super) fn refresh_flyout_content(app: &App, now: Timestamp) {
    let scale = app
        .rt
        .flyout_monitor
        .get()
        .map_or(1.0, |m| f64::from(m.dpi) / 96.0);
    let built = {
        let st = app.state.borrow();
        let st = &*st;
        st.evaluation.as_ref().map(|eval| {
            let cx = BuildContext {
                text: st.text_context(now),
                settings: &st.settings,
            };
            let mut model = build_flyout(eval, &st.history, st.refreshing, &cx);
            crate::updater::footer(app, &mut model, st.strings);
            let (menus, refs) = card_menus(&model, st);
            (model, menus, refs)
        })
    };
    let Some((model, menus, refs)) = built else {
        return;
    };
    set_flyout(&app.windows.flyout, &model, scale, &menus);
    *app.rt.cards.borrow_mut() = refs;
    if let Some(words) = &model.announce {
        app.windows.flyout.set_announcement(words.into());
        app.rt
            .announce
            .start(TimerMode::SingleShot, Duration::from_secs(2), || {
                with_app(|app| app.windows.flyout.set_announcement(SharedString::new()));
            });
    }
    app.rt.focus_card.set(model.focus_card);
}

/// The flyout's height (logical px, F§1.2): content, at most `min(560, space)`, where `space`
/// (device px, `flyout_pos::flyout_max_height`) is the work area less the 12 px margins and less
/// a floating readout the flyout would otherwise cover. Floored to whole logical px so the
/// window, rounded to device px, never exceeds `space`.
fn flyout_height(content: f32, space: i32, dpi: u32) -> f32 {
    let scale = (f64::from(dpi) / 96.0).max(0.5);
    let fits = (f64::from(space) / scale).floor();
    let max = f64::from(FLYOUT_MAX_H).min(fits);
    // `max` is a few hundred logical px.
    content.min(max.max(100.0) as f32)
}

/// The space for the flyout at `anchor` (device px, `flyout_pos::flyout_max_height`), clear of
/// the readout when it floats.
fn flyout_space(app: &App, anchor: Anchor, monitor: &MonitorInfo, edge: TaskbarEdge) -> i32 {
    let width = device(f64::from(FLYOUT_W), f64::from(monitor.dpi) / 96.0);
    flyout_pos::flyout_max_height(anchor, width, monitor, edge, app.rt.readout_floating.get())
}

/// Makes Slint create the flyout's repeated items (the cards) for the current model, so that
/// `content-height` measures them.
///
/// Slint instantiates `for` items lazily, when it renders the window or handles input. The
/// flyout is shown and hidden with Win32 behind Slint's back, so nothing renders it while it is
/// hidden, and cards set just before it opens would measure as an empty list (100 px: header,
/// list padding, footer): the first open showed a flyout without cards. A pointer-exit is input
/// that does exactly that instantiation; otherwise it only clears hover state left from the last
/// time the flyout was open, which a flyout about to open should not keep anyway.
fn instantiate_flyout_items(window: &ui::Flyout) {
    window
        .window()
        .dispatch_event(slint::platform::WindowEvent::PointerExited);
}

/// The flyout's content height (logical px) for the model it holds now, with its cards laid out
/// even when Slint has not rendered them yet ([`instantiate_flyout_items`]).
pub fn flyout_content_height(window: &ui::Flyout) -> f32 {
    instantiate_flyout_items(window);
    window.get_content_height()
}

/// The flyout's height (logical px, [`flyout_height`]) and rectangle (device px) for `content` at
/// `anchor` (F§1.2, F§1.3): clear of the readout when it floats (`floating`).
fn flyout_layout(
    content: f32,
    anchor: Anchor,
    monitor: &MonitorInfo,
    edge: TaskbarEdge,
    floating: Option<Rect>,
) -> (f32, Rect) {
    let scale = f64::from(monitor.dpi) / 96.0;
    let width = device(f64::from(FLYOUT_W), scale);
    let space = flyout_pos::flyout_max_height(anchor, width, monitor, edge, floating);
    let height = flyout_height(content, space, monitor.dpi);
    let size = Size {
        width,
        height: device(f64::from(height), scale),
    };
    (
        height,
        flyout_pos::flyout_rect(anchor, size, monitor, edge, floating),
    )
}

/// While open, places the flyout again for the readout's placement now (F§1.2, F§1.3): a readout
/// that starts floating under it moves the flyout's edge 12 px beyond the readout (and back when
/// it docks again), the height following the space.
pub(super) fn replace_open_flyout(app: &App) {
    let (Some(h), Some(old), Some(monitor), Some(anchor)) = (
        hwnd(app.rt.flyout_hwnd.get()),
        app.rt.flyout_rect.get(),
        app.rt.flyout_monitor.get(),
        app.rt.flyout_anchor.get(),
    ) else {
        return;
    };
    let window = &app.windows.flyout;
    let edge = app.state.borrow().readout.edge;
    let (height, rect) = flyout_layout(
        window.get_content_height(),
        anchor,
        &monitor,
        edge,
        app.rt.readout_floating.get(),
    );
    if rect == old {
        return;
    }
    window.set_flyout_height(height);
    backdrop::set_rect(h, rect);
    app.rt.flyout_rect.set(Some(rect));
}

/// Sizes and places the flyout (F§1.2, F§1.3) in device px.
fn place_flyout(app: &App, h: HWND, anchor: Anchor, monitor: &MonitorInfo, edge: TaskbarEdge) {
    let window = &app.windows.flyout;
    let scale = f64::from(monitor.dpi) / 96.0;
    // No resize of the previous rectangle while the cards are laid out below.
    app.rt.flyout_rect.set(None);
    app.rt.flyout_anchor.set(Some(anchor));
    let (height, rect) = flyout_layout(
        flyout_content_height(window),
        anchor,
        monitor,
        edge,
        app.rt.readout_floating.get(),
    );
    window.set_flyout_height(height);
    backdrop::set_rect(h, rect);
    // Moving onto a monitor with another DPI makes winit resize the window synchronously
    // (WM_DPICHANGED): place it again with the size for that DPI.
    if (f64::from(window.window().scale_factor()) - scale).abs() > 0.01 {
        backdrop::set_rect(h, rect);
    }
    app.rt.flyout_rect.set(Some(rect));
}

/// A logical length at `scale` in device px, rounded half up (R§0).
pub(super) fn device(logical: f64, scale: f64) -> i32 {
    let v = (logical * scale + 0.5).floor();
    // Window sizes are far inside i32.
    v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Hides the flyout; `deactivated` records the time for the 300 ms toggle debounce (F§1.4).
pub fn hide_flyout(app: &App, deactivated: bool) {
    {
        let mut st = app.state.borrow_mut();
        if !st.flyout.open {
            return;
        }
        st.flyout.open = false;
        st.flyout.opened_by_keyboard = false;
        if deactivated {
            st.flyout.last_auto_hide = Some(Instant::now());
        }
    }
    app.rt.foreground.stop();
    if let Some(h) = hwnd(app.rt.flyout_hwnd.get()) {
        backdrop::hide(h);
    }
    let window = &app.windows.flyout;
    window.invoke_reset_focus();
    // No animation may run in the hidden window (F§1.4 "Hidden: no timers, no redraws"); the
    // next open sets the real state again.
    window.set_refreshing(false);
    app.rt.flyout_rect.set(None);
    replan(app);
    release_free_heap_soon(app);
}

/// A notice of the flyout's window procedure (already deferred).
pub(super) fn on_flyout_notice(app: &App, notice: WindowNotice) {
    match notice {
        WindowNotice::Deactivated => on_flyout_deactivated(app),
        WindowNotice::Theme(_) => apply_theme(app),
        WindowNotice::DpiChanged(_) => {}
    }
}

/// F§1.4 "focus lost → hide". A window of our own process taking the foreground (the card's
/// context menu, a Slint popup) does not close the flyout; while it is up, a light poll hides
/// the flyout once the foreground leaves the process.
fn on_flyout_deactivated(app: &App) {
    if !app.state.borrow().flyout.open || app.rt.bench.is_some() {
        return;
    }
    if foreground_is_ours() {
        app.rt
            .foreground
            .start(TimerMode::Repeated, Duration::from_millis(250), || {
                with_app(|app| {
                    let flyout = app.rt.flyout_hwnd.get();
                    // SAFETY: GetForegroundWindow has no preconditions.
                    let fg = unsafe { GetForegroundWindow() };
                    if fg.0 as isize == flyout {
                        app.rt.foreground.stop();
                    } else if !foreground_is_ours() {
                        app.rt.foreground.stop();
                        hide_flyout(app, true);
                    }
                });
            });
        return;
    }
    hide_flyout(app, true);
}

/// The foreground window belongs to this process.
fn foreground_is_ours() -> bool {
    // SAFETY: GetForegroundWindow has no preconditions; it may return a null handle.
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return false;
    }
    let mut pid = 0u32;
    // SAFETY: `fg` is a window handle (possibly already destroyed, which only makes the call
    // return 0) and `pid` is a valid out pointer.
    unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
    pid == std::process::id()
}

/// Wires the flyout's Slint callbacks to the app.
pub(super) fn connect_flyout(window: &ui::Flyout) {
    window.on_dismiss(|| with_app(|app| hide_flyout(app, false)));
    // Cards laid out after a render (new or taller content while open): follow the content.
    window.on_content_height_changed(|| {
        with_app(|app| {
            if app.state.borrow().flyout.open {
                resize_open_flyout(app);
            }
        });
    });
    window.on_refresh(|| with_app(|app| refresh_now(app, None)));
    window.on_open_settings(|| with_app(|app| open_dialog(app, DialogKind::Settings)));
    window.on_open_history(|| with_app(|app| open_dialog(app, DialogKind::History(None))));
    // The footer's link: the pause's `Resume`, else the update's `Install` (F§5).
    window.on_footer_action(|| {
        with_app(|app| {
            if app.state.borrow().settings.pause.is_some() {
                resume(app);
            } else {
                crate::updater::install(app);
            }
        });
    });
    window.on_card_refresh(|index| {
        with_app(|app| {
            let source = card_source(app, index);
            refresh_now(app, source.as_ref());
        });
    });
    window.on_open_service_dashboard(|index| with_app(|app| open_usage_page(app, index)));
    window.on_card_history(|index| {
        with_app(|app| {
            let tag = card_source(app, index).map(|s| crate::history_window::source_tag(&s));
            open_dialog(app, DialogKind::History(tag));
        });
    });
    window.on_message_action(|index| with_app(|app| on_card_action(app, index)));
    window.on_card_toggle_pin(|card, meter| with_app(|app| toggle_pin(app, card, meter)));
}

/// The source of card `index`.
fn card_source(app: &App, index: i32) -> Option<SourceKey> {
    let i = usize::try_from(index).ok()?;
    app.rt.cards.borrow().get(i).map(|c| c.source.clone())
}

/// F§9 "Enter on a card" / card menu "Open usage page": the service's page in the browser, then
/// hide.
fn open_usage_page(app: &App, index: i32) {
    let Some(source) = card_source(app, index) else {
        return;
    };
    let url = app
        .state
        .borrow()
        .sources
        .get(&source)
        .and_then(|s| s.provider.usage_page());
    if let Some(url) = url {
        if let Err(e) = lastdrop_win::shell::open_url(url) {
            log::warn!("cannot open the usage page: {e}");
        }
        hide_flyout(app, false);
    }
}

/// A message line's link (F§4.3).
fn on_card_action(app: &App, index: i32) {
    let Some(card) = usize::try_from(index)
        .ok()
        .and_then(|i| app.rt.cards.borrow().get(i).cloned())
    else {
        return;
    };
    match card.action {
        Some(CardAction::Retry) => refresh_now(app, Some(&card.source)),
        Some(CardAction::Resume) => resume(app),
        Some(CardAction::InstallUpdate) => crate::updater::install(app),
        Some(CardAction::OpenSettings) => open_dialog(app, DialogKind::Settings),
        Some(CardAction::OpenSignIn) => {
            let command = {
                let st = app.state.borrow();
                st.sources
                    .get(&card.source)
                    .and_then(|s| s.provider.sign_in_command(&s.source))
            };
            if let Some(command) = command {
                if let Err(e) = lastdrop_win::shell::open_console(
                    &command.program,
                    &command.args,
                    &command.env,
                    command.cwd.as_deref(),
                ) {
                    log::warn!("cannot open the sign-in console: {e}");
                } else if let Some(source) = app.state.borrow_mut().sources.get_mut(&card.source) {
                    // Read again soon when nothing else tells that the user signed in
                    // (Antigravity).
                    source.refresh.sign_in_opened = Some(Timestamp::now());
                }
                hide_flyout(app, false);
                replan(app);
            }
        }
        None => {}
    }
}

/// Card menu "Show in taskbar readout ▸ meter": pins or unpins it (R§4.3, at most two, in the
/// order picked; no pins left → auto).
fn toggle_pin(app: &App, card: i32, meter: i32) {
    let key = usize::try_from(card)
        .ok()
        .zip(usize::try_from(meter).ok())
        .and_then(|(c, m)| app.rt.cards.borrow().get(c)?.pins.get(m).cloned());
    let Some(key) = key else {
        return;
    };
    {
        let mut st = app.state.borrow_mut();
        let readout = &mut st.settings.readout;
        let mut pins = match &readout.content {
            ReadoutContent::Pinned(p) => p.clone(),
            ReadoutContent::Auto => Vec::new(),
        };
        toggle_in(&mut pins, key);
        readout.content = if pins.is_empty() {
            ReadoutContent::Auto
        } else {
            ReadoutContent::Pinned(pins)
        };
    }
    save_settings(app);
    rebuild(app, Timestamp::now());
}

/// Adds `key` to the pins (dropping the oldest beyond two) or removes it.
pub fn toggle_in(pins: &mut Vec<MeterKey>, key: MeterKey) {
    if let Some(i) = pins.iter().position(|k| *k == key) {
        pins.remove(i);
    } else {
        pins.push(key);
        while pins.len() > lastdrop_core::consts::AUTO_ROWS {
            pins.remove(0);
        }
    }
}

/// The card menus and card references of a flyout model.
fn card_menus(model: &FlyoutModel, st: &AppState) -> (Vec<CardMenu>, Vec<CardRef>) {
    let pins = match &st.settings.readout.content {
        ReadoutContent::Pinned(p) => p.as_slice(),
        ReadoutContent::Auto => &[],
    };
    model
        .cards
        .iter()
        .map(|card| {
            let usage = st
                .sources
                .get(&card.source)
                .and_then(|s| s.provider.usage_page())
                .is_some();
            let menu = card_menu(card, st.strings, pins, usage);
            let reference = CardRef {
                source: card.source.clone(),
                action: card
                    .message
                    .as_ref()
                    .and_then(|m| m.action.as_ref())
                    .map(|l| l.action),
                pins: card_meter_keys(card).into_iter().map(|(k, _)| k).collect(),
            };
            (menu, reference)
        })
        .unzip()
}

/// The meters of a card with their names (its limits, then its balances).
fn card_meter_keys(card: &CardModel) -> Vec<(MeterKey, String)> {
    let body = &card.body;
    let meters = body.meters.iter().map(|r| (&r.key, &r.name));
    let balances = body.balances.iter().map(|b| (&b.key, &b.name));
    meters
        .chain(balances)
        .map(|(key, name)| (key.clone(), name.clone()))
        .collect()
}

/// The card menu of one card (F§9): `Refresh {service}`, the usage page, the pin checklist.
pub fn card_menu(
    card: &CardModel,
    strings: &dyn Strings,
    pins: &[MeterKey],
    has_usage_page: bool,
) -> CardMenu {
    CardMenu {
        refresh_label: text(strings, Msg::MenuCardRefresh, &[("service", &card.name)]),
        has_usage_page,
        pins: card_meter_keys(card)
            .into_iter()
            .map(|(key, name)| (name, pins.contains(&key)))
            .collect(),
    }
}

/// Sets the flyout's fixed labels (`Msg::MenuCard*`).
pub fn set_flyout_labels(window: &ui::Flyout, strings: &dyn Strings) {
    window.set_menu_usage_label(strings.template(Msg::MenuCardUsage).into());
    window.set_menu_history_label(strings.template(Msg::MenuCardHistory).into());
    window.set_menu_readout_label(strings.template(Msg::MenuCardReadout).into());
}

/// While open, a height change resizes the flyout with the bottom edge anchored (F§1.2).
pub(super) fn resize_open_flyout(app: &App) {
    let (Some(h), Some(rect), Some(monitor)) = (
        hwnd(app.rt.flyout_hwnd.get()),
        app.rt.flyout_rect.get(),
        app.rt.flyout_monitor.get(),
    ) else {
        return;
    };
    let window = &app.windows.flyout;
    let scale = f64::from(monitor.dpi) / 96.0;
    let edge = app.state.borrow().readout.edge;
    let anchor = app.rt.flyout_anchor.get().unwrap_or(Anchor::Rect(rect));
    let space = flyout_space(app, anchor, &monitor, edge);
    let height = flyout_height(window.get_content_height(), space, monitor.dpi);
    let device_h = device(f64::from(height), scale);
    if device_h == rect.height() {
        return;
    }
    window.set_flyout_height(height);
    let new = if edge == TaskbarEdge::Top {
        Rect {
            bottom: rect.top + device_h,
            ..rect
        }
    } else {
        Rect {
            top: rect.bottom - device_h,
            ..rect
        }
    };
    backdrop::set_rect(h, new);
    app.rt.flyout_rect.set(Some(new));
}

#[cfg(test)]
mod tests {
    use lastdrop_core::model::{AccountKey, MeterId, ProviderId};

    use super::*;

    #[test]
    fn pins_keep_at_most_two_in_the_order_picked() {
        let key = |m: &str| MeterKey {
            provider: ProviderId::Claude,
            account: AccountKey::primary(),
            meter: MeterId::new(m),
        };
        let mut pins = Vec::new();
        toggle_in(&mut pins, key("a"));
        toggle_in(&mut pins, key("b"));
        toggle_in(&mut pins, key("c"));
        assert_eq!(pins, [key("b"), key("c")]);
        toggle_in(&mut pins, key("b"));
        assert_eq!(pins, [key("c")]);
    }

    #[test]
    fn device_rounding_is_half_up() {
        assert_eq!(device(360.0, 1.25), 450);
        assert_eq!(device(478.0, 1.5), 717);
        assert_eq!(device(55.0, 1.5), 83);
        assert_eq!(device(0.5, 1.0), 1);
    }

    #[test]
    fn flyout_height_is_capped_by_the_space() {
        let monitor = |h: i32, dpi: u32| MonitorInfo {
            monitor: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: h + 48,
            },
            work: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: h,
            },
            dpi,
        };
        let icon = Anchor::Rect(Rect {
            left: 1780,
            top: 1040,
            right: 1812,
            bottom: 1072,
        });
        let space = |m: &MonitorInfo, avoid: Option<Rect>| {
            let width = device(f64::from(FLYOUT_W), f64::from(m.dpi) / 96.0);
            flyout_pos::flyout_max_height(icon, width, m, TaskbarEdge::Bottom, avoid)
        };
        let full = monitor(1032, 96);
        assert_eq!(flyout_height(478.0, space(&full, None), 96), 478.0);
        assert_eq!(flyout_height(700.0, space(&full, None), 96), 560.0);
        // A 500 px work area: 500 − 24.
        let short = monitor(500, 96);
        assert_eq!(flyout_height(700.0, space(&short, None), 96), 476.0);
        // At 150 % the work area is 1032 / 1.5 = 688 logical px.
        let scaled = monitor(1032, 144);
        assert_eq!(flyout_height(700.0, space(&scaled, None), 144), 560.0);
        // A readout floating 4 px above the taskbar, under the flyout: the flyout ends 12 px above
        // it, so a 500 px work area leaves 500 − 4 − 40 − 24 = 432.
        let floating = Rect {
            left: 1620,
            top: 456,
            right: 1796,
            bottom: 496,
        };
        assert_eq!(
            flyout_height(700.0, space(&short, Some(floating)), 96),
            432.0
        );
        // At 125 % a space of 701 device px is 560.8 logical px: floored, so the window (rounded
        // to device px) cannot grow past the space.
        assert_eq!(flyout_height(700.0, 701, 120), 560.0);
        assert_eq!(flyout_height(700.0, 601, 120), 480.0);
        assert!(device(f64::from(flyout_height(700.0, 601, 120)), 1.25) <= 601);

        // The layout an open flyout is placed again with when the readout starts floating
        // under it: its bottom edge moves 12 px above the readout, and it gets shorter.
        let (height, docked) = flyout_layout(700.0, icon, &short, TaskbarEdge::Bottom, None);
        assert_eq!((height, docked.bottom), (476.0, 488));
        let (height, clear) =
            flyout_layout(700.0, icon, &short, TaskbarEdge::Bottom, Some(floating));
        assert_eq!((height, clear.bottom), (432.0, floating.top - 12));
        assert!(clear.top >= short.work.top + 12);
    }
}
