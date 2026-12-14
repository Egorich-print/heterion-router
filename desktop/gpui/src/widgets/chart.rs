//! Charts.
//!
//! The usage view shows how much each provider and each model was used. A
//! horizontal bar chart drawn with plain divs is enough for that, and it keeps
//! the dashboard free of a plotting dependency.
//!
//! The time series and the ring below are the general charts the redesigned
//! Overview and Usage screens share. They draw on a gpui canvas, so they need
//! no plotting crate: axes, grid, line runs, bars and ring sectors are painted
//! by hand from geometry that is computed and unit-tested without a window.
//!
//! Three rules the data model keeps:
//!
//! - a bucket with no recorded events is a gap, not a zero: the line breaks,
//!   the bar is missing and the table shows a dash;
//! - values are plotted from zero, so a bar length never lies about a ratio;
//! - a series with no points renders an empty state instead of an axis that
//!   looks like measured zero usage.

// Dead-code warnings are expected here, as in theme.rs: the general chart is
// the shared surface of the M2a Overview and Usage redesign. This module and
// its tests land first; the two views adopt it in parallel.
#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Corners, FontWeight, Hsla, IntoElement, MouseMoveEvent,
    PathBuilder, Pixels, Point, ShapedLine, SharedString, TextAlign, TextRun, Window, canvas, div,
    fill, font, point, px,
};

use crate::theme;

/// One bar of a chart.
#[derive(Debug, Clone)]
pub struct BarItem {
    /// The label under the bar.
    pub label: String,
    /// The value the bar length is proportional to.
    pub value: f64,
    /// An optional caption next to the value.
    pub caption: Option<String>,
}

impl BarItem {
    /// A bar with a value and a label.
    pub fn new(label: impl Into<String>, value: f64) -> Self {
        Self {
            label: label.into(),
            value,
            caption: None,
        }
    }

    /// Add a caption, e.g. the request count behind the bar.
    pub fn with_caption(mut self, caption: impl Into<String>) -> Self {
        self.caption = Some(caption.into());
        self
    }
}

/// A horizontal bar chart.
pub fn bar_chart(items: Vec<BarItem>) -> impl IntoElement {
    let max = items
        .iter()
        .map(|item| item.value)
        .fold(0.0_f64, |acc, value| acc.max(value));

    div()
        .flex()
        .flex_col()
        .gap_2()
        .children(items.into_iter().map(|item| {
            let fraction = if max > 0.0 { item.value / max } else { 0.0 };
            // gpui::relative takes a *fraction* of the parent (1.0 = 100%),
            // not a percentage.
            let width = fraction.clamp(0.0, 1.0) as f32;

            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .text_size(px(12.0))
                        .text_color(theme::text())
                        .child(item.label.clone())
                        .child(
                            item.caption
                                .clone()
                                .map(|caption| {
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme::muted())
                                        .child(caption)
                                })
                                .unwrap_or_else(|| div()),
                        ),
                )
                .child(
                    div()
                        .h(px(8.0))
                        .w_full()
                        .rounded(px(4.0))
                        .bg(theme::panel_2())
                        .child(
                            div()
                                .h(px(8.0))
                                .w(gpui::relative(width))
                                .rounded(px(4.0))
                                .bg(theme::accent()),
                        ),
                )
        }))
}

// ---------------------------------------------------------------------------
// The general charts: a time series and a ring.
// ---------------------------------------------------------------------------

/// The series colours, in the order a chart consumes them.
///
/// These are the candidates for the shared series tokens of the redesign; they
/// live here because theme.rs is owned by another task.
pub fn series_color(index: usize) -> Hsla {
    const PALETTE: [u32; 6] = [
        0x4f8cff, // accent blue
        0x3fb950, // green
        0xa371f7, // violet
        0xd29922, // amber
        0x39c5cf, // teal
        0xdb61a2, // pink
    ];
    gpui::rgb(PALETTE[index % PALETTE.len()]).into()
}

/// One bucket of a time series.
#[derive(Debug, Clone)]
pub struct ChartPoint {
    /// Start of the bucket, unix seconds (inclusive).
    pub start: i64,
    /// End of the bucket, unix seconds (exclusive).
    pub end: i64,
    /// The value the chart plots.
    pub value: f64,
    /// Whether the gateway recorded this bucket at all.
    ///
    /// A bucket inside the window with no recorded events is a measured zero
    /// (present, value 0). A bucket whose data is unavailable is a gap: the
    /// line breaks and the table shows a dash.
    pub present: bool,
}

impl ChartPoint {
    /// A measured bucket.
    pub fn new(start: i64, end: i64, value: f64) -> Self {
        Self {
            start,
            end,
            value,
            present: true,
        }
    }

    /// A bucket with no data: the series is interrupted here.
    pub fn gap(start: i64, end: i64) -> Self {
        Self {
            start,
            end,
            value: 0.0,
            present: false,
        }
    }
}

/// One series of a time chart.
#[derive(Debug, Clone)]
pub struct ChartSeries {
    /// The name shown in the legend and the table header.
    pub name: SharedString,
    /// The series colour.
    pub color: Hsla,
    /// The unit shown after the value, for example "req" or "tok".
    pub unit: Option<SharedString>,
    /// The buckets, oldest first.
    pub points: Vec<ChartPoint>,
}

impl ChartSeries {
    /// A series with one colour and its buckets.
    pub fn new(name: impl Into<SharedString>, color: Hsla, points: Vec<ChartPoint>) -> Self {
        Self {
            name: name.into(),
            color,
            unit: None,
            points,
        }
    }

    /// Add the unit shown after the values of this series.
    pub fn with_unit(mut self, unit: impl Into<SharedString>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    /// The sum of the measured buckets.
    ///
    /// Gaps and non-finite values are left out: a missing observation must not
    /// be added as a zero, and must not poison the total either.
    pub fn total(&self) -> f64 {
        self.points
            .iter()
            .filter(|point| point.present && point.value.is_finite())
            .map(|point| point.value)
            .sum()
    }

    /// Whether the series has no buckets at all.
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// How a time series is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChartMark {
    /// A line that breaks at gaps.
    #[default]
    Line,
    /// Grouped bars, one group per bucket.
    Bar,
}

/// The presentation of a time chart.
#[derive(Debug, Clone)]
pub struct TimeChartOptions {
    /// A stable element id. It has to differ between two charts on one screen.
    pub key: SharedString,
    /// The mark the chart draws.
    pub mark: ChartMark,
    /// The height of the plot in pixels.
    pub height: f32,
    /// The bucket the pointer or the keyboard has selected.
    pub selected: Option<usize>,
}

impl TimeChartOptions {
    /// A line chart with the default height.
    pub fn new(key: impl Into<SharedString>) -> Self {
        Self {
            key: key.into(),
            mark: ChartMark::Line,
            height: 200.0,
            selected: None,
        }
    }

    /// Draw bars instead of a line.
    pub fn with_mark(mut self, mark: ChartMark) -> Self {
        self.mark = mark;
        self
    }

