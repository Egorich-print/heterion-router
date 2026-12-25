//! Native OAuth login panel for provider connections.
//!
//! The panel is deliberately explicit: POST /api/connections/oauth/{provider}/start
//! runs only from the "Generate link" button, never when the panel opens or when
//! a provider or method is picked. Links and device codes are copied to the
//! clipboard only from their own Copy buttons and are never logged. A pending
//! login is polled for its status, can be cancelled, and refreshes the
//! connections and quotas once it succeeds.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{AnyElement, App, ClipboardItem, Context, IntoElement, Timer, Window, div, px};

use crate::api::{self, OAuthProviders};
use crate::theme;
use crate::widgets::{self, Tone};

use super::ProvidersView;

/// The provider used when /api/connections/oauth/providers fails.
const FALLBACK_PROVIDER: &str = "codex";

/// How often a pending login is polled, in seconds.
const POLL_SECONDS: u64 = 2;

/// The login methods the panel offers: (method, label).
const METHODS: [(&str, &str); 2] = [
    ("browser", "Браузер"),
    ("device_code", "Ручной режим (код)"),
];

/// The state of the native OAuth panel.
pub(super) struct OAuthState {
    /// Whether the panel is expanded.
    pub(super) open: bool,
    /// Whether the provider list has been requested once.
    pub(super) providers_loaded: bool,
    /// Provider ids that support OAuth.
    providers: Vec<String>,
    /// The provider the next login starts for.
    provider: String,
    /// browser or device_code.
    method: &'static str,
    /// A start or cancel request is in flight.
    busy: bool,
    /// The pending login id, while a login is being polled.
    login_id: Option<String>,
    /// The authorization URL returned by the start call.
    auth_url: Option<String>,
    /// The device code returned by the manual start call.
    user_code: Option<String>,
    /// The verification URL returned by the manual start call.
    verification_uri: Option<String>,
    /// The last login state (starting, pending, connected, failed, ...).
    state: Option<String>,
    /// The account email reported when the login connected.
    email: Option<String>,
    /// The login-specific error.
    error: Option<String>,
    /// Feedback from the last explicit copy action (never the value itself).
    copy_notice: Option<String>,
}

impl Default for OAuthState {
    fn default() -> Self {
        Self::new()
    }
}

impl OAuthState {
    /// A closed panel defaulting to the codex fallback provider.
    pub(super) fn new() -> Self {
        Self {
            open: false,
            providers_loaded: false,
            providers: vec![FALLBACK_PROVIDER.to_string()],
            provider: FALLBACK_PROVIDER.to_string(),
            method: METHODS[0].0,
            busy: false,
            login_id: None,
            auth_url: None,
            user_code: None,
            verification_uri: None,
            state: None,
            email: None,
            error: None,
            copy_notice: None,
        }
    }

    /// Whether a login is pending (started and not finished).
    fn pending(&self) -> bool {
        self.login_id.is_some()
    }

    /// Drop the generated link/code once the login is no longer pending.
    fn clear_link(&mut self) {
        self.login_id = None;
        self.auth_url = None;
        self.user_code = None;
        self.verification_uri = None;
        self.copy_notice = None;
    }

    /// Clear the generated link/code and the previous login status.
    fn clear_result(&mut self) {
        self.clear_link();
        self.state = None;
        self.email = None;
        self.error = None;
    }

    /// Replace the provider list, keeping a selection that still exists.
    fn apply_providers(&mut self, providers: Vec<String>) {
        let mut cleaned: Vec<String> = Vec::new();
        for provider in providers {
            let provider = provider.trim();
            if !provider.is_empty() && !cleaned.iter().any(|existing| existing.as_str() == provider)
            {
                cleaned.push(provider.to_string());
            }
        }
        if cleaned.is_empty() {
            cleaned.push(FALLBACK_PROVIDER.to_string());
        }
        if !cleaned
            .iter()
            .any(|existing| existing.as_str() == self.provider.as_str())
        {
            self.provider = cleaned[0].clone();
        }
        self.providers = cleaned;
    }

