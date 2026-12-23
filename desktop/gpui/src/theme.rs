//! Dead-code warnings are expected here: the palette is a shared
//! surface — a view that does not use a colour today still may.
#![allow(dead_code)]

//! Palette and metrics for the native dashboard.
//!
//! Every color mirrors a CSS custom property of the Svelte bundle
//! (`desktop/ui/src/app.css`), so the GPUI shell and the web dashboard stay
//! the same product instead of two look-alikes.

use gpui::{ElementId, Hsla, SharedString, rgb, rgba};

/// Convert a packed `0xRRGGBB` literal into an opaque [`Hsla`].
fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

// The dark working palette. Keep the roles in sync with app.css.
pub fn bg() -> Hsla {
    color(0x0b0b0b)
}
pub fn raised() -> Hsla {
    color(0x171717)
}
pub fn rule() -> Hsla {
    color(0x303030)
}
pub fn control() -> Hsla {
    color(0x797979)
}
pub fn paper() -> Hsla {
    color(0xf5f5f5)
}
pub fn muted() -> Hsla {
    color(0xa3a3a3)
}
pub fn selected() -> Hsla {
    color(0x292929)
}
/// Only for the confirmed success of a specific request, never for availability.
pub fn signal() -> Hsla {
    color(0xc6ff00)
}
pub fn pending() -> Hsla {
    color(0x62ccfa)
}
pub fn limit() -> Hsla {
    color(0xffb45d)
}
pub fn failure() -> Hsla {
    color(0xff786d)
}

// Compatibility roles for views. Neither the general accent nor generic OK
// are evidence that an individual request succeeded.
pub fn panel() -> Hsla {
    raised()
}
pub fn panel_2() -> Hsla {
    selected()
}
pub fn border() -> Hsla {
    rule()
}
pub fn text() -> Hsla {
    paper()
}
pub fn accent() -> Hsla {
    color(0x4f8cff)
}
pub fn ok() -> Hsla {
    color(0x3fb950)
}
pub fn warn() -> Hsla {
    limit()
}
pub fn bad() -> Hsla {
    failure()
}

/// The accent at low opacity, for selections and chart tracks.
pub fn accent_faint() -> Hsla {
    rgba(0x4f8cff33).into()
}

pub fn bad_faint() -> Hsla {
    failure().opacity(0.14)
}
pub fn ok_faint() -> Hsla {
    ok().opacity(0.12)
}

/// A 2px focus ring with a 2px dark gap, outside the control's border.
pub fn focus_ring() -> Vec<gpui::BoxShadow> {
    [(paper(), 4.0), (bg(), 2.0)]
        .into_iter()
        .map(|(color, spread)| gpui::BoxShadow {
            color,
            offset: gpui::point(gpui::px(0.0), gpui::px(0.0)),
            blur_radius: gpui::px(0.0),
            spread_radius: gpui::px(spread),
        })
        .collect()
}

pub const SIDEBAR_WIDTH: f32 = 184.0;
pub const CONTENT_PADDING_X: f32 = 24.0;
pub const CONTENT_PADDING_Y: f32 = 24.0;
pub const COLUMN_GAP: f32 = 16.0;
pub const ROW_HEIGHT: f32 = 36.0;
pub const DENSE_ROW_HEIGHT: f32 = 32.0;
pub const RADIUS: f32 = 3.0;
pub const RADIUS_SM: f32 = RADIUS;

/// Monospace family for ids, key prefixes and code.
pub const MONO_FAMILY: &str = "SF Mono";
/// Fallback monospace family, used when the first one is unavailable.
pub const MONO_FALLBACK: &str = "Menlo";

/// `true` when the failure was an authentication rejection, i.e. the operator
/// key has to be entered again.
pub fn is_auth_error(error: &crate::api::ApiError) -> bool {
    matches!(error.status, 401 | 403)
}

/// A stable element id.
///
/// gpui keeps the interactive state of an element — the pending mouse-down,
/// the hover state, the focus — **under the element's id**, and it looks that
/// state up again on the next frame. An id that changes with every render
/// therefore loses the state between the mouse-down and the mouse-up, and the
/// click never arrives.
///
/// So every id in this crate is built from a name that means the same thing
/// on every frame. Where several instances of one widget live in a list, the
/// name carries the row's key: `element_id(format!("providers-toggle-{id}"))`.
pub fn element_id(name: impl Into<SharedString>) -> ElementId {
    ElementId::named_usize(name, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_palette_matches_web_tokens() {
        let css = include_str!("../../ui/src/app.css");
        for (role, value) in [
            ("bg", bg()),
            ("raised", raised()),
            ("rule", rule()),
            ("control", control()),
            ("paper", paper()),
            ("muted", muted()),
            ("selected", selected()),
            ("signal", signal()),
            ("pending", pending()),
            ("limit", limit()),
            ("failure", failure()),
            ("accent", accent()),
            ("ok", ok()),
        ] {
            let prefix = format!("--{role}: #");
            let hex = css
                .lines()
                .find_map(|line| line.trim().strip_prefix(&prefix))
                .unwrap_or_else(|| panic!("missing web token: {role}"));
            assert_eq!(
                color(u32::from_str_radix(hex.trim_end_matches(';'), 16).unwrap()),
                value,
                "{role}"
            );
        }
        assert_ne!(signal(), accent());
        assert_ne!(signal(), ok());
    }
}