    /// Set the plot height in pixels.
    pub fn with_height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    /// Mark one bucket as selected (hover or keyboard).
    pub fn with_selected(mut self, selected: Option<usize>) -> Self {
        self.selected = selected;
        self
    }
}

/// A time chart on a native canvas.
///
/// on_select fires with the bucket under the pointer, and with None when the
/// pointer leaves the plot: the caller stores the index and passes it back
/// through TimeChartOptions::with_selected. The readout line above the plot
/// then shows that bucket's label and every series value, which is also what
/// the keyboard selection shows.
///
/// A chart with no buckets renders an empty state, not an empty axis.
pub fn time_series_chart<F>(
    series: &[ChartSeries],
    bucket_seconds: i64,
    options: TimeChartOptions,
    on_select: F,
) -> AnyElement
where
    F: Fn(Option<usize>, &mut Window, &mut App) + 'static,
{
    let count = point_count(series);
    if count == 0 {
        return super::controls::empty_state("Нет данных в этом окне").into_any_element();
    }

    let TimeChartOptions {
        key,
        mark,
        height,
        selected,
    } = options;
    let height = height.max(40.0);
    let data: Vec<ChartSeries> = series.to_vec();
    let readout = readout_row(series, bucket_seconds, selected);

    let bounds_slot: Rc<RefCell<Option<Bounds<Pixels>>>> = Rc::new(RefCell::new(None));
    let on_select = Rc::new(on_select);

    let plot = canvas(
        {
            let slot = bounds_slot.clone();
            move |bounds, _window, _cx| {
                *slot.borrow_mut() = Some(bounds);
                let frame =
                    PlotFrame::from_chart(bounds.size.width.into(), bounds.size.height.into());
                let (axis_max, ticks) = axis_ticks(max_value(&data), 4);
                Prepared {
                    count,
                    frame,
                    axis_max,
                    ticks,
                    series: data,
                }
            }
        },
        move |bounds, prepared, window, cx| {
            paint_time_series(
                bounds,
                &prepared,
                mark,
                selected,
                bucket_seconds,
                window,
                cx,
            );
        },
    )
    .w_full()
    .h(px(height));

    let hit_slot = bounds_slot.clone();
    let hit_select = on_select.clone();
    let leave_select = on_select.clone();
    let keyboard_select = on_select;

    div()
        .flex()
        .flex_col()
        .gap_2()
        .w_full()
        .child(readout)
        .child(
            div()
                .id(theme::element_id(key))
                .focusable()
                .tab_stop(true)
                .border_1()
                .border_color(gpui::transparent_black())
                .focus(|style| style.border_color(theme::accent()))
                .w_full()
                .rounded(px(4.0))
                .on_key_down(
                    move |event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut App| {
                        let delta = match event.keystroke.key.as_str() {
                            "left" | "down" => -1,
                            "right" | "up" => 1,
                            _ => return,
                        };
                        cx.stop_propagation();
                        let next = step_selection(selected, count, delta);
                        if next != selected {
                            (*keyboard_select)(next, window, cx);
                        }
                    },
                )
                .on_mouse_move(
                    move |event: &MouseMoveEvent, window: &mut Window, cx: &mut App| {
                        let bounds = *hit_slot.borrow();
                        let Some(bounds) = bounds else {
                            return;
                        };
                        let local_x = (event.position.x - bounds.origin.x).into();
                        let local_y: f32 = (event.position.y - bounds.origin.y).into();
                        let frame = PlotFrame::from_chart(
                            bounds.size.width.into(),
                            bounds.size.height.into(),
                        );
                        let index = if (frame.top..=frame.bottom()).contains(&local_y) {
                            bucket_index_at(local_x, frame, count)
                        } else {
                            None
                        };
                        // Only a change is reported: the pointer moves far
                        // more often than it crosses a bucket boundary.
                        if index != selected {
                            (*hit_select)(index, window, cx);
                        }
                    },
                )
                .on_hover(move |hovered: &bool, window: &mut Window, cx: &mut App| {
                    if !*hovered && selected.is_some() {
                        (*leave_select)(None, window, cx);
                    }
                })
                .child(plot),
        )
        .into_any_element()
}

/// One slice of a ring chart.
#[derive(Debug, Clone)]
pub struct RingSlice {
    /// The label of the slice.
    pub label: SharedString,
    /// The value the slice angle is proportional to.
    pub value: f64,
    /// The slice colour.
    pub color: Hsla,
}

impl RingSlice {
    /// A slice with a label, a value and a colour.
    pub fn new(label: impl Into<SharedString>, value: f64, color: Hsla) -> Self {
        Self {
            label: label.into(),
            value,
            color,
        }
    }
}

/// Keep the largest slices and fold the rest into one exact remainder.
///
/// The sort is by value, largest first, and stable, so equal values keep the
/// order the caller sent: the remainder and the slice order are deterministic.
/// Non-positive and non-finite values are dropped: they have no angle.
pub fn top_with_other(mut items: Vec<RingSlice>, top: usize) -> Vec<RingSlice> {
    items.retain(|slice| slice.value.is_finite() && slice.value > 0.0);
    // A stable sort by value: equal values keep the caller's order, so the
    // slice order and the remainder are deterministic.
    items.sort_by(|left, right| right.value.total_cmp(&left.value));

    let top = top.max(1);
    if items.len() <= top {
        return items;
    }
    let rest = items.split_off(top);
    let remainder: f64 = rest.iter().map(|slice| slice.value).sum();
    items.push(RingSlice::new("Other", remainder, theme::muted()));
    items
}

/// A ring chart with its legend.
///
/// The caller passes slices already folded by top_with_other. center is the
/// value painted in the middle of the ring, caption the word under it.
/// Clicking a legend row calls on_pick with that slice; clicking the selected
/// row again calls it with None, which clears the filter.
///
/// A ring without positive values renders an empty state.
pub fn ring_chart<F>(
    key: impl Into<SharedString>,
    slices: &[RingSlice],
    center: impl Into<SharedString>,
    caption: impl Into<SharedString>,
    selected: Option<usize>,
    diameter: f32,
    on_pick: F,
) -> AnyElement
where
    F: Fn(Option<usize>, &mut Window, &mut App) + 'static,
{
    let key = key.into();
    let center = center.into();
    let caption = caption.into();
    let diameter = diameter.max(80.0);
    let total: f64 = slices.iter().map(|slice| slice.value).sum();
    if slices.is_empty() || total <= 0.0 {
        return super::controls::empty_state("Нет данных об использовании в этом окне")
            .into_any_element();
    }

    let data: Vec<RingSlice> = slices.to_vec();
    let on_pick = Rc::new(on_pick);

    let plot = canvas(
        {
            let data = data.clone();
            move |bounds, _window, _cx| {
                let width: f32 = bounds.size.width.into();
                let height: f32 = bounds.size.height.into();
                let outer = (width.min(height) * 0.5 - 4.0).max(0.0);
                RingPrepared {
                    center_x: width * 0.5,
                    center_y: height * 0.5,
                    inner: outer * 0.62,
                    outer,
                    sectors: sector_angles(
                        &data.iter().map(|slice| slice.value).collect::<Vec<_>>(),
                    ),
                    slices: data,
                    total,
                }
            }
        },
        move |bounds, prepared, window, cx| {
            paint_ring(bounds, &prepared, selected, &center, &caption, window, cx);
        },
    )
    .w(px(diameter))
    .h(px(diameter));

    let mut legend: Vec<AnyElement> = Vec::with_capacity(data.len());
    for (index, slice) in data.iter().enumerate() {
        let pick = on_pick.clone();
        let active = selected == Some(index);
        legend.push(
            div()
                .id(theme::element_id(format!("{key}:ring:{index}")))
                .flex()
                .items_center()
                .gap_2()
                .px(px(4.0))
                .py(px(3.0))
                .rounded(px(3.0))
                .bg(if active {
                    theme::panel_2()
                } else {
                    gpui::transparent_black()
                })
                .hover(|style| style.bg(theme::panel_2()))
                .cursor(gpui::CursorStyle::PointingHand)
                .on_click(
                    move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                        let next = if active { None } else { Some(index) };
                        (*pick)(next, window, cx);
                    },
                )
                .child(swatch(slice.color))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(px(11.0))
                        .text_color(theme::muted())
                        .child(slice.label.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::text())
                        .child(format_value(slice.value)),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::muted())
                        .child(format_share(slice.value, total)),
                )
                .into_any_element(),
        );
    }

    div()
        .flex()
        .items_center()
        .gap_4()
        .child(plot)
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .flex_1()
                .min_w(px(0.0))
                .children(legend),
        )
        .into_any_element()
}

