//! Keys — The API keys, masked to their prefix.
//!
//! Ported from `desktop/ui/src/views/Keys.svelte`. The only secret the
//! gateway ever hands out is the full key of a freshly issued API key
//! (`POST /api/keys`). It is shown exactly once, in a panel of its own, and
//! it never reaches a log, the credential file or an error message.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClipboardItem, Context, CursorStyle, Entity, FocusHandle, FontWeight,
    IntoElement, KeyDownEvent, Render, SharedString, Window, div, px, rems,
};

use crate::api::{self, ApiKey, CreateKeyBody, CreatedKey, KeyStateResponse, KeysResponse};
use crate::theme;
use crate::widgets::{self, TextInput};

/// The columns of the key table.
const COLUMNS: [&str; 7] = [
    "Имя",
    "Область действия",
    "Префикс",
    "Статус",
    "Создан (UTC)",
    "Использован (UTC)",
    "",
];

/// The longest name the gateway accepts.
const MAX_NAME_LEN: usize = 64;

/// The Keys section.
pub struct KeysView {
    /// The loaded payload.
    pub data: Option<KeysResponse>,
    /// The last failure, rendered as a banner.
    pub error: Option<String>,
    /// Whether a request is in flight.
    pub loading: bool,
    /// The name of the key being issued.
    pub draft_name: String,
    /// The freshly issued key — the only place the full secret ever exists.
    pub fresh: Option<CreatedKey>,
    /// A confirmation message, rendered as a notice banner.
    pub notice: Option<String>,
    /// The key waiting for a revocation confirmation: `(id, name)`.
    pub pending_revoke: Option<(String, String)>,
    /// Whether a mutating request is in flight.
    pub busy: bool,
    /// The name field of the issue form.
    name_input: Entity<TextInput>,
    /// Focus target of the in-place revocation confirmation.
    confirm_focus: FocusHandle,
}

impl KeysView {
    /// Build the view and load its data.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let this = cx.weak_entity();
        let name_input = cx.new(|cx| TextInput::new(cx, ""));

        let on_change = this.clone();
        let on_submit = this.clone();
        name_input.update(cx, |input, _| {
            input.set_placeholder("например, laptop");
            input.set_on_change(move |value, cx| {
                let _ = on_change.update(cx, |view, cx| {
                    view.draft_name = value.to_string();
                    cx.notify();
                });
            });
            input.set_on_submit(move |_value, _window, cx| {
                let _ = on_submit.update(cx, |view, cx| view.create(cx));
            });
        });

