//! `lastdrop-core`'s models as Slint's structs, and the colours of the Slint windows. Geometry is in
//! device px as floats (F§11). Nothing here reads or changes the app's state.

use lastdrop_core::color::ColorRole;
use lastdrop_core::consts::layout::{CARD_BAR_ROW_H, CARD_BAR_W, FLYOUT_BAR_ROW_H, FLYOUT_BAR_W};
use lastdrop_core::flyout::{
    BalanceBodyModel, CardModel, FlyoutModel, MessageKind, MeterRowModel, RightKind, SparkModel,
    Tone, spark_geometry,
};
use lastdrop_core::glyph::{Icon, ProviderGlyph, SeverityGlyph, provider_paths};
use lastdrop_core::readout::bar::{BarGeometry, bar_geometry};
use lastdrop_core::readout::hovercard::{AlsoLine, CardMeter, HoverCardModel};
use lastdrop_core::readout::{GlyphKind, TrayModel};
use lastdrop_win::palette;
use lastdrop_win::palette::Argb;
use lastdrop_win::render::RenderFactory;
use lastdrop_win::theme::ThemeInfo;
use lastdrop_win::tray::TrayImage;
use slint::{Model, ModelRc, SharedString, VecModel};

use super::CardMenu;
use crate::{AppError, ui};

/// A Slint model from a vector.
fn model_rc<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

/// Device px as a Slint float.
fn px(v: i32) -> f32 {
    v as f32
}

/// `BarGeometry` → `BarGeom` (`dashed` false; [`meter_data`] and the hover card set it from the
/// bar input).
pub fn bar_geom(geometry: &BarGeometry) -> ui::BarGeom {
    let segs = |segs: &[lastdrop_core::readout::bar::Seg]| {
        model_rc(
            segs.iter()
                .map(|s| ui::Seg {
                    x: px(s.x0),
                    w: px(s.x1 - s.x0),
                })
                .collect(),
        )
    };
    ui::BarGeom {
        track: segs(&geometry.track),
        fill: segs(&geometry.fill),
        tick_x: px(geometry.tick.unwrap_or(0)),
        has_tick: geometry.tick.is_some(),
        hair: px(geometry.hair),
        fill_h: px(geometry.fill_h),
        tick_h: px(geometry.tick_h),
        y_track: px(geometry.y_track),
        height: px(geometry.height),
        round_start: geometry.round_start,
        round_end: geometry.round_end,
        dashed: false,
    }
}

/// Core tone → Slint tone.
pub fn tone(t: Tone) -> ui::Tone {
    match t {
        Tone::Calm => ui::Tone::Calm,
        Tone::Caution => ui::Tone::Caution,
        Tone::Critical => ui::Tone::Critical,
        Tone::Stale => ui::Tone::Stale,
    }
}

/// A bar's fill role → Slint tone (Caution → caution, Critical → critical, Stale → stale, else
/// calm).
fn role_tone(role: ColorRole) -> ui::Tone {
    match role {
        ColorRole::Caution => ui::Tone::Caution,
        ColorRole::Critical => ui::Tone::Critical,
        ColorRole::Stale => ui::Tone::Stale,
        _ => ui::Tone::Calm,
    }
}

/// Core severity glyph → Slint glyph (`None` → `Glyph.none`). Used for the flyout verdict, the
/// hover card header and the "Also tracked" time column.
pub fn severity_glyph(glyph: Option<SeverityGlyph>) -> ui::Glyph {
    match glyph {
        None => ui::Glyph::None,
        Some(SeverityGlyph::Warning) => ui::Glyph::Warning,
        Some(SeverityGlyph::Critical) => ui::Glyph::Critical,
        Some(SeverityGlyph::Success) => ui::Glyph::Success,
        Some(SeverityGlyph::Info) => ui::Glyph::Info,
        Some(SeverityGlyph::Stale) => ui::Glyph::Stale,
    }
}

/// A provider glyph for Slint's `ProviderGlyph`: the R Appendix A paths of
/// `lastdrop_core::glyph::provider_paths` joined into one command string with the first path's
/// stroke width (grid units; the paths of one glyph differ by ≤ 0.05) and round caps or joins
/// when any path has them, or a monogram's letters.
pub fn glyph_data(glyph: &ProviderGlyph) -> ui::GlyphData {
    match glyph {
        ProviderGlyph::Drawn(provider) => {
            let paths = provider_paths(*provider);
            ui::GlyphData {
                commands: paths
                    .iter()
                    .map(|p| p.d)
                    .collect::<Vec<_>>()
                    .join(" ")
                    .into(),
                stroke: paths.first().map_or(1.0, |p| p.stroke_width),
                round_caps: paths.iter().any(|p| p.round_caps),
                round_joins: paths.iter().any(|p| p.round_joins),
                monogram: SharedString::new(),
            }
        }
        ProviderGlyph::Monogram(letters) => ui::GlyphData {
            commands: SharedString::new(),
            stroke: 0.0,
            round_caps: false,
            round_joins: false,
            monogram: letters.into(),
        },
    }
}