/// The same buckets as text, for reading a value without pointing at a pixel.
pub fn series_table(series: &[ChartSeries], bucket_seconds: i64) -> AnyElement {
    let count = point_count(series);
    if count == 0 {
        return super::controls::empty_state("Нет данных в этом окне").into_any_element();
    }

    let mut header = vec![header_cell("время".to_string(), false)];
    for item in series {
        header.push(header_cell(item.name.clone(), true));
    }

    let mut rows: Vec<AnyElement> = Vec::with_capacity(count + 1);
    rows.push(chart_header(header));

    for index in 0..count {
        let label = series
            .iter()
            .find_map(|item| {
                item.points
                    .get(index)
                    .map(|bucket| format_bucket_label(bucket.start, bucket_seconds))
            })
            .unwrap_or_else(|| "—".to_string());

        let mut cells = vec![data_text(label, false, false)];
        for item in series {
            let value = match item.points.get(index) {
                Some(bucket) if bucket.present => format_value(bucket.value),
                _ => "—".to_string(),
            };
            cells.push(data_text(value, true, false));
        }
        rows.push(chart_row(cells));
    }

    super::table::table_panel(rows).into_any_element()
}

/// The ring slices as a table: label, value, share.
pub fn ring_table(slices: &[RingSlice], value_label: &'static str) -> AnyElement {
    let total: f64 = slices.iter().map(|slice| slice.value).sum();
    if slices.is_empty() {
        return super::controls::empty_state("Нет данных об использовании в этом окне")
            .into_any_element();
    }

    let header = vec![
        header_cell("категория".to_string(), false),
        header_cell(value_label.to_string(), true),
        header_cell("доля".to_string(), true),
    ];

    let mut rows: Vec<AnyElement> = Vec::with_capacity(slices.len() + 1);
    rows.push(chart_header(header));
    for slice in slices {
        rows.push(chart_row(vec![
            data_cell(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(swatch(slice.color))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme::text())
                            .truncate()
                            .child(slice.label.clone()),
                    )
                    .into_any_element(),
                false,
            ),
            data_text(format_value(slice.value), true, false),
            data_text(format_share(slice.value, total), true, true),
        ]));
    }

    super::table::table_panel(rows).into_any_element()
}

/// Move a selection by one step, for the arrow keys.
///
/// With nothing selected the first step selects the first bucket forward and
/// the last one backward. The result never leaves the series.
pub fn step_selection(current: Option<usize>, count: usize, delta: i32) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match current {
        None => Some(if delta < 0 { count - 1 } else { 0 }),
        Some(index) => {
            let index = index.min(count - 1) as i64;
            let next = (index + delta as i64).clamp(0, count as i64 - 1);
            Some(next as usize)
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering helpers.
// ---------------------------------------------------------------------------

/// A colour swatch for legends and tables.
fn swatch(color: Hsla) -> impl IntoElement {
    div()
        .w(px(9.0))
        .h(px(9.0))
        .rounded(px(2.0))
        .bg(color)
        .flex_shrink_0()
}

/// The legend of a series set: colour, name and the measured total.
fn legend_row(series: &[ChartSeries]) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_3()
        .children(series.iter().map(|item| {
            let unit = item
                .unit
                .clone()
                .map(|unit| format!(" {unit}"))
                .unwrap_or_default();
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(swatch(item.color))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::muted())
                        .child(item.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::text())
                        .child(format!("{}{unit}", format_value(item.total()))),
                )
        }))
        .into_any_element()
}

/// The line above the plot: the selected bucket's values, or the legend.
fn readout_row(series: &[ChartSeries], bucket_seconds: i64, selected: Option<usize>) -> AnyElement {
    if let [item] = series {
        // A single series only needs its unit here, not another window total.
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_x(px(12.0))
            .min_h(px(16.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(swatch(item.color))
                    .child(super::controls::muted(item.name.clone())),
            );
        if let Some(bucket) = selected.and_then(|index| item.points.get(index)) {
            let start = format_bucket_label(bucket.start, bucket_seconds);
            let value = if bucket.present {
                format_value(bucket.value)
            } else {
                "—".to_string()
            };
            let unit = item.unit.as_ref().map_or("", |unit| unit.as_str());
            row = row.child(super::controls::mono(
                format!("{start} UTC · {value} {unit}")
                    .trim_end()
                    .to_string(),
            ));
        }
        return row.into_any_element();
    }

    let Some(index) = selected else {
        return legend_row(series);
    };
    let Some(bucket) = series.iter().find_map(|item| item.points.get(index)) else {
        return legend_row(series);
    };

    let mut cells = vec![
        div()
            .text_size(px(11.0))
            .text_color(theme::text())
            .child(format_bucket_label(bucket.start, bucket_seconds))
            .into_any_element(),
    ];
    for item in series {
        let value = match item.points.get(index) {
            Some(bucket) if bucket.present => format_value(bucket.value),
            _ => "—".to_string(),
        };
        cells.push(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(swatch(item.color))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::muted())
                        .child(item.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::text())
                        .child(value),
                )
                .into_any_element(),
        );
    }

    div()
        .flex()
        .items_center()
        .gap_3()
        .children(cells)
        .into_any_element()
}

/// The bold header of a chart table.
fn chart_header(cells: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .gap_3()
        .w_full()
        .px(px(10.0))
        .py(px(7.0))
        .border_b_1()
        .border_color(theme::border())
        .children(cells)
        .into_any_element()
}

/// One row of a chart table.
fn chart_row(cells: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_3()
        .w_full()
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme::border())
        .children(cells)
        .into_any_element()
}

/// A header cell with the shared column width and alignment.
fn header_cell(text: impl Into<SharedString>, right: bool) -> AnyElement {
    div()
        .flex_1()
        .min_w(px(0.0))
        .truncate()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::muted())
        .text_align(if right {
            TextAlign::Right
        } else {
            TextAlign::Left
        })
        .child(text.into())
        .into_any_element()
}

