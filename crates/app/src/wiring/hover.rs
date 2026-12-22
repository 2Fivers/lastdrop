//! The hover card: showing, placing and hiding it (R§8).

use jiff::Timestamp;
use lastdrop_core::consts::layout::{CARD_EDGE_MARGIN, CARD_TASKBAR_GAP, CARD_W};
use lastdrop_core::grammar::Msg;
use lastdrop_core::grammar::strings::text;
use lastdrop_core::readout::HoverAnchor;
use lastdrop_core::readout::hovercard::HoverCardModel;
use lastdrop_win::flyout_pos::{Anchor, MonitorInfo};
use lastdrop_win::geom::{Rect, Size};
use lastdrop_win::placement::TaskbarEdge;
use lastdrop_win::{backdrop, flyout_pos};
use slint::{ComponentHandle, SharedString};

use super::flyout::device;
use super::{App, hwnd, rebuild, release_free_heap_soon, set_hover_card};
use crate::ui;

/// Shows the hover card for `anchor` over `rect` (R§8): builds the model, sets the window,
/// places it with `lastdrop_win::flyout_pos::hover_card_rect`, `show_no_activate`.
pub fn show_hover_card(app: &App, anchor: HoverAnchor, rect: Rect) {
    if app.state.borrow().flyout.open || app.rt.hover_hwnd.get() == 0 {
        // Opening the flyout hides the card; while it is open the card stays away (R§10).
        return;
    }
    app.rt.hover.set(Some((anchor, rect)));
    // Builds and places the card with every other surface from one evaluation.
    rebuild(app, Timestamp::now());
    if let Some(h) = hwnd(app.rt.hover_hwnd.get()) {
        backdrop::show_no_activate(h);
        // The card's live region: screen readers hear it as it opens (R§11; hide clears it, so
        // the same card shown again is heard again).
        let card = &app.windows.hover_card;
        card.set_announcement(card.get_uia_name());
    }
}

/// The hover card's content height (logical px) for the properties it holds now, with its `if`
/// and `for` elements created for them first.
///
/// As for the flyout ([`instantiate_flyout_items`]): Slint creates and removes those elements
/// when it renders the window or handles input, and the card is measured before Slint draws it.
/// Without the pointer-exit, a sentence hidden or an "Also tracked" block dropped to fit (R§8.1)
/// still counted in the height, and the card could stay taller than the space.
pub fn hover_card_content_height(window: &ui::HoverCard) -> f32 {
    window
        .window()
        .dispatch_event(slint::platform::WindowEvent::PointerExited);
    window.get_content_height()
}

/// Sets the hover card's content, fits it into the space above (below) the taskbar by dropping
/// "Also tracked" lines from the bottom, then the sentence (R§8.1), and places it.
pub(super) fn place_hover_card(app: &App, model: &HoverCardModel, anchor: Rect) {
    let Some(h) = hwnd(app.rt.hover_hwnd.get()) else {
        return;
    };
    let monitor = flyout_pos::monitor_for(Anchor::Rect(anchor));
    let scale = f64::from(monitor.dpi) / 96.0;
    let window = &app.windows.hover_card;
    set_hover_card(window, model, scale);
    let (taskbar, edge) = taskbar_of(app, &monitor);
    let gap = f64::from(CARD_TASKBAR_GAP) * scale;
    let margin = f64::from(CARD_EDGE_MARGIN) * scale;
    // The card sits beyond the taskbar, or beyond a readout floating off it (never over it).
    let space_device = match edge {
        TaskbarEdge::Top => {
            f64::from(monitor.work.bottom)
                - margin
                - (f64::from(taskbar.bottom.max(anchor.bottom)) + gap)
        }
        _ => f64::from(taskbar.top.min(anchor.top)) - gap - (f64::from(monitor.work.top) + margin),
    };
    let space = (space_device / scale) as f32;
    let mut visible = window.get_also_visible();
    let also = model.also.as_ref().map(|a| (a.lines.len(), a.more_count));
    loop {
        if hover_card_content_height(window) <= space {
            break;
        }
        if visible > 0 {
            visible -= 1;
            window.set_also_visible(visible);
            // The dropped lines join `+N more` (R§8.2).
            if let Some((lines, more)) = also {
                let shown = usize::try_from(visible).unwrap_or(0);
                let hidden = more + lines.saturating_sub(shown);
                let words = if hidden > 0 {
                    let st = app.state.borrow();
                    text(st.strings, Msg::CardAlsoMore, &[("n", &hidden.to_string())])
                } else {
                    String::new()
                };
                window.set_also_more(words.into());
            }
        } else if window.get_show_sentence() {
            window.set_show_sentence(false);
        } else {
            break;
        }
    }
    let height = hover_card_content_height(window);
    window.set_card_height(height);
    let size = Size {
        width: device(f64::from(CARD_W), scale),
        height: device(f64::from(height), scale),
    };
    let rect = flyout_pos::hover_card_rect(anchor, size, &monitor, taskbar, edge);
    backdrop::set_rect(h, rect);
    // A full repaint after every placement (and so before every show): Win32 moved or resized
    // the card, or will show it, without Slint knowing, and Slint presents only what it saw
    // change.
    window.set_repaint_tick(!window.get_repaint_tick());
    // As for the flyout: moving onto a monitor with another DPI makes winit resize the window
    // synchronously (WM_DPICHANGED) with the old monitor's scale; place it again.
    if (f64::from(window.window().scale_factor()) - scale).abs() > 0.01 {
        backdrop::set_rect(h, rect);
    }
}

/// The taskbar of `monitor`: as the readout reported it, else the strip between the work area
/// and the monitor's bottom edge.
fn taskbar_of(app: &App, monitor: &MonitorInfo) -> (Rect, TaskbarEdge) {
    let st = app.state.borrow();
    if st
        .readout
        .monitor
        .is_some_and(|m| m.monitor == monitor.monitor)
    {
        return (st.readout.taskbar, st.readout.edge);
    }
    let (m, w) = (monitor.monitor, monitor.work);
    if w.top > m.top {
        (Rect { bottom: w.top, ..m }, TaskbarEdge::Top)
    } else {
        (Rect { top: w.bottom, ..m }, TaskbarEdge::Bottom)
    }
}

/// Hides the hover card.
pub fn hide_hover_card(app: &App) {
    if app.rt.hover.take().is_none() {
        return;
    }
    if let Some(h) = hwnd(app.rt.hover_hwnd.get()) {
        backdrop::hide(h);
    }
    // The next show starts from the full content again, and is announced again.
    app.windows.hover_card.set_show_sentence(true);
    app.windows.hover_card.set_announcement(SharedString::new());
    release_free_heap_soon(app);
}