        let mut view = Self {
            data: None,
            error: None,
            loading: true,
            draft_name: String::new(),
            fresh: None,
            notice: None,
            pending_revoke: None,
            busy: false,
            name_input,
            confirm_focus: cx.focus_handle(),
        };
        view.refresh(cx);
        view
    }

    /// Reload the data from the gateway.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<KeysResponse>("/api/keys"),
            |result, view: &mut KeysView, cx| {
                match result {
                    Ok(data) => {
                        // The gateway answers 200 with an `error` field when
                        // the rows could not be read at all.
                        view.error = data.error.clone();
                        view.data = Some(data);
                    }
                    Err(error) => {
                        view.error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                view.loading = false;
                cx.notify();
            },
        );
    }

    /// Issue a new key. The secret comes back with this one response.
    fn create(&mut self, cx: &mut Context<Self>) {
        let name = self.draft_name.trim().to_string();
        if name.is_empty() {
            return;
        }
        if name.chars().count() > MAX_NAME_LEN {
            self.error = Some(format!(
                "Имя должно быть не длиннее {MAX_NAME_LEN} символов"
            ));
            self.notice = None;
            cx.notify();
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.busy = true;
        self.error = None;
        self.notice = None;
        api::spawn_request(
            cx,
            move || {
                let body = CreateKeyBody { name };
                client.post_json::<CreatedKey, CreateKeyBody>("/api/keys", &body)
            },
            |result, view: &mut KeysView, cx| {
                match result {
                    Ok(created) => {
                        // The one copy of the secret: it stays in `fresh`
                        // until the operator dismisses it.
                        view.fresh = Some(created);
                        view.draft_name.clear();
                        view.name_input.update(cx, |input, _| input.clear());
                        view.refresh(cx);
                    }
                    Err(error) => {
                        view.error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                view.busy = false;
                cx.notify();
            },
        );
    }

    /// Ask before revoking. gpui has no modal dialog, so the question is
    /// asked in place, right above the table, and Esc cancels it.
    fn request_revoke(
        &mut self,
        id: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_revoke = Some((id, name));
        window.focus(&self.confirm_focus);
        cx.notify();
    }

    /// Close the revocation confirmation and return focus to the issue field.
    fn cancel_revoke(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_revoke = None;
        let focus = self.name_input.read(cx).focus_handle().clone();
        window.focus(&focus);
        cx.notify();
    }

    /// Revoke or restore a key.
    fn set_revoked(&mut self, id: String, revoke: bool, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.busy = true;
        self.error = None;
        self.notice = None;
        // A state change drops the one-time secret, like the Svelte view.
        self.fresh = None;
        self.pending_revoke = None;
        let path = format!(
            "/api/keys/{id}/{}",
            if revoke { "revoke" } else { "restore" }
        );
        api::spawn_request(
            cx,
            move || client.post_empty::<KeyStateResponse>(&path),
            move |result, view: &mut KeysView, cx| {
                match result {
                    Ok(updated) => {
                        view.notice = Some(if revoke {
                            let when = updated
                                .revoked_at
                                .as_deref()
                                .map(|value| short_time(Some(value)))
                                .filter(|value| !value.is_empty())
                                .unwrap_or_else(|| "сейчас".to_string());
                            let utc = if updated.revoked_at.is_some() {
                                " UTC"
                            } else {
                                ""
                            };
                            format!("Ключ отозван: {when}{utc}. Он уже перестал работать.")
                        } else {
                            "Ключ восстановлен.".to_string()
                        });
                        view.refresh(cx);
                    }
                    Err(error) => {
                        view.error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                view.busy = false;
                cx.notify();
            },
        );
    }

    /// Copy the one-time secret to the clipboard.
    fn copy_secret(&mut self, cx: &mut Context<Self>) {
        let Some(created) = self.fresh.as_ref() else {
            return;
        };
        let secret = created.key.clone();
        let app = api::app_mut(cx);
        app.write_to_clipboard(ClipboardItem::new_string(secret.clone()));
        // gpui cannot report a refused clipboard, so read it back.
        let copied = app.read_from_clipboard().and_then(|item| item.text()) == Some(secret);
        if copied {
            self.error = None;
            self.notice = Some("Скопировано в буфер обмена.".to_string());
        } else {
            self.notice = None;
            self.error =
                Some("Буфер обмена недоступен — выделите ключ и скопируйте вручную.".to_string());
        }
        cx.notify();
    }

    /// Drop the one-time secret from the screen.
    fn dismiss_secret(&mut self, cx: &mut Context<Self>) {
        self.fresh = None;
        cx.notify();
    }
}

impl Render for KeysView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();

        // The issue form.
        let can_issue = !self.busy && !self.draft_name.trim().is_empty();
        let issue = {
            let this = this.clone();
            widgets::primary_button(
                "keys-issue",
                "Выпустить ключ",
                can_issue,
                move |_: &mut Window, cx: &mut App| {
                    this.update(cx, |view, cx| view.create(cx));
                },
            )
        };
        let form = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .mb(px(14.0))
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(theme::text())
                    .child("Имя нового ключа"),
            )
            .child(div().w(px(240.0)).child(self.name_input.clone()))
            .child(issue);

        // The table of keys.
        let table = match self.data.as_ref() {
            None => {
                if self.loading && self.error.is_none() {
                    widgets::muted("Загрузка…").into_any_element()
                } else {
                    div().into_any_element()
                }
            }
            Some(data) => {
                let mut rows: Vec<AnyElement> = vec![header_row(&COLUMNS)];
                for key in &data.keys {
                    rows.push(key_row(key, &this));
                }
                let panel = widgets::table(rows);
                if data.keys.is_empty() {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(panel)
                        .child(widgets::empty_state(
                            "Ключей ещё нет — выпустите первый выше.",
                        ))
                        .into_any_element()
                } else {
                    panel.into_any_element()
                }
            }
        };

        let mut content = div()
            .flex()
            .flex_col()
            .w_full()
            .p(px(theme::CONTENT_PADDING_X))
            .pb(px(40.0))
            .gap(px(14.0));
        content = content.child(widgets::page_header(
            "Ключи",
            "Ключи оператора этого шлюза. В списке только префиксы — полный секрет показывается один раз, сразу после создания. Отзыв действует немедленно, перезапуск не нужен. Область действия в ответе GET /api/keys не возвращается.",
        ));
        if let Some(message) = &self.error {
            content = content.child(banner(widgets::error_banner(message.clone())));
        }
        if let Some(message) = &self.notice {
            content = content.child(banner(widgets::notice_banner(message.clone())));
        }
        if let Some(created) = self.fresh.as_ref() {
            content = content.child(secret_panel(created, &this));
        }
        if let Some((id, name)) = self.pending_revoke.as_ref() {
            content = content.child(confirm_panel(
                id,
                name,
                &this,
                self.busy,
                &self.confirm_focus,
            ));
        }
        content = content.child(form).child(table);

        div()
            .id(theme::element_id("keys-page"))
            .flex()
            .flex_col()
            .size_full()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .child(content)
    }
}

/// The one-time panel: the freshly issued secret, shown once.
fn secret_panel(created: &CreatedKey, this: &Entity<KeysView>) -> AnyElement {
    let warning = if created.warning.trim().is_empty() {
        "Скопируйте ключ сейчас — шлюз больше его не покажет.".to_string()
    } else {
        created.warning.clone()
    };
    let title = format!("Новый ключ {} ({}…)", created.name, created.prefix);

    let copy = {
        let this = this.clone();
        widgets::primary_button(
            "keys-copy",
            "Скопировать",
            true,
            move |_: &mut Window, cx: &mut App| {
                this.update(cx, |view, cx| view.copy_secret(cx));
            },
        )
    };
    let dismiss = {
        let this = this.clone();
        widgets::button(
            "keys-stored",
            "Я сохранил",
            move |_: &mut Window, cx: &mut App| {
                this.update(cx, |view, cx| view.dismiss_secret(cx));
            },
        )
    };

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(9.0))
        .px(px(12.0))
        .rounded(px(theme::RADIUS))
        .border_1()
        .border_color(theme::rule())
        .bg(theme::raised())
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::paper())
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .child(warning),
                )
                .child(meta_line("Область действия:", "не возвращается ответом API"))
                .child(meta_line("Префикс:", format!("{}…", created.prefix)))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .child(
                            "Показывается один раз. Секрет хранится только в памяти оболочки — он не пишется в связку ключей, файл или журнал.",
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .p(px(12.0))
                .rounded(px(theme::RADIUS))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::panel())
                .child(
                    div()
                        .font(gpui::font(theme::MONO_FAMILY))
                        .text_size(px(13.0))
                        .text_color(theme::text())
                        .whitespace_normal()
                        .child(created.key.clone()),
                ),
        )
        .child(div().flex().gap(px(8.0)).child(copy).child(dismiss))
        .into_any_element()
}