/// A text cell with the shared column width, alignment and colour.
fn data_text(text: impl Into<SharedString>, right: bool, muted: bool) -> AnyElement {
    div()
        .flex_1()
        .min_w(px(0.0))
        .truncate()
        .text_size(px(11.0))
        .text_color(if muted { theme::muted() } else { theme::text() })
        .text_align(if right {
            TextAlign::Right
        } else {
            TextAlign::Left
        })
        .child(text.into())
        .into_any_element()
}

/// A cell that holds an element rather than plain text.
fn data_cell(child: AnyElement, right: bool) -> AnyElement {
    div()
        .flex_1()
        .min_w(px(0.0))
        .text_align(if right {
            TextAlign::Right
        } else {
            TextAlign::Left
        })
        .child(child)
        .into_any_element()
}

/// The number of buckets the chart draws.
///
/// The longest series wins; a shorter series simply ends, and its missing tail
/// is painted as nothing.
fn point_count(series: &[ChartSeries]) -> usize {
    series
        .iter()
        .map(|item| item.points.len())
        .max()
        .unwrap_or(0)
}

/// The largest measured value, or zero.
fn max_value(series: &[ChartSeries]) -> f64 {
    series
        .iter()
        .flat_map(|item| item.points.iter())
        .filter(|point| point.present && point.value.is_finite() && point.value > 0.0)
        .map(|point| point.value)
        .fold(0.0_f64, f64::max)
}

/// What the canvas prepaint hands to the paint callback.
struct Prepared {
    series: Vec<ChartSeries>,
    count: usize,
    frame: PlotFrame,
    axis_max: f64,
    ticks: Vec<f64>,
}

/// What the ring prepaint hands to the paint callback.
struct RingPrepared {
    center_x: f32,
    center_y: f32,
    inner: f32,
    outer: f32,
    sectors: Vec<Option<(f32, f32)>>,
    slices: Vec<RingSlice>,
    total: f64,
}

/// Room for the value axis labels on the left of the plot.
const PLOT_LEFT: f32 = 48.0;
/// Room after the last bucket on the right.
const PLOT_RIGHT: f32 = 8.0;
/// Room above the plot for the highest grid line.
const PLOT_TOP: f32 = 12.0;
/// Room below the plot for the time labels.
const PLOT_BOTTOM: f32 = 24.0;

/// The rectangle the series is plotted in, in pixels from the canvas origin.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlotFrame {
    left: f32,
    top: f32,
    width: f32,
    height: f32,
}

impl PlotFrame {
    /// The plot area inside a canvas of the given size.
    fn from_chart(width: f32, height: f32) -> Self {
        Self {
            left: PLOT_LEFT,
            top: PLOT_TOP,
            width: (width - PLOT_LEFT - PLOT_RIGHT).max(0.0),
            height: (height - PLOT_TOP - PLOT_BOTTOM).max(0.0),
        }
    }

    fn right(&self) -> f32 {
        self.left + self.width
    }

    fn bottom(&self) -> f32 {
        self.top + self.height
    }
}

/// The y position of a value inside the plot.
fn y_for(value: f64, axis_max: f64, frame: PlotFrame) -> f32 {
    if !value.is_finite() || !axis_max.is_finite() || axis_max <= 0.0 || frame.height <= 0.0 {
        return frame.bottom();
    }
    let ratio = (value / axis_max).clamp(0.0, 1.0) as f32;
    frame.bottom() - ratio * frame.height
}

/// The x position of the centre of a bucket.
fn x_center(index: usize, count: usize, frame: PlotFrame) -> f32 {
    if count == 0 {
        return frame.left;
    }
    let slot = frame.width / count as f32;
    frame.left + (index as f32 + 0.5) * slot
}

/// The bounds of one bar of a grouped bar chart.
#[allow(clippy::too_many_arguments)]
fn bar_bounds(
    index: usize,
    series_index: usize,
    series_count: usize,
    count: usize,
    frame: PlotFrame,
    value: f64,
    axis_max: f64,
) -> (f32, f32, f32, f32) {
    if count == 0 || frame.width <= 0.0 {
        return (frame.left, frame.bottom(), 0.0, 0.0);
    }
    let slot = frame.width / count as f32;
    // A fifth of the slot on each side keeps two buckets apart; the rest is
    // divided between the series of the group.
    let inset = slot * 0.15;
    let series_count = series_count.max(1);
    let bar_width = (slot - inset * 2.0).max(0.0) / series_count as f32;
    let x = frame.left + index as f32 * slot + inset + series_index as f32 * bar_width;
    let y = y_for(value, axis_max, frame);
    let height = (frame.bottom() - y).max(0.0);
    (x, y, bar_width, height)
}