    /// Fall back to the single codex provider.
    fn fallback_providers(&mut self) {
        self.apply_providers(vec![FALLBACK_PROVIDER.to_string()]);
    }
}

/// A non-empty string field of a JSON response.
fn json_string(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// A boolean field of a JSON response.
fn json_bool(value: &serde_json::Value, key: &str) -> Option<bool> {
    value.get(key).and_then(serde_json::Value::as_bool)
}

/// The badge label and tone of a login state.
fn state_badge(state: &str) -> (String, Tone) {
    let (label, tone) = match state {
        "connected" => ("Подключено", Tone::Ok),
        "starting" => ("Запуск…", Tone::Warn),
        "pending" => ("Ожидаем вход…", Tone::Warn),
        "failed" => ("Ошибка входа", Tone::Bad),
        "expired" => ("Срок истёк", Tone::Bad),
        "cancelled" | "canceled" => ("Отменено", Tone::Neutral),
        other => (other, Tone::Neutral),
    };
    (label.to_string(), tone)
}

impl ProvidersView {
    /// Expand or collapse the OAuth panel.
    ///
    /// Opening the panel never starts a login or generates a link.
    pub(super) fn toggle_oauth_panel(&mut self, cx: &mut Context<Self>) {
        self.oauth.open = !self.oauth.open;
        if self.oauth.open {
            self.load_oauth_providers(cx);
        }
        cx.notify();
    }

    /// Load the OAuth-capable providers; fall back to codex on failure.
    pub(super) fn load_oauth_providers(&mut self, cx: &mut Context<Self>) {
        if self.oauth.providers_loaded {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            self.oauth.fallback_providers();
            return;
        };
        self.oauth.providers_loaded = true;
        api::spawn_request(
            cx,
            move || client.get_json::<OAuthProviders>("/api/connections/oauth/providers"),
            |result, view: &mut ProvidersView, cx| {
                match result {
                    Ok(payload) if !payload.providers.is_empty() => {
                        view.oauth.apply_providers(payload.providers);
                    }
                    _ => view.oauth.fallback_providers(),
                }
                cx.notify();
            },
        );
    }

    /// Pick the provider of the next login. Does not generate a link.
    fn select_oauth_provider(&mut self, provider: String, cx: &mut Context<Self>) {
        if self.oauth.busy || self.oauth.pending() || self.oauth.provider == provider {
            return;
        }
        self.oauth.provider = provider;
        self.oauth.clear_result();
        cx.notify();
    }

    /// Pick browser or manual (device code) login. Does not generate a link.
    fn select_oauth_method(&mut self, method: &'static str, cx: &mut Context<Self>) {
        if self.oauth.busy || self.oauth.pending() || self.oauth.method == method {
            return;
        }
        self.oauth.method = method;
        self.oauth.clear_result();
        cx.notify();
    }

    /// Generate the login link. Runs only from the explicit button.
    fn start_oauth_login(&mut self, cx: &mut Context<Self>) {
        if self.oauth.busy || self.oauth.pending() {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            self.oauth.error = Some("Нет активной сессии.".to_string());
            cx.notify();
            return;
        };
        let provider = self.oauth.provider.clone();
        let method = self.oauth.method;
        let path = format!("/api/connections/oauth/{provider}/start");
        self.oauth.busy = true;
        self.oauth.clear_result();
        self.oauth.state = Some("starting".to_string());
        self.error = None;
        self.notice = None;

        api::spawn_request(
            cx,
            move || {
                client.post_json::<serde_json::Value, _>(
                    &path,
                    &serde_json::json!({ "method": method, "name": "" }),
                )
            },
            |result, view: &mut ProvidersView, cx| {
                view.oauth.busy = false;
                match result {
                    Ok(value) => {
                        let Some(login_id) = json_string(&value, "login_id") else {
                            view.oauth.state = Some("failed".to_string());
                            view.oauth.error =
                                Some("Шлюз не вернул идентификатор входа.".to_string());
                            cx.notify();
                            return;
                        };
                        view.oauth.login_id = Some(login_id);
                        view.oauth.auth_url = json_string(&value, "auth_url");
                        view.oauth.user_code = json_string(&value, "user_code");
                        view.oauth.verification_uri = json_string(&value, "verification_uri");
                        view.oauth.state = Some(
                            json_string(&value, "state").unwrap_or_else(|| "pending".to_string()),
                        );
                        view.oauth.email = None;
                        view.oauth.error = None;
                        view.oauth.copy_notice = None;
                        view.poll_oauth_login(cx, POLL_SECONDS);
                    }
                    Err(error) => {
                        view.oauth.state = Some("failed".to_string());
                        view.oauth.error = Some(match error.status {
                            409 => format!(
                                "Вход уже выполняется или запрос конфликтует с текущим ({}). Завершите открытую авторизацию либо нажмите «Отменить вход» при активной сессии и повторите попытку.",
                                error
                            ),
                            503 => format!(
                                "OAuth-вход для этой площадки сейчас не настроен на шлюзе ({}). Проверьте настройки OAuth-клиента провайдера или добавьте подключение по API-ключу.",
                                error
                            ),
                            _ => error.to_string(),
                        });
                        crate::app::report_error(cx, &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Poll a pending login until it connects, fails, expires or is cancelled.
    fn poll_oauth_login(&mut self, cx: &mut Context<Self>, delay_seconds: u64) {
        let Some(login_id) = self.oauth.login_id.clone() else {
            return;
        };
        let provider = self.oauth.provider.clone();
        if delay_seconds == 0 {
            self.request_oauth_status(login_id, provider, cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            Timer::after(Duration::from_secs(delay_seconds)).await;
            let _ = this.update(cx, |view, cx| {
                view.request_oauth_status(login_id, provider, cx);
            });
        })
        .detach();
    }

    /// One status check of a pending login (GET .../{login_id}).
    fn request_oauth_status(&mut self, login_id: String, provider: String, cx: &mut Context<Self>) {
        if self.oauth.login_id.as_deref() != Some(login_id.as_str())
            || self.oauth.provider != provider
        {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        let path = format!("/api/connections/oauth/{provider}/{login_id}");
        api::spawn_request(
            cx,
            move || client.get_json::<serde_json::Value>(&path),
            move |result, view: &mut ProvidersView, cx| {
                if view.oauth.login_id.as_deref() != Some(login_id.as_str())
                    || view.oauth.provider != provider
                {
                    return;
                }
                match result {
                    Ok(value) => {
                        let state = json_string(&value, "state").unwrap_or_default();
                        let email = json_string(&value, "email");
                        let error = json_string(&value, "error");
                        let restart_required = json_bool(&value, "restart_required");
                        if !state.is_empty() {
                            view.oauth.state = Some(state.clone());
                        }
                        view.oauth.email = email;
                        match state.as_str() {
                            "connected" => {
                                view.oauth.clear_link();
                                view.oauth.error = None;
                                if restart_required.unwrap_or(true) {
                                    view.restart_pending = true;
                                    view.notice = Some("Аккаунт OAuth подключён. Чтобы применить изменение, перезапустите шлюз.".into());
                                } else {
                                    view.notice = Some("Аккаунт OAuth подключён.".into());
                                }
                                view.refresh(cx);
                            }
                            "failed" | "expired" => {
                                view.oauth.clear_link();
                                view.oauth.error = error.or_else(|| {
                                    Some(format!("Вход {provider}: {}.", state_badge(&state).0))
                                });
                            }
                            "cancelled" | "canceled" => {
                                view.oauth.clear_link();
                                view.oauth.error = None;
                            }
                            _ => {
                                view.poll_oauth_login(cx, POLL_SECONDS);
                            }
                        }
                    }
                    Err(error) => {
                        view.oauth.clear_link();
                        view.oauth.state = Some("failed".to_string());
                        view.oauth.error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Cancel the pending login and drop the generated link/code.
    fn cancel_oauth_login(&mut self, cx: &mut Context<Self>) {
        if self.oauth.busy {
            return;
        }
        let Some(login_id) = self.oauth.login_id.clone() else {
            return;
        };
        let Some(client) = api::session_client(cx) else {
            self.oauth.error = Some("Нет активной сессии.".to_string());
            cx.notify();
            return;
        };
        let provider = self.oauth.provider.clone();
        let path = format!("/api/connections/oauth/{provider}/{login_id}/cancel");
        self.oauth.busy = true;
        self.oauth.error = None;
        self.oauth.copy_notice = None;

        api::spawn_request(
            cx,
            move || client.post_empty::<serde_json::Value>(&path),
            |result, view: &mut ProvidersView, cx| {
                view.oauth.busy = false;
                match result {
                    Ok(_) => {
                        view.oauth.clear_result();
                        view.oauth.state = Some("cancelled".to_string());
                    }
                    Err(error) => {
                        if error.status == 404 {
                            view.oauth.clear_result();
                            view.oauth.state = Some("cancelled".to_string());
                        }
                        view.oauth.error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Copy a generated link or code to the clipboard on an explicit click.
    ///
    /// The value itself never reaches a log or a notice.
    fn copy_oauth_text(
        &mut self,
        text: Option<String>,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let Some(text) = text.filter(|value| !value.is_empty()) else {
            return;
        };
        let app = api::app_mut(cx);
        app.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        let copied = app.read_from_clipboard().and_then(|item| item.text()) == Some(text);
        self.oauth.copy_notice = Some(if copied {
            format!("Скопировано: {label}.")
        } else {
            format!("Буфер обмена недоступен — скопируйте {label} вручную.")
        });
        cx.notify();
    }

    /// Open a generated link in the system browser on an explicit click.
    fn open_oauth_url(&mut self, url: Option<String>, cx: &mut Context<Self>) {
        if let Some(url) = url.filter(|value| !value.is_empty()) {
            api::app_mut(cx).open_url(&url);
        }
    }

    /// The native OAuth panel: provider/method choice, explicit link
    /// generation, the generated link/code with explicit copy/open buttons,
    /// the live status and the cancel button.
    pub(super) fn render_oauth_panel(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let locked = self.oauth.busy || self.oauth.pending();

        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .p(px(12.0))
            .border_1()
            .border_color(theme::border())
            .rounded(px(theme::RADIUS))
            .bg(theme::panel())
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(theme::text())
                    .child("Вход через OAuth"),
            )
            .child(widgets::muted(
                "Ссылка создаётся только кнопкой «Создать ссылку». Ссылки и коды копируются только своими кнопками и не записываются в журнал.",
            ));

        // Provider choice.
        let mut providers_row = div().flex().items_center().gap_2().flex_wrap().child(
            div()
                .text_size(px(12.0))
                .text_color(theme::muted())
                .child("Провайдер"),
        );
        for provider in &self.oauth.providers {
            let selected = self.oauth.provider == *provider;
            let entity = view.clone();
            let next = provider.clone();
            let on_click = move |_window: &mut Window, cx: &mut App| {
                entity.update(cx, |view, cx| view.select_oauth_provider(next.clone(), cx));
            };
            let key = format!("providers-oauth-provider:{provider}");
            let button = if selected {
                widgets::primary_button(key, provider.clone(), !locked, on_click).into_any_element()
            } else {
                widgets::compact_button(key, provider.clone(), !locked, on_click)
            };
            providers_row = providers_row.child(button);
        }
        panel = panel.child(providers_row);

        // Login method choice: browser or manual device code.
        let mut method_row = div().flex().items_center().gap_2().child(
            div()
                .text_size(px(12.0))
                .text_color(theme::muted())
                .child("Способ входа"),
        );
        for (id, label) in METHODS {
            let selected = self.oauth.method == id;
            let entity = view.clone();
            let on_click = move |_window: &mut Window, cx: &mut App| {
                entity.update(cx, |view, cx| view.select_oauth_method(id, cx));
            };
            let key = format!("providers-oauth-method:{id}");
            let button = if selected {
                widgets::primary_button(key, label, !locked, on_click).into_any_element()
            } else {
                widgets::compact_button(key, label, !locked, on_click)
            };
            method_row = method_row.child(button);
        }
        panel = panel.child(method_row);

        // Explicit actions: generate is the only way to start a login.
        let start = {
            let entity = view.clone();
            widgets::primary_button(
                "providers-oauth-start",
                if self.oauth.busy && !self.oauth.pending() {
                    "Создаём…"
                } else {
                    "Создать ссылку"
                },
                !locked,
                move |_window: &mut Window, cx: &mut App| {
                    entity.update(cx, |view, cx| view.start_oauth_login(cx));
                },
            )
        };
        let cancel = {
            let entity = view.clone();
            widgets::compact_button(
                "providers-oauth-cancel",
                if self.oauth.busy && self.oauth.pending() {
                    "Отменяем…"
                } else {
                    "Отменить вход"
                },
                self.oauth.pending() && !self.oauth.busy,
                move |_window: &mut Window, cx: &mut App| {
                    entity.update(cx, |view, cx| view.cancel_oauth_login(cx));
                },
            )
        };
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(start)
                .child(cancel),
        );

        // The generated link/code: shown as text, copied/opened only on click.
        if let Some(url) = &self.oauth.auth_url {
            panel = panel.child(self.render_oauth_value_row(
                "Ссылка",
                url,
                "providers-oauth-link",
                "ссылку",
                Some(url.clone()),
                cx,
            ));
        }
        if let Some(code) = &self.oauth.user_code {
            panel = panel.child(self.render_oauth_value_row(
                "Код",
                code,
                "providers-oauth-code",
                "код",
                None,
                cx,
            ));
        }
        if let Some(uri) = &self.oauth.verification_uri {
            panel = panel.child(self.render_oauth_value_row(
                "Ссылка подтверждения",
                uri,
                "providers-oauth-verify",
                "ссылку подтверждения",
                Some(uri.clone()),
                cx,
            ));
        }

        // Live status line.
        let mut status_row = div().flex().items_center().gap_2();
        let mut has_status = false;
        if let Some(state) = &self.oauth.state {
            let (label, tone) = state_badge(state);
            status_row = status_row.child(widgets::compact_badge(label, tone));
            has_status = true;
        }
        if let Some(email) = &self.oauth.email {
            status_row = status_row.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme::text())
                    .child(email.clone()),
            );
            has_status = true;
        }
        if let Some(login_id) = &self.oauth.login_id {
            status_row = status_row.child(widgets::muted(format!("вход {login_id}")));
            has_status = true;
        }
        if has_status {
            panel = panel.child(status_row);
        }
        if let Some(error) = &self.oauth.error {
            panel = panel.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme::bad())
                    .whitespace_normal()
                    .child(error.clone()),
            );
        }
        if let Some(copy_notice) = &self.oauth.copy_notice {
            panel = panel.child(widgets::muted(copy_notice.clone()));
        }
        panel.into_any_element()
    }

    /// One generated value row: label, value, explicit Copy and optional
    /// explicit "Open in browser".
    fn render_oauth_value_row(
        &self,
        label: &'static str,
        value: &str,
        key: &str,
        copy_label: &'static str,
        open_url: Option<String>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity();
        let value_to_copy = value.to_string();
        let copy = widgets::compact_button(
            format!("{key}-copy"),
            "Скопировать",
            true,
            move |_window: &mut Window, cx: &mut App| {
                entity.update(cx, |view, cx| {
                    view.copy_oauth_text(Some(value_to_copy.clone()), copy_label, cx);
                });
            },
        );

        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.0))
                    .text_color(theme::muted())
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font(gpui::font(theme::MONO_FAMILY))
                    .text_size(px(12.0))
                    .text_color(theme::text())
                    .truncate()
                    .child(value.to_string()),
            )
            .child(copy);
        if let Some(url) = open_url {
            let entity = cx.entity();
            let open = widgets::compact_button(
                format!("{key}-open"),
                "Открыть в браузере",
                true,
                move |_window: &mut Window, cx: &mut App| {
                    entity.update(cx, |view, cx| view.open_oauth_url(Some(url.clone()), cx));
                },
            );
            row = row.child(open);
        }
        row.into_any_element()
    }
}
