//! Buttons, badges, banners and the small layout pieces every view shares.
//!
//! The styles mirror `desktop/ui/src/app.css`: same radii, same border
//! colors, same muted/ok/warn/bad tones.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, CursorStyle, FocusHandle, FontWeight, Hsla, IntoElement, SharedString, Window,
    div, px, rems,
};

use crate::theme;

/// The semantic tone of a badge or status pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Neutral — muted text, plain border.
    Neutral,
    /// Healthy.
    Ok,
    /// Degraded but usable.
    Warn,
    /// Broken.
    Bad,
}

impl Tone {
    /// The color of this tone.
    pub fn color(self) -> Hsla {
        match self {
            Tone::Neutral => theme::muted(),
            Tone::Ok => theme::ok(),
            Tone::Warn => theme::warn(),
            Tone::Bad => theme::bad(),
        }
    }
}

/// One 16px line grid for the router's sections. No icon-font dependency.
fn nav_icon(key: &str, active: bool) -> impl IntoElement + use<> {
    let strokes: &'static [&[(u8, u8)]] = match key {
        "Auto" => &[
            &[(1, 12), (5, 12), (11, 4), (15, 4)],
            &[(11, 1), (15, 4), (11, 7)],
            &[(1, 4), (5, 4), (7, 7)],
            &[(10, 10), (11, 12), (15, 12)],
        ],
        "Overview" => &[
            &[(2, 2), (7, 2), (7, 9), (2, 9), (2, 2)],
            &[(10, 2), (14, 2), (14, 6), (10, 6), (10, 2)],
            &[(2, 12), (7, 12), (7, 14), (2, 14), (2, 12)],
            &[(10, 9), (14, 9), (14, 14), (10, 14), (10, 9)],
        ],
        "Combos" => &[
            &[(1, 8), (5, 8), (9, 4), (14, 4)],
            &[(5, 8), (9, 12), (14, 12)],
            &[(11, 1), (14, 4), (11, 7)],
            &[(11, 9), (14, 12), (11, 15)],
        ],
        "Providers" => &[
            &[(2, 2), (14, 2), (14, 7), (2, 7), (2, 2)],
            &[(2, 9), (14, 9), (14, 14), (2, 14), (2, 9)],
            &[(4, 4), (6, 4)],
            &[(4, 11), (6, 11)],
        ],
        "Models & Limits" => &[
            &[(1, 5), (8, 1), (15, 5), (8, 9), (1, 5)],
            &[(1, 8), (8, 12), (15, 8)],
            &[(1, 11), (8, 15), (15, 11)],
        ],
        "Keys" => &[
            &[
                (9, 9),
                (6, 9),
                (6, 12),
                (4, 12),
                (4, 14),
                (1, 14),
                (1, 11),
                (7, 5),
                (7, 3),
                (9, 1),
                (12, 1),
                (15, 4),
                (15, 6),
                (12, 9),
                (9, 9),
            ],
            &[(10, 4), (12, 6)],
        ],
        "Usage" => &[
            &[(2, 2), (2, 14), (15, 14)],
            &[(5, 11), (5, 7)],
            &[(9, 11), (9, 2)],
            &[(13, 11), (13, 5)],
        ],
        "Logs" => &[
            &[(2, 4), (4, 4)],
            &[(6, 4), (14, 4)],
            &[(2, 8), (4, 8)],
            &[(6, 8), (14, 8)],
            &[(2, 12), (4, 12)],
            &[(6, 12), (14, 12)],
        ],
        "Playground" => &[&[(2, 3), (7, 8), (2, 13)], &[(8, 13), (15, 13)]],
        "Sign out" => &[
            &[(8, 2), (2, 2), (2, 14), (8, 14)],
            &[(6, 8), (15, 8)],
            &[(11, 4), (15, 8), (11, 12)],
        ],
        _ => &[&[(3, 13), (13, 3), (5, 3)], &[(13, 3), (13, 11)]],
    };
    gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let mut path = gpui::PathBuilder::stroke(px(1.4));
            for stroke in strokes {
                for (index, &(x, y)) in stroke.iter().enumerate() {
                    let point = bounds.origin + gpui::point(px(x as f32), px(y as f32));
                    if index == 0 {
                        path.move_to(point);
                    } else {
                        path.line_to(point);
                    }
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(
                    path,
                    if active {
                        theme::paper()
                    } else {
                        theme::muted()
                    },
                );
            }
        },
    )
    .size(px(16.))
    .flex_none()
}