/// Split a series into the runs a line can be drawn as.
///
/// A gap ends the current run, so the line is never drawn across a bucket the
/// gateway did not report.
fn polyline_runs(points: &[Option<(f32, f32)>]) -> Vec<Vec<(f32, f32)>> {
    let mut runs = Vec::new();
    let mut current = Vec::new();
    for point in points {
        match point {
            Some(point) => current.push(*point),
            None => {
                if !current.is_empty() {
                    runs.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

/// Which bucket a pointer at this x inside the canvas is over.
fn bucket_index_at(x: f32, frame: PlotFrame, count: usize) -> Option<usize> {
    if count == 0 || frame.width <= 0.0 || !x.is_finite() {
        return None;
    }
    if x < frame.left || x > frame.right() {
        return None;
    }
    let relative = (x - frame.left) / frame.width;
    let index = (relative * count as f32).floor() as isize;
    Some(index.clamp(0, count as isize - 1) as usize)
}

/// A readable axis maximum and step for a value axis that starts at zero.
fn axis_scale(max: f64, target_ticks: usize) -> (f64, f64) {
    if !max.is_finite() || max <= 0.0 {
        return (1.0, 1.0);
    }
    let target = target_ticks.max(1) as f64;
    let raw = max / target;
    let magnitude = 10f64.powf(raw.log10().floor());
    let normalized = raw / magnitude;
    let nice = if normalized <= 1.0 {
        1.0
    } else if normalized <= 2.0 {
        2.0
    } else if normalized <= 2.5 {
        2.5
    } else if normalized <= 5.0 {
        5.0
    } else {
        10.0
    };
    let mut step = nice * magnitude;
    // The dashboard plots counts, so a step below one would draw half a
    // request on the axis.
    if step < 1.0 && max >= 1.0 {
        step = 1.0;
    }
    let axis_max = (max / step).ceil() * step;
    (axis_max, step)
}

/// The axis maximum and its tick values, from zero up.
fn axis_ticks(max: f64, target_ticks: usize) -> (f64, Vec<f64>) {
    let (axis_max, step) = axis_scale(max, target_ticks);
    if step <= 0.0 {
        return (axis_max, vec![0.0]);
    }
    let mut ticks = Vec::new();
    let mut value = 0.0;
    while value <= axis_max + step * 1e-9 && ticks.len() < 16 {
        ticks.push(value);
        value += step;
    }
    (axis_max, ticks)
}

/// Which bucket indices get a time label, so the axis thins out but keeps
/// both ends.
fn tick_indices(count: usize, max_labels: usize) -> Vec<usize> {
    if count == 0 {
        return Vec::new();
    }
    if count == 1 || max_labels < 2 {
        return vec![0];
    }
    let intervals = max_labels.min(count) - 1;
    (0..=intervals)
        .map(|tick| (tick * (count - 1) + intervals / 2) / intervals)
        .collect()
}

/// The left edge of a label centred on a point, kept inside the plot.
fn label_origin_x(center: f32, label_width: f32, frame: PlotFrame) -> f32 {
    let width = label_width.max(0.0);
    let right = (frame.right() - width).max(frame.left);
    (center - width * 0.5).clamp(frame.left, right)
}

/// The start and end angle of each ring slice.
///
/// Angles run clockwise from twelve o'clock, in radians. A slice without a
/// positive value has no sector.
fn sector_angles(values: &[f64]) -> Vec<Option<(f32, f32)>> {
    let total: f64 = values
        .iter()
        .filter(|value| value.is_finite() && **value > 0.0)
        .sum();
    if total <= 0.0 {
        return values.iter().map(|_| None).collect();
    }
    let mut angle = 0.0_f32;
    values
        .iter()
        .map(|value| {
            if value.is_finite() && *value > 0.0 {
                let start = angle;
                angle += (*value / total) as f32 * std::f32::consts::TAU;
                Some((start, angle))
            } else {
                None
            }
        })
        .collect()
}

/// A closed polygon for one ring sector, from the outer arc back along the
/// inner arc.
fn ring_sector_path(
    center: (f32, f32),
    inner: f32,
    outer: f32,
    start: f32,
    end: f32,
) -> Vec<(f32, f32)> {
    let span = (end - start).max(0.0);
    if span <= 0.0 {
        return Vec::new();
    }
    // One point every two degrees keeps the arc smooth without a curve type:
    // the dashboard paints polygons, and a two-degree step is not visible.
    let steps = ((span / (std::f32::consts::TAU / 180.0)).ceil() as usize).max(2);
    let polar = |radius: f32, angle: f32| {
        (
            center.0 + radius * angle.sin(),
            center.1 - radius * angle.cos(),
        )
    };

    let mut points = Vec::with_capacity(steps * 2 + 2);
    for step in 0..=steps {
        let angle = start + span * step as f32 / steps as f32;
        points.push(polar(outer, angle));
    }
    for step in (0..=steps).rev() {
        let angle = start + span * step as f32 / steps as f32;
        points.push(polar(inner, angle));
    }
    points
}

/// The civil date of a count of days since the unix epoch (UTC).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil-from-days: exact for every day, and it needs no
    // date crate in the shell.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

/// A bucket label in UTC: "ноя 20" for a day bucket, "ноя 20 14:00" for an
/// hour bucket.
fn format_bucket_label(start: i64, bucket_seconds: i64) -> String {
    let days = start.div_euclid(86_400);
    let seconds = start.rem_euclid(86_400);
    let (_, month, day) = civil_from_days(days);
    let month = month_abbrev(month);
    if bucket_seconds >= 86_400 {
        format!("{month} {day}")
    } else {
        format!(
            "{month} {day} {:02}:{:02}",
            seconds / 3_600,
            (seconds % 3_600) / 60
        )
    }
}

/// The axis can use short times; the readout keeps the full date and UTC.
fn format_axis_time(start: i64, bucket_seconds: i64) -> String {
    if bucket_seconds >= 86_400 {
        format_bucket_label(start, bucket_seconds)
    } else {
        let minutes = start.div_euclid(60).rem_euclid(24 * 60);
        format!("{:02}:{:02}", minutes / 60, minutes % 60)
    }
}

/// The three-letter month name in the Russian locale of the shell.
fn month_abbrev(month: u32) -> &'static str {
    const MONTHS: [&str; 12] = [
        "янв", "фев", "мар", "апр", "май", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
    ];
    MONTHS[(month.max(1) - 1) as usize % 12]
}

/// A value with thousands separators and one decimal at most.
fn format_value(value: f64) -> String {
    if !value.is_finite() {
        return "—".to_string();
    }
    let negative = value < 0.0;
    let absolute = value.abs();
    let whole = absolute.trunc();
    let fraction = absolute - whole;

    let mut out = group_digits(whole as i64);
    if fraction > 0.05 {
        // "0.5" minus the leading zero is ".5".
        let text = format!("{fraction:.1}");
        out.push_str(&text[1..]);
    }
    if negative && (whole > 0.0 || fraction > 0.05) {
        out.insert(0, '-');
    }
    out
}

/// Group the digits of a non-negative integer with a space every three.
fn group_digits(value: i64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// A compact axis value: 500, 1.5k, 2M.
fn format_axis(value: f64) -> String {
    if !value.is_finite() {
        return "—".to_string();
    }
    if value >= 1_000_000.0 {
        return format!("{}M", trim_one_decimal(value / 1_000_000.0));
    }
    if value >= 1_000.0 {
        return format!("{}k", trim_one_decimal(value / 1_000.0));
    }
    format_value(value)
}

/// One decimal, dropped when it is zero: 2.0 is "2", 1.5 is "1.5".
fn trim_one_decimal(value: f64) -> String {
    let text = format!("{value:.1}");
    match text.strip_suffix(".0") {
        Some(trimmed) => trimmed.to_string(),
        None => text,
    }
}

/// A share of a total as a percentage, one decimal at most.
fn format_share(part: f64, total: f64) -> String {
    if !part.is_finite() || !total.is_finite() || total <= 0.0 {
        return "—".to_string();
    }
    if part <= 0.0 {
        return "0%".to_string();
    }
    let percent = part / total * 100.0;
    if (percent - percent.round()).abs() < 0.05 {
        format!("{}%", percent.round() as i64)
    } else {
        format!("{percent:.1}%")
    }
}

/// Dim a colour for the unselected ring slices.
fn fade(color: Hsla, factor: f32) -> Hsla {
    Hsla {
        a: (color.a * factor).clamp(0.0, 1.0),
        ..color
    }
}

/// Paint the grid, axes, labels and the series.
fn paint_time_series(
    bounds: Bounds<Pixels>,
    prepared: &Prepared,
    mark: ChartMark,
    selected: Option<usize>,
    bucket_seconds: i64,
    window: &mut Window,
    cx: &mut App,
) {
    let frame = prepared.frame;
    if prepared.count == 0 || frame.width <= 0.0 || frame.height <= 0.0 {
        return;
    }
    let origin = bounds.origin;
    let to_point = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));

    // The selected bucket, painted behind the data as a soft band.
    let selected = selected.filter(|&index| index < prepared.count);
    if let Some(index) = selected {
        let slot = frame.width / prepared.count as f32;
        let band = Bounds {
            origin: to_point(frame.left + index as f32 * slot, frame.top),
            size: gpui::size(px(slot.max(1.0)), px(frame.height)),
        };
        window.paint_quad(fill(band, fade(theme::accent(), 0.12)));
    }

    // The grid and the value axis.
    for (index, tick) in prepared.ticks.iter().enumerate() {
        let y = y_for(*tick, prepared.axis_max, frame);
        let line = Bounds {
            origin: to_point(frame.left, y),
            size: gpui::size(px(frame.width), px(1.0)),
        };
        let color = theme::border();
        window.paint_quad(fill(
            line,
            if index == 0 { color } else { fade(color, 0.7) },
        ));
        let label = format_axis(*tick);
        let shaped = shape(window, &label, 11.0, theme::muted(), false);
        let label_width: f32 = shaped.width.into();
        let x = (frame.left - 8.0 - label_width).max(0.0);
        paint_shaped(window, cx, &shaped, x, y - 6.0, origin, 11.0);
    }

    // Interpolate across the visible buckets, so the two ends are labelled
    // without squeezing the penultimate label against the last one.
    let max_labels = (frame.width / 64.0) as usize;
    let max_labels = max_labels.clamp(1, 7);
    for index in tick_indices(prepared.count, max_labels) {
        let Some(start) = prepared
            .series
            .iter()
            .find_map(|item| item.points.get(index).map(|bucket| bucket.start))
        else {
            continue;
        };
        let label = format_axis_time(start, bucket_seconds);
        let shaped = shape(window, &label, 11.0, theme::muted(), false);
        let center = x_center(index, prepared.count, frame);
        let label_width: f32 = shaped.width.into();
        let x = label_origin_x(center, label_width, frame);
        if label_width <= frame.width {
            paint_shaped(window, cx, &shaped, x, frame.bottom() + 8.0, origin, 11.0);
        }
    }

    match mark {
        ChartMark::Bar => {
            let series_count = prepared.series.len().max(1);
            for (series_index, item) in prepared.series.iter().enumerate() {
                for (index, bucket) in item.points.iter().enumerate() {
                    if !bucket.present || !bucket.value.is_finite() {
                        continue;
                    }
                    let (x, y, width, height) = bar_bounds(
                        index,
                        series_index,
                        series_count,
                        prepared.count,
                        frame,
                        bucket.value,
                        prepared.axis_max,
                    );
                    if width < 0.5 || height < 0.5 {
                        continue;
                    }
                    let bar = Bounds {
                        origin: to_point(x, y),
                        size: gpui::size(px(width), px(height)),
                    };
                    let color = match selected {
                        Some(active) if active != index && series_count == 1 => {
                            fade(item.color, 0.64)
                        }
                        _ => item.color,
                    };
                    let quad = fill(bar, color).corner_radii(Corners::all(px(2.0)));
                    window.paint_quad(quad);
                }
            }
        }
        ChartMark::Line => {
            for item in &prepared.series {
                let points: Vec<Option<(f32, f32)>> = item
                    .points
                    .iter()
                    .enumerate()
                    .map(|(index, bucket)| {
                        if bucket.present && bucket.value.is_finite() {
                            Some((
                                x_center(index, prepared.count, frame),
                                y_for(bucket.value, prepared.axis_max, frame),
                            ))
                        } else {
                            None
                        }
                    })
                    .collect();

                for run in polyline_runs(&points) {
                    if run.len() == 1 {
                        let (x, y) = run[0];
                        let dot = Bounds {
                            origin: to_point(x - 2.5, y - 2.5),
                            size: gpui::size(px(5.0), px(5.0)),
                        };
                        window
                            .paint_quad(fill(dot, item.color).corner_radii(Corners::all(px(2.5))));
                        continue;
                    }
                    let mut builder = PathBuilder::stroke(px(1.5));
                    for (position, (x, y)) in run.iter().enumerate() {
                        let target = to_point(*x, *y);
                        if position == 0 {
                            builder.move_to(target);
                        } else {
                            builder.line_to(target);
                        }
                    }
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, item.color);
                    }
                }
            }
        }
    }
}

/// Paint the ring sectors and the centre label.
fn paint_ring(
    bounds: Bounds<Pixels>,
    prepared: &RingPrepared,
    selected: Option<usize>,
    center: &SharedString,
    caption: &SharedString,
    window: &mut Window,
    cx: &mut App,
) {
    if prepared.outer <= 0.0 || prepared.outer <= prepared.inner {
        return;
    }
    let origin = bounds.origin;
    let to_point = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));
    let gap = 0.012_f32;

    for (index, sector) in prepared.sectors.iter().enumerate() {
        let Some((start, end)) = sector else {
            continue;
        };
        let span = end - start;
        if span <= 0.0 {
            continue;
        }
        let (from, to) = if span > gap * 3.0 {
            (start + gap, end - gap)
        } else {
            (*start, *end)
        };
        let points = ring_sector_path(
            (prepared.center_x, prepared.center_y),
            prepared.inner,
            prepared.outer,
            from,
            to,
        );
        if points.len() < 3 {
            continue;
        }
        let mut builder = PathBuilder::fill();
        for (position, (x, y)) in points.iter().enumerate() {
            let target = to_point(*x, *y);
            if position == 0 {
                builder.move_to(target);
            } else {
                builder.line_to(target);
            }
        }
        builder.close();
        let color = match selected {
            Some(active) if active != index => fade(prepared.slices[index].color, 0.35),
            _ => prepared.slices[index].color,
        };
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
    }

    let total_label = if center.is_empty() {
        format_value(prepared.total)
    } else {
        center.to_string()
    };
    let shaped = shape(window, &total_label, 20.0, theme::text(), true);
    let label_width: f32 = shaped.width.into();
    let x = prepared.center_x - label_width * 0.5;
    paint_shaped(
        window,
        cx,
        &shaped,
        x,
        prepared.center_y - 16.0,
        origin,
        20.0,
    );

    let shaped = shape(window, caption.as_ref(), 10.0, theme::muted(), false);
    let label_width: f32 = shaped.width.into();
    let x = prepared.center_x - label_width * 0.5;
    paint_shaped(
        window,
        cx,
        &shaped,
        x,
        prepared.center_y + 8.0,
        origin,
        10.0,
    );
}