/// The revocation confirmation, asked in place. The dangerous action is
/// styled with the failure tone and kept apart from the one-time copy panel.
fn confirm_panel(
    id: &str,
    name: &str,
    this: &Entity<KeysView>,
    busy: bool,
    focus: &FocusHandle,
) -> AnyElement {
    let question = format!("Отозвать ключ «{name}»? Клиенты с ним сразу начнут получать 401.");

    let revoke = {
        let this = this.clone();
        let id = id.to_string();
        danger_button(
            "keys-revoke",
            "Отозвать",
            !busy,
            move |_: &mut Window, cx: &mut App| {
                this.update(cx, |view, cx| view.set_revoked(id.clone(), true, cx));
            },
        )
    };
    let cancel = {
        let this = this.clone();
        widgets::button(
            "keys-cancel",
            "Отмена",
            move |window: &mut Window, cx: &mut App| {
                this.update(cx, |view, cx| view.cancel_revoke(window, cx));
            },
        )
    };
    let key_this = this.clone();

    div()
        .id(theme::element_id("keys-confirm"))
        .track_focus(focus)
        .tab_stop(true)
        .focus(|style| style.shadow(theme::focus_ring()))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(9.0))
        .px(px(12.0))
        .rounded(px(theme::RADIUS))
        .border_1()
        .border_color(theme::failure())
        .bg(theme::raised())
        .on_key_down(
            move |event: &KeyDownEvent, window: &mut Window, cx: &mut App| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    key_this.update(cx, |view, cx| view.cancel_revoke(window, cx));
                }
            },
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme::paper())
                .child(question),
        )
        .child(div().flex().gap(px(8.0)).child(revoke).child(cancel))
        .into_any_element()
}