/// A sparkline at `scale` (`lastdrop_core::flyout::spark_geometry`).
pub fn spark_data(spark: &SparkModel, scale: f64) -> ui::SparkData {
    let g = spark_geometry(spark, scale);
    ui::SparkData {
        cols: model_rc(
            g.columns
                .iter()
                .map(|c| ui::SparkCol {
                    x: px(c.x),
                    h: px(c.h),
                    today: c.today,
                })
                .collect(),
        ),
        dim: spark.dim,
        a11y: spark.a11y.as_str().into(),
        box_w: px(g.box_w),
        box_h: px(g.box_h),
        col_w: px(g.col_w),
        hair: px(g.hair),
        base_x: px(g.baseline.x0),
        base_w: px(g.baseline.x1 - g.baseline.x0),
    }
}

/// A meter row at `scale` (`bar_geometry` with W 310, rowH 9). `right.kind` Reset/Say/Plain →
/// `right-kind` 0/1/2; a Say glyph Warning → `Tone.caution`, Critical → `Tone.critical`;
/// `line: None` → `""`; `pct: None` (LOADING) → 0 (the label already says it is reading).
pub fn meter_data(row: &MeterRowModel, scale: f64) -> ui::MeterData {
    let mut bar = bar_geom(&bar_geometry(
        &row.bar,
        FLYOUT_BAR_W,
        FLYOUT_BAR_ROW_H,
        scale,
    ));
    bar.dashed = row.bar.dashed;
    ui::MeterData {
        name: row.name.as_str().into(),
        value: row.value.as_str().into(),
        value_dim: row.value_dim,
        right_kind: match row.right.kind {
            RightKind::Reset => 0,
            RightKind::Say => 1,
            RightKind::Plain => 2,
        },
        right_glyph: match row.right.glyph {
            Some(SeverityGlyph::Warning) => ui::Tone::Caution,
            Some(SeverityGlyph::Critical) => ui::Tone::Critical,
            _ => ui::Tone::Calm,
        },
        right_text: row.right.text.as_str().into(),
        right_short: row.right.short.as_str().into(),
        line: row.line.as_deref().unwrap_or_default().into(),
        tone: tone(row.tone),
        bar,
        a11y: row.a11y.as_str().into(),
        pct: row.pct.map_or(0, i32::from),
    }
}

/// `MessageKind` → Slint `msg-kind` (its position + 1; 0 = no message).
fn message_kind(kind: MessageKind) -> i32 {
    match kind {
        MessageKind::Offline => 1,
        MessageKind::NoData => 2,
        MessageKind::SignIn => 3,
        MessageKind::Paused => 4,
        MessageKind::FirstFetchFailed => 5,
        MessageKind::ApiKey => 6,
    }
}

/// A card at `scale`: `plan: None` → `""`; `message` → `msg-kind` (`MessageKind` position + 1,
/// 0 = none), `msg-lead`, `msg-text`, `msg-action` (link label); the body → `meters` and
/// `balances` ([`balance_data`]); the card menu from `menu`.
pub fn card_data(card: &CardModel, scale: f64, menu: &CardMenu) -> ui::CardData {
    let (msg_kind, msg_lead, msg_text, msg_action) = match &card.message {
        None => (0, "", "", ""),
        Some(m) => (
            message_kind(m.kind),
            m.lead.as_str(),
            m.text.as_str(),
            m.action.as_ref().map_or("", |a| a.label.as_str()),
        ),
    };
    ui::CardData {
        glyph: glyph_data(&card.glyph),
        name: card.name.as_str().into(),
        plan: card.plan.as_deref().unwrap_or_default().into(),
        age: card.age.as_str().into(),
        msg_kind,
        msg_lead: msg_lead.into(),
        msg_text: wrapping(msg_text),
        msg_action: msg_action.into(),
        meters: model_rc(
            card.body
                .meters
                .iter()
                .map(|r| meter_data(r, scale))
                .collect(),
        ),
        balances: model_rc(
            card.body
                .balances
                .iter()
                .map(|b| balance_data(b, card.body.names_balances()))
                .collect(),
        ),
        spark: spark_data(&card.spark, scale),
        a11y: card.a11y.as_str().into(),
        menu_refresh: menu.refresh_label.as_str().into(),
        has_usage_page: menu.has_usage_page,
        pins: model_rc(
            menu.pins
                .iter()
                .map(|(name, pinned)| ui::PinData {
                    name: name.as_str().into(),
                    pinned: *pinned,
                })
                .collect(),
        ),
    }
}