/// Shape one label in the monospace family.
fn shape(window: &Window, text: &str, size: f32, color: Hsla, bold: bool) -> ShapedLine {
    let mut face = font(theme::MONO_FAMILY);
    face.weight = if bold {
        FontWeight::SEMIBOLD
    } else {
        FontWeight::NORMAL
    };
    let run = TextRun {
        len: text.len(),
        font: face,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window.text_system().shape_line(
        text.to_string().into(),
        px(size),
        std::slice::from_ref(&run),
        None,
    )
}

/// Paint a shaped label at a pixel offset from the canvas origin.
fn paint_shaped(
    window: &mut Window,
    cx: &mut App,
    shaped: &ShapedLine,
    x: f32,
    y: f32,
    origin: Point<Pixels>,
    size: f32,
) {
    let at = point(origin.x + px(x), origin.y + px(y));
    let _ = shaped.paint(at, px(size + 2.0), window, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(left: f32, right: f32) -> bool {
        (left - right).abs() < 0.001
    }

    fn frame() -> PlotFrame {
        PlotFrame {
            left: 0.0,
            top: 0.0,
            width: 100.0,
            height: 50.0,
        }
    }

    fn hour_points(values: &[Option<f64>]) -> Vec<ChartPoint> {
        values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let start = 1_704_067_200 + index as i64 * 3_600;
                match value {
                    Some(value) => ChartPoint::new(start, start + 3_600, *value),
                    None => ChartPoint::gap(start, start + 3_600),
                }
            })
            .collect()
    }

    // -- line geometry ------------------------------------------------------

    #[test]
    fn a_line_breaks_on_a_gap() {
        let points = [
            Some((0.0, 10.0)),
            Some((1.0, 9.0)),
            None,
            Some((3.0, 7.0)),
            Some((4.0, 6.0)),
        ];
        let runs = polyline_runs(&points);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].len(), 2);
        assert_eq!(runs[1].len(), 2);
        assert!(approx(runs[1][0].1, 7.0));
    }

    #[test]
    fn leading_and_trailing_gaps_are_trimmed() {
        let runs = polyline_runs(&[None, Some((1.0, 2.0)), None, None]);
        assert_eq!(runs, vec![vec![(1.0, 2.0)]]);
    }

    #[test]
    fn a_single_bucket_is_its_own_run() {
        let runs = polyline_runs(&[Some((5.0, 5.0))]);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].len(), 1);
    }

    #[test]
    fn a_series_of_gaps_has_no_runs() {
        assert!(polyline_runs(&[None, None, None]).is_empty());
        assert!(polyline_runs(&[]).is_empty());
    }

    // -- the plot frame and the value scale ---------------------------------

    #[test]
    fn the_frame_leaves_room_for_the_axes() {
        let frame = PlotFrame::from_chart(400.0, 200.0);
        assert!(approx(frame.left, 48.0));
        assert!(approx(frame.top, 12.0));
        assert!(approx(frame.width, 344.0));
        assert!(approx(frame.height, 164.0));
        assert!(approx(frame.right(), 392.0));
        assert!(approx(frame.bottom(), 176.0));
    }

    #[test]
    fn a_tiny_canvas_does_not_produce_a_negative_plot() {
        let frame = PlotFrame::from_chart(20.0, 10.0);
        assert_eq!(frame.width, 0.0);
        assert_eq!(frame.height, 0.0);
    }

    #[test]
    fn zero_sits_on_the_baseline_and_the_axis_max_on_the_top() {
        let frame = frame();
        assert!(approx(y_for(0.0, 10.0, frame), frame.bottom()));
        assert!(approx(y_for(10.0, 10.0, frame), frame.top));
        assert!(approx(y_for(5.0, 10.0, frame), 25.0));
    }

    #[test]
    fn a_value_beyond_the_axis_is_clamped() {
        let frame = frame();
        assert!(approx(y_for(25.0, 10.0, frame), frame.top));
        assert!(approx(y_for(-4.0, 10.0, frame), frame.bottom()));
    }

    #[test]
    fn an_empty_axis_puts_everything_on_the_baseline() {
        let frame = frame();
        assert!(approx(y_for(0.0, 0.0, frame), frame.bottom()));
    }

    #[test]
    fn a_single_bucket_is_centred_in_the_plot() {
        let frame = frame();
        assert!(approx(x_center(0, 1, frame), 50.0));
        assert!(approx(x_center(0, 4, frame), 12.5));
        assert!(approx(x_center(3, 4, frame), 87.5));
    }

    #[test]
    fn grouped_bars_share_their_bucket_without_overlapping() {
        let frame = PlotFrame {
            left: 0.0,
            top: 0.0,
            width: 300.0,
            height: 50.0,
        };
        let (first_x, _, first_w, _) = bar_bounds(0, 0, 2, 3, frame, 10.0, 10.0);
        let (second_x, _, second_w, _) = bar_bounds(0, 1, 2, 3, frame, 8.0, 10.0);
        assert!(approx(first_x, 15.0), "x was {first_x}");
        assert!(approx(first_w, 35.0), "width was {first_w}");
        assert!(approx(second_x, 50.0), "x was {second_x}");
        assert!(approx(second_w, 35.0));
        assert!(second_x + second_w <= 100.0);
    }

    #[test]
    fn bars_start_at_the_baseline_and_grow_upwards() {
        let frame = frame();
        let (_, y, _, height) = bar_bounds(0, 0, 1, 2, frame, 5.0, 10.0);
        assert!(approx(y, 25.0));
        assert!(approx(height, 25.0));
        assert!(approx(y + height, frame.bottom()));
    }

    #[test]
    fn the_axis_rounds_up_to_readable_steps() {
        assert_eq!(axis_scale(0.0, 4), (1.0, 1.0));
        assert_eq!(axis_scale(7.0, 4), (8.0, 2.0));
        assert_eq!(axis_scale(100.0, 4), (100.0, 25.0));
        assert_eq!(axis_scale(1.0, 4), (1.0, 1.0));
        assert_eq!(axis_scale(1234.0, 4), (1500.0, 500.0));
    }

    #[test]
    fn axis_ticks_are_whole_numbers_for_counts() {
        let (max, ticks) = axis_ticks(7.0, 4);
        assert_eq!(max, 8.0);
        assert_eq!(ticks, vec![0.0, 2.0, 4.0, 6.0, 8.0]);

        let (max, ticks) = axis_ticks(0.0, 4);
        assert_eq!(max, 1.0);
        assert_eq!(ticks, vec![0.0, 1.0]);
    }

    // -- ticks and pointer mapping -----------------------------------------

    #[test]
    fn time_labels_thin_out_but_keep_both_ends() {
        assert_eq!(tick_indices(24, 5), vec![0, 6, 12, 17, 23]);
        assert_eq!(tick_indices(24, 7), vec![0, 4, 8, 12, 15, 19, 23]);
        assert_eq!(tick_indices(24, 1), vec![0]);
        assert_eq!(tick_indices(1, 5), vec![0]);
        assert_eq!(tick_indices(2, 5), vec![0, 1]);
        assert!(tick_indices(0, 5).is_empty());
        assert_eq!(tick_indices(90, 5), vec![0, 22, 45, 67, 89]);
    }

    #[test]
    fn a_label_never_leaves_the_plot() {
        let frame = frame();
        assert!(approx(label_origin_x(50.0, 20.0, frame), 40.0));
        assert!(approx(label_origin_x(0.0, 20.0, frame), 0.0));
        assert!(approx(label_origin_x(100.0, 20.0, frame), 80.0));
    }

    #[test]
    fn the_pointer_maps_to_a_bucket() {
        let frame = frame();
        assert_eq!(bucket_index_at(0.0, frame, 4), Some(0));
        assert_eq!(bucket_index_at(24.9, frame, 4), Some(0));
        assert_eq!(bucket_index_at(25.0, frame, 4), Some(1));
        assert_eq!(bucket_index_at(100.0, frame, 4), Some(3));
        assert_eq!(bucket_index_at(-1.0, frame, 4), None);
        assert_eq!(bucket_index_at(101.0, frame, 4), None);
        assert_eq!(bucket_index_at(50.0, frame, 0), None);
    }

    // -- UTC labels --------------------------------------------------------

    #[test]
    fn civil_dates_follow_the_unix_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_089), (2025, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn bucket_labels_are_utc() {
        // 2024-01-01T00:00:00Z
        assert_eq!(format_bucket_label(1_704_067_200, 3_600), "янв 1 00:00");
        assert_eq!(format_bucket_label(1_704_067_200, 86_400), "янв 1");
        // 2024-01-01T10:00:00Z
        assert_eq!(format_bucket_label(1_704_103_200, 3_600), "янв 1 10:00");
    }

    #[test]
    fn intraday_axis_labels_keep_the_rolling_bucket_minute() {
        assert_eq!(format_axis_time(1_704_105_420, 3_600), "10:37");
        assert_eq!(format_axis_time(1_704_105_420, 86_400), "янв 1");
        assert_eq!(format_axis_time(-60, 3_600), "23:59");
    }

    // -- formatting --------------------------------------------------------

    #[test]
    fn values_use_thousands_separators() {
        assert_eq!(format_value(0.0), "0");
        assert_eq!(format_value(999.0), "999");
        assert_eq!(format_value(1_234.0), "1 234");
        assert_eq!(format_value(1_234.5), "1 234.5");
        assert_eq!(format_value(-2_854.0), "-2 854");
        assert_eq!(format_value(f64::NAN), "—");
    }

    #[test]
    fn axis_values_are_compact() {
        assert_eq!(format_axis(0.0), "0");
        assert_eq!(format_axis(500.0), "500");
        assert_eq!(format_axis(1_500.0), "1.5k");
        assert_eq!(format_axis(2_000.0), "2k");
        assert_eq!(format_axis(2_000_000.0), "2M");
    }

    #[test]
    fn shares_are_one_decimal_percent() {
        assert_eq!(format_share(1.0, 3.0), "33.3%");
        assert_eq!(format_share(2.0, 3.0), "66.7%");
        assert_eq!(format_share(3.0, 3.0), "100%");
        assert_eq!(format_share(0.0, 5.0), "0%");
        assert_eq!(format_share(0.0, 0.0), "—");
    }

    // -- ring geometry -----------------------------------------------------

    #[test]
    fn ring_sectors_follow_the_values() {
        let sectors = sector_angles(&[1.0, 3.0]);
        assert_eq!(sectors.len(), 2);
        let (start, end) = sectors[0].expect("the first slice has a sector");
        assert!(approx(start, 0.0));
        assert!(approx(end, std::f32::consts::FRAC_PI_2));
        let (start, end) = sectors[1].expect("the second slice has a sector");
        assert!(approx(start, std::f32::consts::FRAC_PI_2));
        assert!(approx(end, std::f32::consts::TAU));
    }

    #[test]
    fn a_ring_without_positive_values_has_no_sectors() {
        let sectors = sector_angles(&[0.0, 0.0]);
        assert_eq!(sectors, vec![None, None]);
        let sectors = sector_angles(&[f64::NAN, -2.0]);
        assert_eq!(sectors, vec![None, None]);
    }

    #[test]
    fn a_ring_sector_stays_between_its_radii() {
        let center = (50.0, 50.0);
        let points = ring_sector_path(center, 30.0, 40.0, 0.0, 1.0);
        assert!(points.len() >= 6);
        for &(x, y) in &points {
            let radius = ((x - 50.0).powi(2) + (y - 50.0).powi(2)).sqrt();
            assert!((29.9..=40.1).contains(&radius), "radius was {radius}");
        }
        // The polygon starts on the outer arc at twelve o'clock.
        let (x, y) = points[0];
        assert!(approx(x, 50.0));
        assert!(approx(y, 10.0));
    }

    #[test]
    fn a_full_ring_sector_closes_on_itself() {
        let points = ring_sector_path((50.0, 50.0), 30.0, 40.0, 0.0, std::f32::consts::TAU);
        assert!(points.len() > 12);
        let (first_x, first_y) = points[0];
        let (last_x, last_y) = points[points.len() / 2 - 1];
        assert!(approx(first_x, last_x));
        assert!(approx(first_y, last_y));
    }

    #[test]
    fn unselected_slices_are_dimmed_not_recoloured() {
        let color: Hsla = gpui::rgb(0x4f8cff).into();
        let dimmed = fade(color, 0.35);
        assert!(approx(dimmed.a, 0.35));
        assert!(approx(dimmed.h, color.h));
        assert!(approx(dimmed.s, color.s));
    }

    // -- data behaviour ----------------------------------------------------

    #[test]
    fn a_gap_is_not_a_zero_in_the_total() {
        let series = ChartSeries::new(
            "requests",
            series_color(0),
            hour_points(&[Some(10.0), None, Some(5.0), Some(2.0)]),
        );
        assert_eq!(series.total(), 17.0);
        assert!(!series.is_empty());
        assert!(ChartSeries::new("empty", series_color(1), Vec::new()).is_empty());
    }

    #[test]
    fn top_slices_keep_the_exact_remainder() {
        let slices: Vec<RingSlice> = [7.0, 6.0, 5.0, 4.0, 3.0, 2.0, 1.0]
            .iter()
            .map(|value| RingSlice::new(format!("p{value}"), *value, series_color(0)))
            .collect();
        let folded = top_with_other(slices, 3);
        assert_eq!(folded.len(), 4);
        assert_eq!(folded[0].value, 7.0);
        assert_eq!(folded[1].value, 6.0);
        assert_eq!(folded[2].value, 5.0);
        assert_eq!(folded[3].label.as_ref(), "Other");
        assert_eq!(folded[3].value, 10.0);
    }

    #[test]
    fn a_short_list_is_not_folded() {
        let slices = vec![
            RingSlice::new("a", 2.0, series_color(0)),
            RingSlice::new("b", 1.0, series_color(1)),
        ];
        let folded = top_with_other(slices, 5);
        assert_eq!(folded.len(), 2);
        assert!(folded.iter().all(|slice| slice.label.as_ref() != "Other"));
    }

    #[test]
    fn a_tie_keeps_the_caller_order() {
        let slices = vec![
            RingSlice::new("b", 4.0, series_color(0)),
            RingSlice::new("a", 4.0, series_color(1)),
            RingSlice::new("c", 1.0, series_color(2)),
        ];
        let folded = top_with_other(slices, 1);
        assert_eq!(folded[0].label.as_ref(), "b");
        assert_eq!(folded[1].label.as_ref(), "Other");
        assert_eq!(folded[1].value, 5.0);
    }

    #[test]
    fn zero_and_infinite_slices_are_dropped() {
        let slices = vec![
            RingSlice::new("a", 0.0, series_color(0)),
            RingSlice::new("b", f64::INFINITY, series_color(1)),
            RingSlice::new("c", 2.0, series_color(2)),
        ];
        let folded = top_with_other(slices, 5);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].label.as_ref(), "c");
    }

    // -- keyboard ----------------------------------------------------------

    #[test]
    fn the_selection_walks_and_clamps() {
        assert_eq!(step_selection(None, 5, 1), Some(0));
        assert_eq!(step_selection(None, 5, -1), Some(4));
        assert_eq!(step_selection(Some(2), 5, 1), Some(3));
        assert_eq!(step_selection(Some(2), 5, -1), Some(1));
        assert_eq!(step_selection(Some(4), 5, 1), Some(4));
        assert_eq!(step_selection(Some(0), 5, -1), Some(0));
        assert_eq!(step_selection(Some(2), 0, 1), None);
        assert_eq!(step_selection(None, 0, 1), None);
        assert_eq!(step_selection(Some(9), 5, 1), Some(4));
    }
}