/// The key names the icon, interaction state and debug selector, not the copy.
pub fn nav_entry(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    focus: Option<FocusHandle>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let key = key.into();
    let selector = nav_selector(&key);
    let base_bg = if active {
        theme::selected()
    } else {
        theme::bg()
    };
    div()
        .id(theme::element_id(format!("nav:{key}")))
        .focusable()
        .tab_stop(true)
        .when_some(focus, |row, focus| row.track_focus(&focus))
        .focus(|style| style.shadow(theme::focus_ring()))
        .relative()
        .flex()
        .items_center()
        .px_2()
        .py_1()
        .gap_2()
        .min_h(rems(2.25))
        .flex_none()
        .rounded(px(theme::RADIUS_SM))
        .text_size(rems(14.0 / 16.0))
        .line_height(rems(20.0 / 16.0))
        .text_color(if active {
            theme::paper()
        } else {
            theme::muted()
        })
        .when(active, |row| {
            row.font_weight(FontWeight::SEMIBOLD).child(
                div()
                    .absolute()
                    .left_0()
                    .top_2()
                    .bottom_2()
                    .w(px(2.0))
                    .bg(theme::paper()),
            )
        })
        .bg(base_bg)
        .hover(move |style| {
            style
                .bg(if active { base_bg } else { theme::raised() })
                .text_color(theme::paper())
        })
        .cursor(CursorStyle::PointingHand)
        .debug_selector(move || selector.clone())
        .on_click(move |_event, window, cx| on_click(window, cx))
        .child(nav_icon(&key, active))
        .child(div().min_w_0().child(label.into()))
}

/// A secondary button.
///
/// `key` names the button. It has to be the same on every frame — gpui keeps
/// the click state under the element id — and it has to differ between two
/// buttons that live in the same list.
pub fn button(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let label = label.into();
    let key = key.into();
    let selector = button_selector(&key);
    div()
        .id(theme::element_id(key))
        .flex()
        .items_center()
        .justify_center()
        .min_h(rems(2.0))
        .py_1()
        .px(px(12.0))
        .focusable()
        .tab_stop(true)
        .focus(|style| style.shadow(theme::focus_ring()))
        .rounded(px(theme::RADIUS_SM))
        .border_1()
        .border_color(theme::control())
        .bg(theme::raised())
        .text_size(rems(14.0 / 16.0))
        .line_height(rems(20.0 / 16.0))
        .text_color(theme::text())
        .hover(|style| style.bg(theme::selected()))
        .cursor(CursorStyle::PointingHand)
        .debug_selector(move || selector.clone())
        .on_click(move |_event, window, cx| on_click(window, cx))
        .child(label)
}

/// The debug selector of the button with the given key.
///
/// A button is found in a headless test by its key: `debug_bounds("button:Refresh")`
/// returns the button's rectangle, and a click at its centre goes through the
/// real hit-testing path. Outside a test build the selector is a no-op — gpui
/// compiles the recording version only with its `test-support` feature.
pub fn button_selector(key: &str) -> String {
    format!("button:{key}")
}

/// The debug selector of a sidebar entry with the given label.
///
/// The counterpart of [`button_selector`] for the navigation.
pub fn nav_selector(label: &str) -> String {
    format!("nav:{label}")
}

/// The primary action button. A disabled button does not react to clicks.
///
/// `key` names the button — see [`button`].
pub fn primary_button(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(theme::element_id(key))
        .flex()
        .items_center()
        .justify_center()
        .px(px(16.))
        .min_h(rems(2.25))
        .py_1()
        .border_1()
        .border_color(gpui::transparent_black())
        .rounded(px(theme::RADIUS_SM))
        .bg(if enabled {
            theme::paper()
        } else {
            theme::selected()
        })
        .text_size(rems(14.0 / 16.0))
        .line_height(rems(20.0 / 16.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if enabled { theme::bg() } else { theme::muted() })
        .when(enabled, |this| {
            this.focusable()
                .tab_stop(true)
                .focus(|style| style.shadow(theme::focus_ring()))
                .cursor(CursorStyle::PointingHand)
                .on_click(move |_event, window, cx| on_click(window, cx))
        })
        .child(label.into())
}

/// A small status pill.
pub fn badge(label: impl Into<SharedString>, tone: Tone) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .px(px(7.0))
        .py(px(1.0))
        .rounded(px(theme::RADIUS_SM))
        .text_size(rems(12.0 / 16.0))
        .line_height(rems(1.0))
        .text_color(tone.color())
        .child(label.into())
}