/// A balance of a card: `forecast-tone` from the glyph (Warning → caution, Critical → critical,
/// else calm), `burn` = `spent`, and its `name` only when the card is to show it (`named`).
fn balance_data(b: &BalanceBodyModel, named: bool) -> ui::BalanceData {
    ui::BalanceData {
        name: if named { b.name.as_str() } else { "" }.into(),
        amount: b.amount.as_str().into(),
        unit: b.unit.as_str().into(),
        forecast: b.forecast.as_str().into(),
        forecast_tone: match b.forecast_glyph {
            Some(SeverityGlyph::Warning) => ui::Tone::Caution,
            Some(SeverityGlyph::Critical) => ui::Tone::Critical,
            _ => ui::Tone::Calm,
        },
        burn: b.spent.as_str().into(),
        until: b.until.as_deref().unwrap_or_default().into(),
        a11y: b.a11y.as_str().into(),
    }
}

/// Sets every flyout property from the model at the window's `scale`; `menus` holds one
/// [`CardMenu`] per card (missing ones are empty).
pub fn set_flyout(window: &ui::Flyout, model: &FlyoutModel, scale: f64, menus: &[CardMenu]) {
    let empty = CardMenu::default();
    window.set_title_text(model.title.as_str().into());
    window.set_verdict_text(wrapping(&model.verdict.text));
    window.set_verdict_glyph(severity_glyph(model.verdict.glyph));
    window.set_refreshing(model.refreshing);
    window.set_refresh_name(model.refresh_name.as_str().into());
    window.set_refresh_tooltip(model.refresh_tooltip.as_str().into());
    window.set_history_name(model.history_name.as_str().into());
    window.set_history_tooltip(model.history_tooltip.as_str().into());
    window.set_settings_label(model.settings_label.as_str().into());
    let (footer_text, footer_link) = match &model.footer_note {
        Some(note) => (note.text.as_str(), note.link.label.as_str()),
        None => ("", ""),
    };
    window.set_footer_text(footer_text.into());
    window.set_footer_link(footer_link.into());
    let cards: Vec<ui::CardData> = model
        .cards
        .iter()
        .enumerate()
        .map(|(i, card)| card_data(card, scale, menus.get(i).unwrap_or(&empty)))
        .collect();
    // Replace the rows in place when the count is unchanged so focus and scroll survive a
    // refresh while the flyout is open.
    let current = window.get_cards();
    match current.as_any().downcast_ref::<VecModel<ui::CardData>>() {
        Some(existing) if existing.row_count() == cards.len() => {
            for (i, card) in cards.into_iter().enumerate() {
                existing.set_row_data(i, card);
            }
        }
        _ => window.set_cards(model_rc(cards)),
    }
}

/// One hover-card meter block at `scale` (bars W 296, rowH 11, calm fill TextPrimary).
fn card_meter_data(meter: &CardMeter, scale: f64) -> ui::CardMeterData {
    let bar = |input: &lastdrop_core::readout::bar::BarInput| {
        let mut g = bar_geom(&bar_geometry(input, CARD_BAR_W, CARD_BAR_ROW_H, scale));
        g.dashed = input.dashed;
        g
    };
    match meter {
        CardMeter::Window(w) => ui::CardMeterData {
            is_balance: false,
            name: w.name.as_str().into(),
            value: w.value.as_str().into(),
            value_semibold: w.value_semibold,
            bar: bar(&w.bar),
            tone: role_tone(w.bar.fill),
            elapsed_line: w.elapsed_line.as_str().into(),
            forecast: w.forecast.as_deref().unwrap_or_default().into(),
            forecast_semibold: w.forecast_semibold,
            reset_line: w.reset_line.as_str().into(),
            reset_in: w.reset_in.as_deref().unwrap_or_default().into(),
            left_line: SharedString::new(),
            rate_line: SharedString::new(),
            until: SharedString::new(),
        },
        CardMeter::Balance(b) => ui::CardMeterData {
            is_balance: true,
            name: b.name.as_str().into(),
            value: b.value.as_str().into(),
            value_semibold: b.value_semibold,
            bar: bar(&b.bar),
            tone: role_tone(b.bar.fill),
            elapsed_line: SharedString::new(),
            forecast: b.forecast.as_str().into(),
            forecast_semibold: b.forecast_semibold,
            reset_line: SharedString::new(),
            reset_in: SharedString::new(),
            left_line: b.left_line.as_str().into(),
            rate_line: b.rate_line.as_deref().unwrap_or_default().into(),
            until: b.until.as_deref().unwrap_or_default().into(),
        },
    }
}