/// A destructive action button (failure outline, neutral surface).
fn danger_button(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let base = div()
        .id(theme::element_id(key))
        .flex()
        .items_center()
        .justify_center()
        .px(px(16.0))
        .min_h(rems(2.25))
        .py_1()
        .border_1()
        .border_color(if enabled {
            theme::failure()
        } else {
            theme::rule()
        })
        .rounded(px(theme::RADIUS_SM))
        .bg(theme::raised())
        .text_size(rems(14.0 / 16.0))
        .line_height(rems(20.0 / 16.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if enabled {
            theme::failure()
        } else {
            theme::muted()
        });
    if enabled {
        base.focusable()
            .tab_stop(true)
            .focus(|style| style.shadow(theme::focus_ring()))
            .hover(|style| style.bg(theme::selected()))
            .cursor(CursorStyle::PointingHand)
            .on_click(move |_event, window, cx| on_click(window, cx))
            .child(label.into())
            .into_any_element()
    } else {
        base.child(label.into()).into_any_element()
    }
}

/// A compact row-level destructive action.
fn danger_compact_button(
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
            theme::failure()
        } else {
            theme::rule()
        })
        .bg(theme::raised())
        .text_size(rems(12.0 / 16.0))
        .line_height(rems(1.0))
        .text_color(if enabled {
            theme::failure()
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

/// The header row of the key table.
fn header_row(columns: &[&'static str]) -> AnyElement {
    let cells: Vec<AnyElement> = columns
        .iter()
        .map(|label| {
            div()
                .flex_1()
                .flex()
                .items_center()
                .min_w_0()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::muted())
                .child(*label)
                .into_any_element()
        })
        .collect();
    widgets::cells_row(cells).into_any_element()
}

/// One row of the key table.
fn key_row(key: &ApiKey, this: &Entity<KeysView>) -> AnyElement {
    let actions = if key.encrypted {
        widgets::muted("—").into_any_element()
    } else if key.revoked {
        let this = this.clone();
        let id = key.id.clone();
        widgets::compact_button(
            // The id names the row: two keys in the same state must not
            // share one element id, or a click can land on the wrong row.
            format!("keys-restore:{}", key.id),
            "восстановить",
            true,
            move |_: &mut Window, cx: &mut App| {
                this.update(cx, |view, cx| {
                    if view.busy {
                        return;
                    }
                    view.set_revoked(id.clone(), false, cx);
                });
            },
        )
        .into_any_element()
    } else {
        let this = this.clone();
        let id = key.id.clone();
        let name = key.name.clone();
        danger_compact_button(
            format!("keys-revoke:{}", key.id),
            "отозвать",
            true,
            move |window: &mut Window, cx: &mut App| {
                this.update(cx, |view, cx| {
                    if view.busy {
                        return;
                    }
                    view.request_revoke(id.clone(), name.clone(), window, cx);
                });
            },
        )
        .into_any_element()
    };

    widgets::cells_row(vec![
        name_cell(key),
        scope_cell(),
        mono_cell(prefix_label(key)),
        status_cell(key),
        stamp_cell(short_time(key.created_at.as_deref())),
        stamp_cell(short_time(key.last_used_at.as_deref())),
        div()
            .flex_1()
            .flex()
            .items_center()
            .min_w_0()
            .child(actions)
            .into_any_element(),
    ])
    .into_any_element()
}

/// The name cell with the stable key id underneath.
fn name_cell(key: &ApiKey) -> AnyElement {
    let mut cell = div()
        .flex_1()
        .flex()
        .flex_col()
        .items_start()
        .justify_center()
        .gap_1()
        .min_w_0()
        .text_size(px(13.0))
        .text_color(theme::text())
        .child(key.name.clone());
    if !key.id.trim().is_empty() {
        cell = cell.child(
            div()
                .font(gpui::font(theme::MONO_FAMILY))
                .text_size(px(11.0))
                .text_color(theme::muted())
                .whitespace_normal()
                .child(key.id.clone()),
        );
    }
    cell.into_any_element()
}

/// The scope column. GET /api/keys does not carry the key's scope, so the
/// cell says so instead of inventing one.
fn scope_cell() -> AnyElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .min_w_0()
        .text_size(px(12.0))
        .line_height(rems(1.0))
        .text_color(theme::muted())
        .whitespace_normal()
        .child("не указана в /api/keys")
        .into_any_element()
}

/// The prefix column: the masked prefix, or the at-rest marker.
fn prefix_label(key: &ApiKey) -> String {
    if key.encrypted {
        "enc:v1…".to_string()
    } else if key.prefix.is_empty() {
        "…".to_string()
    } else {
        format!("{}…", key.prefix)
    }
}

/// The status label and tone. Availability is neutral, never the signal
/// lime that is reserved for a confirmed request success.
fn status_of(key: &ApiKey) -> (&'static str, widgets::Tone) {
    if key.revoked {
        ("отозван", widgets::Tone::Bad)
    } else if key.encrypted {
        ("старый формат", widgets::Tone::Warn)
    } else if !key.is_active {
        ("выключен", widgets::Tone::Neutral)
    } else {
        ("активен", widgets::Tone::Neutral)
    }
}

/// The status column: the badge of the Svelte view, plus the timestamps it
/// has no column of its own for.
fn status_cell(key: &ApiKey) -> AnyElement {
    let (label, tone) = status_of(key);

    let mut cell = div()
        .flex_1()
        .flex()
        .flex_col()
        .items_start()
        .justify_center()
        .gap_1()
        .min_w_0()
        .child(widgets::compact_badge(label, tone));
    if let Some(revoked_at) = key.revoked_at.as_deref() {
        cell = cell.child(muted_line(format!(
            "отозван: {} UTC",
            short_time(Some(revoked_at))
        )));
    }
    if let Some(expires_at) = key.expires_at.as_deref() {
        cell = cell.child(muted_line(format!(
            "истекает: {} UTC",
            short_time(Some(expires_at))
        )));
    }
    cell.into_any_element()
}

/// A label/value line inside the one-time secret panel.
fn meta_line(label: &str, value: impl Into<SharedString>) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_2()
        .text_size(px(12.0))
        .text_color(theme::muted())
        .child(label.to_string())
        .child(div().text_color(theme::paper()).child(value.into()))
        .into_any_element()
}