/// A status pill that keeps the width of its text.
///
/// [`badge`] is a block-level box, so inside a table cell it stretches to the
/// whole column and the text sits at its left edge. This one is sized by its
/// content — the pill of a table row looks like a pill, not like a field.
pub fn compact_badge(label: impl Into<SharedString>, tone: Tone) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .px(px(8.0))
        .py(px(2.0))
        .rounded(px(theme::RADIUS_SM))
        .text_size(rems(12.0 / 16.0))
        .line_height(rems(1.0))
        .text_color(tone.color())
        .child(label.into())
        .into_any_element()
}

/// A table button that keeps the width of its text.
///
/// The rows of every table carry their own actions, and they have to look
/// like one family: the same height, the same radius, the same type size. A
/// disabled button stays visible but dead — the row is saving.
pub fn compact_button(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let key = key.into();
    let label = label.into();
    let base = div()
        .id(theme::element_id(key))
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .min_h(rems(1.5))
        .px(px(10.0))
        .rounded(px(theme::RADIUS_SM))
        .border_1()
        .border_color(if enabled {
            theme::control()
        } else {
            theme::rule()
        })
        .bg(theme::raised())
        .text_size(rems(12.0 / 16.0))
        .line_height(rems(1.0))
        .text_color(if enabled {
            theme::text()
        } else {
            theme::muted()
        });

    if enabled {
        base.focusable()
            .tab_stop(true)
            .focus(|style| style.shadow(theme::focus_ring()))
            .hover(|style| style.bg(theme::panel_2()))
            .cursor(CursorStyle::PointingHand)
            .on_click(move |_event, window, cx| on_click(window, cx))
            .child(label)
            .into_any_element()
    } else {
        base.child(label).into_any_element()
    }
}

/// A bordered panel.
#[allow(dead_code)] // part of the widget kit — the plain `.card` of the CSS bundle
pub fn card(child: impl IntoElement) -> impl IntoElement {
    div()
        .bg(theme::panel())
        .border_1()
        .border_color(theme::border())
        .rounded(px(theme::RADIUS))
        .p(px(12.0))
        .px(px(14.0))
        .child(child)
}

/// A section heading inside the current page.
pub fn section_title(title: impl Into<SharedString>) -> impl IntoElement {
    div()
        .mt(px(8.0))
        .mb(px(4.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(15.0))
        .text_color(theme::text())
        .child(title.into())
}

/// The page heading and its muted subtitle.
pub fn page_header(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .mb(px(4.0))
        .child(
            div()
                .text_size(rems(1.5))
                .line_height(rems(30.0 / 16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(title.into()),
        )
        .child(
            div()
                .text_size(rems(12.0 / 16.0))
                .line_height(rems(1.0))
                .text_color(theme::muted())
                .child(subtitle.into()),
        )
}

/// A failure banner. Keep the surface neutral; the rule carries the tone.
pub fn error_banner(message: impl Into<SharedString>) -> impl IntoElement {
    div()
        .mx(px(theme::CONTENT_PADDING_X))
        .mt(px(theme::CONTENT_PADDING_Y))
        .mb(px(14.0))
        .p(px(9.0))
        .px(px(12.0))
        .rounded(px(theme::RADIUS))
        .border_l_2()
        .border_color(theme::failure())
        .bg(theme::raised())
        .text_size(rems(14.0 / 16.0))
        .line_height(rems(20.0 / 16.0))
        .text_color(theme::paper())
        .child(message.into())
}

/// A success banner.
pub fn notice_banner(message: impl Into<SharedString>) -> impl IntoElement {
    div()
        .mx(px(theme::CONTENT_PADDING_X))
        .mt(px(theme::CONTENT_PADDING_Y))
        .mb(px(14.0))
        .p(px(9.0))
        .px(px(12.0))
        .rounded(px(theme::RADIUS))
        .border_l_2()
        .border_color(theme::control())
        .bg(theme::raised())
        .text_size(rems(14.0 / 16.0))
        .line_height(rems(20.0 / 16.0))
        .text_color(theme::paper())
        .child(message.into())
}

/// The "nothing here" placeholder.
pub fn empty_state(message: impl Into<SharedString>) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .py(px(24.0))
        .text_size(px(13.0))
        .text_color(theme::muted())
        .child(message.into())
}

/// Monospaced text — ids, key prefixes, code.
pub fn mono(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .font(gpui::font(theme::MONO_FAMILY))
        .text_size(px(12.0))
        .text_color(theme::text())
        .child(text.into())
}

/// A muted paragraph.
pub fn muted(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .text_size(px(13.0))
        .text_color(theme::muted())
        .child(text.into())
}

/// A right-aligned number, tabular like the CSS `td.num`.
pub fn number(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .text_size(px(13.0))
        .text_color(theme::text())
        .font(gpui::font(theme::MONO_FAMILY))
        .text_align(gpui::TextAlign::Right)
        .child(text.into())
}