/// A translated text for a Slint `Text` that wraps. Slint 1.18.1 lays text out with parley
/// 0.11, which hangs a no-break space (U+00A0) that overflows the line as it hangs a space, and
/// breaks after it: `reicht nur noch 11` / `min`. A four-per-em space (U+2005, about as wide)
/// is no space to parley, and the word joiner (U+2060) after it takes away its break
/// opportunity (UAX #14 LB11), so a number keeps its unit and a French colon its word.
pub fn wrapping(text: &str) -> SharedString {
    if text.contains('\u{A0}') {
        text.replace('\u{A0}', "\u{2005}\u{2060}").into()
    } else {
        text.into()
    }
}

/// One "Also tracked" line.
fn also_line_data(line: &AlsoLine) -> ui::AlsoLineData {
    ui::AlsoLineData {
        glyph: glyph_data(&line.glyph),
        label: wrapping(&line.label),
        value: line.value.as_str().into(),
        value_semibold: line.value_semibold,
        time_glyph: match line.time.glyph {
            None => ui::Glyph::None,
            Some(GlyphKind::Icon(Icon::Reset)) => ui::Glyph::Reset,
            Some(GlyphKind::Icon(_)) => ui::Glyph::None,
            Some(GlyphKind::Severity(s)) => severity_glyph(Some(s)),
        },
        time_text: line.time.text.as_str().into(),
        time_semibold: line.time.semibold,
        time_dim: !matches!(
            line.time.role,
            ColorRole::TextPrimary | ColorRole::AccentText
        ),
        time_link: line.time.role == ColorRole::AccentText,
    }
}

/// Sets every hover card property from the model at the window's `scale` (bars W 296, rowH 11,
/// calm fill TextPrimary). A meter block's `tone` is its bar's fill role (Caution → caution,
/// Critical → critical, Stale → stale, else calm). Shows everything (`also-visible` = every
/// line, the sentence on); the window then drops lines that do not fit (R§8.1).
pub fn set_hover_card(window: &ui::HoverCard, model: &HoverCardModel, scale: f64) {
    window.set_header_glyph(severity_glyph(model.header.glyph));
    window.set_title_text(wrapping(&model.header.title));
    window.set_sentence(wrapping(&model.sentence));
    window.set_show_sentence(true);
    window.set_services(model_rc(
        model
            .services
            .iter()
            .map(|s| ui::CardServiceData {
                glyph: glyph_data(&s.glyph),
                name: s.name.as_str().into(),
                plan: s.plan.as_deref().unwrap_or_default().into(),
                age: s.age.as_str().into(),
                meters: model_rc(s.meters.iter().map(|m| card_meter_data(m, scale)).collect()),
            })
            .collect(),
    ));
    match &model.also {
        Some(also) => {
            window.set_also_header(also.header.as_str().into());
            window.set_also(model_rc(also.lines.iter().map(also_line_data).collect()));
            window.set_also_visible(i32::try_from(also.lines.len()).unwrap_or(i32::MAX));
            window.set_also_more(also.more.as_deref().unwrap_or_default().into());
        }
        None => {
            window.set_also_header(SharedString::new());
            window.set_also(model_rc(Vec::new()));
            window.set_also_visible(0);
            window.set_also_more(SharedString::new());
        }
    }
    window.set_uia_name(model.uia_name.as_str().into());
}

/// An ARGB colour as a Slint colour.
fn color(c: Argb) -> slint::Color {
    slint::Color::from_argb_u8(c.a(), c.r(), c.g(), c.b())
}