/// A banner that cancels the padding of the shared banners inside the page.
fn banner(element: impl IntoElement) -> AnyElement {
    div()
        .mx(px(-theme::CONTENT_PADDING_X))
        .mt(px(-theme::CONTENT_PADDING_Y))
        .child(element)
        .into_any_element()
}

/// A monospaced table cell — the masked prefix.
fn mono_cell(text: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .min_w_0()
        .font(gpui::font(theme::MONO_FAMILY))
        .text_size(px(12.0))
        .text_color(theme::text())
        .child(text.into())
        .into_any_element()
}

/// A muted monospaced table cell — a timestamp.
fn stamp_cell(text: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .min_w_0()
        .font(gpui::font(theme::MONO_FAMILY))
        .text_size(px(12.0))
        .text_color(theme::muted())
        .child(text.into())
        .into_any_element()
}

/// A small muted line under a badge.
fn muted_line(text: impl Into<SharedString>) -> AnyElement {
    div()
        .text_size(px(11.0))
        .text_color(theme::muted())
        .child(text.into())
        .into_any_element()
}

/// The timestamp format of the Svelte view: `2026-10-28 12:00:00`.
fn short_time(value: Option<&str>) -> String {
    let raw = value.unwrap_or_default().replace('T', " ");
    // Drop a fractional-seconds tail (`…:00.123Z`), keep everything else.
    match raw.rfind('.') {
        Some(index) => {
            let tail = &raw[index + 1..];
            let digits = tail.strip_suffix('Z').unwrap_or(tail);
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                raw[..index].to_string()
            } else {
                raw
            }
        }
        None => raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_drop_the_fractional_tail() {
        assert_eq!(
            short_time(Some("2026-10-28T12:00:00.123Z")),
            "2026-10-28 12:00:00"
        );
        assert_eq!(
            short_time(Some("2026-10-28T12:00:00.123")),
            "2026-10-28 12:00:00"
        );
        assert_eq!(
            short_time(Some("2026-10-28T12:00:00Z")),
            "2026-10-28 12:00:00Z"
        );
        assert_eq!(short_time(None), "");
    }

    fn fixture_key() -> ApiKey {
        ApiKey {
            id: "k1".into(),
            name: "legacy".into(),
            prefix: "sk-live".into(),
            encrypted: false,
            created_at: None,
            revoked_at: None,
            expires_at: None,
            last_used_at: None,
            is_active: true,
            revoked: false,
        }
    }

    #[test]
    fn an_encrypted_key_shows_the_at_rest_marker() {
        let mut key = fixture_key();
        key.encrypted = true;
        assert_eq!(prefix_label(&key), "enc:v1…");
    }

    #[test]
    fn status_labels_keep_availability_neutral() {
        let mut key = fixture_key();
        assert_eq!(status_of(&key), ("активен", widgets::Tone::Neutral));

        key.is_active = false;
        assert_eq!(status_of(&key), ("выключен", widgets::Tone::Neutral));

        key.encrypted = true;
        assert_eq!(status_of(&key), ("старый формат", widgets::Tone::Warn));

        key.revoked = true;
        assert_eq!(status_of(&key), ("отозван", widgets::Tone::Bad));
    }

    #[test]
    fn the_masked_prefix_never_returns_a_secret() {
        let key = fixture_key();
        assert_eq!(prefix_label(&key), "sk-live…");
        assert_eq!(
            prefix_label(&ApiKey {
                prefix: String::new(),
                ..key
            }),
            "…"
        );
    }
}