/// Sets a window's `Theme` global from the theme (each window has its own global instance). The
/// flyout and the hover card follow the Windows mode (`SystemUsesLightTheme`, F§1.1, R§0).
pub fn set_theme(global: &ui::Theme<'_>, theme: &ThemeInfo) {
    // A Lastdrop theme's colours (themes-spec §1): `has-*` and the colour per role.
    let custom = &theme.custom;
    let role = |r: ColorRole| (custom.color(r).is_some(), color(palette::resolve(r, theme)));
    let (has, c) = role(ColorRole::TextPrimary);
    global.set_has_text_primary(has);
    global.set_custom_text_primary(c);
    let (has, c) = role(ColorRole::TextSecondary);
    global.set_has_text_secondary(has);
    global.set_custom_text_secondary(c);
    let (has, c) = role(ColorRole::Track);
    global.set_has_track(has);
    global.set_custom_track(c);
    let (has, c) = role(ColorRole::Caution);
    global.set_has_caution(has);
    global.set_custom_caution(c);
    let (has, c) = role(ColorRole::Critical);
    global.set_has_critical(has);
    global.set_custom_critical(c);
    let (has, c) = role(ColorRole::Success);
    global.set_has_success(has);
    global.set_custom_success(c);
    let (has, c) = role(ColorRole::FlyoutCardBackground);
    global.set_has_card_fill(has);
    global.set_custom_card_fill(c);
    let (has, c) = role(ColorRole::FlyoutCardStroke);
    global.set_has_card_stroke(has);
    global.set_custom_card_stroke(c);
    let (has, c) = role(ColorRole::Divider);
    global.set_has_divider(has);
    global.set_custom_divider(c);
    let (has, c) = role(ColorRole::BadgeFill);
    global.set_has_badge_fill(has);
    global.set_custom_badge_fill(c);
    // Its layout (themes-spec §2).
    use lastdrop_core::theme::WidgetId;
    global.set_show_plan(custom.shown(WidgetId::Plan));
    global.set_show_age(custom.shown(WidgetId::Age));
    global.set_show_spark(custom.shown(WidgetId::Sparkline));
    global.set_show_resets(custom.shown(WidgetId::Resets));
    global.set_show_bars(custom.shown(WidgetId::Bars));
    global.set_show_trouble(custom.shown(WidgetId::Trouble));
    global.set_header_order(ModelRc::new(VecModel::from(
        custom.header.map(i32::from).to_vec(),
    )));
    global.set_compact(custom.compact);
    global.set_dark(theme.taskbar_dark);
    global.set_high_contrast(theme.high_contrast.is_some());
    global.set_accent_fill(color(palette::resolve(ColorRole::AccentFill, theme)));
    global.set_accent_text(color(palette::resolve(ColorRole::AccentText, theme)));
    if let Some(hc) = theme.high_contrast {
        global.set_hc_window(color(hc.window));
        global.set_hc_window_text(color(hc.window_text));
        global.set_hc_highlight(color(hc.highlight));
        global.set_hc_highlight_text(color(hc.highlight_text));
        global.set_hc_gray_text(color(hc.gray_text));
        global.set_hc_hotlight(color(hc.hotlight));
    }
}

/// The tray icon image for `model` at the taskbar's `dpi` (`lastdrop_win::trayicon::render`).
pub fn tray_icon_image(
    model: &TrayModel,
    dpi: u32,
    theme: &ThemeInfo,
    render: &RenderFactory,
) -> Result<TrayImage, AppError> {
    let size = lastdrop_win::trayicon::icon_size(dpi);
    Ok(lastdrop_win::trayicon::render(model, size, theme, render)?)
}

#[cfg(test)]
mod tests {
    use lastdrop_core::model::ProviderId;

    use super::*;

    #[test]
    fn a_wrapping_text_keeps_its_no_break_spaces_together() {
        let kept = "\u{2005}\u{2060}";
        assert_eq!(
            wrapping("Claude\u{A0}: seit 47\u{A0}min").as_str(),
            format!("Claude{kept}: seit 47{kept}min")
        );
        assert_eq!(
            wrapping("runs out in 11 min").as_str(),
            "runs out in 11 min"
        );

        // The German last credit's title, which wrapped between `11` and `min`.
        let demo = crate::demo::Demo::scenario(false, crate::demo::Scenario::LastCredit)
            .in_language(lastdrop_core::grammar::Language::German);
        let title = demo.hover_card().header.title;
        assert!(title.ends_with("11\u{A0}min"), "{title}");
        assert!(wrapping(&title).ends_with(&format!("11{kept}min")));
    }

    #[test]
    fn glyphs_join_their_paths() {
        let codex = glyph_data(&ProviderGlyph::Drawn(ProviderId::Codex));
        assert!(codex.commands.contains("M3.35 4.35"));
        assert!(codex.commands.starts_with("M3.2 1.4H8.8"));
        assert!((codex.stroke - 1.05).abs() < 1e-6);
        assert!(codex.round_caps && codex.round_joins);
        let mono = glyph_data(&ProviderGlyph::Monogram("Cu".to_owned()));
        assert_eq!(mono.monogram.as_str(), "Cu");
        assert!(mono.commands.is_empty());
    }
}
