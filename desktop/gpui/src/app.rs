//! The application shell: sidebar, section routing and the sign-in screen.
//!
//! The shell owns the navigation and the session; every section is its own
//! view entity so it can keep its state (filters, drafts, scroll position)
//! while the operator moves around.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, FocusHandle, FontWeight, Render, ScrollHandle,
    Subscription, Window, div, px, rems, size,
};

use crate::api::{
    self, ApiClient, ApiError, CreateKeyBody, CreatedKey, Health, KeysResponse, Session,
};
use crate::theme;
use crate::views;

/// A section of the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    /// The `auto` combo, live: the model ladder and the platforms' quota.
    Auto,
    /// Gateway identity and row counts.
    Overview,
    /// Routing combos and their entries.
    Combos,
    /// Provider connections.
    Providers,
    /// Model catalogue and observed limits.
    ModelsLimits,
    /// API keys.
    Keys,
    /// Token and latency usage.
    Usage,
    /// Call log and application log.
    Logs,
    /// Ad-hoc chat completion playground.
    Playground,
}

impl Section {
    /// Every section, in sidebar order.
    pub const ALL: [Section; 9] = [
        Section::Auto,
        Section::Overview,
        Section::Combos,
        Section::Providers,
        Section::ModelsLimits,
        Section::Keys,
        Section::Usage,
        Section::Logs,
        Section::Playground,
    ];

    /// Stable icon and debug ID, independent of the visible locale.
    fn nav_key(self) -> &'static str {
        match self {
            Section::Auto => "Auto",
            Section::Overview => "Overview",
            Section::Combos => "Combos",
            Section::Providers => "Providers",
            Section::ModelsLimits => "Models & Limits",
            Section::Keys => "Keys",
            Section::Usage => "Usage",
            Section::Logs => "Logs",
            Section::Playground => "Playground",
        }
    }

    fn group_heading(self) -> Option<&'static str> {
        match self {
            Section::Auto => Some("Работа"),
            Section::Combos => Some("Настройка"),
            Section::Usage => Some("Диагностика"),
            _ => None,
        }
    }

    /// Localized sidebar label.
    pub fn label(self) -> &'static str {
        match self {
            Section::Auto => "Авто",
            Section::Overview => "Обзор",
            Section::Combos => "Комбинации",
            Section::Providers => "Провайдеры",
            Section::ModelsLimits => "Модели и лимиты",
            Section::Keys => "Ключи",
            Section::Usage => "Использование",
            Section::Logs => "Журнал",
            Section::Playground => "Проверка запроса",
        }
    }
}

/// The state of the first-run check on the sign-in screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstRunState {
    /// The probe has not completed yet.
    Unknown,
    /// A fresh database: no keys exist and auth is open.
    Fresh,
    /// Keys exist or auth is required — show the normal sign-in.
    Normal,
}

/// Classify the result of `GET /api/keys` for the first-run flow.
///
/// - 200 with an empty key list and no read error means a fresh install.
/// - 401/403, a non-empty list, or a gateway-side read error means the
///   normal sign-in should be shown.
/// - A transport or other error is treated as the normal sign-in; the caller
///   surfaces the gateway-unreachable banner.
pub fn classify_first_run(result: Result<KeysResponse, ApiError>) -> FirstRunState {
    match result {
        Ok(response) if response.error.is_none() && response.keys.is_empty() => {
            FirstRunState::Fresh
        }
        Ok(_) => FirstRunState::Normal,
        Err(error) if error.status == 401 || error.status == 403 => FirstRunState::Normal,
        Err(_) => FirstRunState::Normal,
    }
}

/// The root view of the desktop app.
pub struct AppShell {
    section: Section,
    views: HashMap<Section, AnyView>,
    key_input: Entity<crate::widgets::TextInput>,
    health: Option<Health>,
    banner: Option<String>,
    first_run: FirstRunState,
    creating_key: bool,
    nav_focus: [FocusHandle; Section::ALL.len()],
    nav_scroll: ScrollHandle,
    /// Keeps the session watcher alive: dropping it would stop the shell from
    /// learning that the session ended.
    _session_watch: Option<Subscription>,
    _tab_navigation: Subscription,
}

/// The 12×12 cell matrix of the application mark, copied from the small
/// master (`desktop/gpui/packaging/icon-src/icon-small.svg`, the macOS icon
/// for sizes up to 64 px). `#` is a white cell, `.` is the dark plate.
const BRAND_CELLS: [&str; 12] = [
    "###......###",
    "###......###",
    "###......###",
    "###..#######",
    "###..#######",
    "###..##..###",
    "###..##..###",
    "#######..###",
    "#######..###",
    "###......###",
    "###......###",
    "###......###",
];

/// The dot-matrix H mark at both entry points.
fn brand() -> impl IntoElement {
    let mark = div().flex().flex_col().children(BRAND_CELLS.map(|row| {
        div().flex().children(row.chars().map(|cell| {
            let filled = cell == '#';
            let cell = div().size(px(2.));
            if filled {
                cell.bg(theme::paper())
            } else {
                cell
            }
        }))
    }));
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .size(px(28.))
                .flex_none()
                .rounded(px(6.))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::bg())
                .flex()
                .items_center()
                .justify_center()
                .child(mark),
        )
        .child(
            div()
                .text_size(rems(14.0 / 16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child("Heterion Router"),
        )
}

impl AppShell {
    /// Build the shell. A stored operator key signs the operator straight in;
    /// otherwise the first-run probe runs when the sign-in screen appears.
    pub fn new(cx: &mut Context<Self>) -> Self {
        // GPUI supplies the tab order but does not bind Tab to it. Scope this
        // to the shell's window, including the first Tab before any click.
        let entity_id = cx.entity_id();
        let tab_navigation = api::app_mut(cx).intercept_keystrokes(move |event, window, cx| {
            let stroke = &event.keystroke;
            let mods = stroke.modifiers;
            if stroke.key == "tab"
                && !mods.platform
                && !mods.control
                && !mods.alt
                && !mods.function
                && let Some(root) = window.root::<Self>().flatten()
                && root.entity_id() == entity_id
            {
                if mods.shift {
                    window.focus_prev();
                } else {
                    window.focus_next();
                }
                root.read(cx).reveal_focused_section(window);
                window.prevent_default();
                cx.stop_propagation();
            }
        });
        let shell = cx.entity().downgrade();
        let key_input = cx.new(|cx| crate::widgets::TextInput::new(cx, ""));
        key_input.update(cx, |input, _| {
            input.set_placeholder("sk-…");
            input.set_password(true);
            input.set_on_submit(move |_, _, app| {
                // The input entity is still being updated by the key event.
                let shell = shell.clone();
                app.defer(move |app| {
                    let _ = shell.update(app, |shell, cx| shell.sign_in(cx));
                });
            });
        });

        let mut shell = Self {
            section: Section::Auto,
            views: HashMap::new(),
            key_input,
            health: None,
            banner: None,
            first_run: FirstRunState::Unknown,
            creating_key: false,
            nav_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            nav_scroll: ScrollHandle::new(),
            _session_watch: None,
            _tab_navigation: tab_navigation,
        };

        // The session can end anywhere: the operator signs out, or a view
        // gets a 401 and drops it (`report_error`). The shell must follow —
        // otherwise the dashboard stays on screen with a session that no
        // longer exists, and the operator cannot sign in again.
        shell._session_watch = Some(cx.observe_global::<Session>(|shell, cx| {
            if !api::app_mut(cx).global::<Session>().is_authenticated() {
                shell.views.clear();
                shell.section = Section::Auto;
                shell.banner = None;
                shell.first_run = FirstRunState::Unknown;
            }
            cx.notify();
        }));

        if let Some(key) = crate::secret::load() {
            cx.update_global::<Session, _>(|session, _| session.sign_in(key));
            shell.check_health(cx);
        } else {
            shell.probe_first_run(cx);
        }

        shell
    }

    /// The view of the active section, created on first use.
    fn section_view(&mut self, section: Section, cx: &mut Context<Self>) -> AnyView {
        if let Some(view) = self.views.get(&section) {
            return view.clone();
        }
        let view: AnyView = match section {
            Section::Auto => {
                let shell = cx.entity().downgrade();
                let view = cx.new(views::auto::AutoView::new);
                view.update(cx, |view, _| {
                    view.set_navigation(Arc::new(move |app| {
                        let _ = shell.update(app, |shell, cx| {
                            shell.navigate(Section::ModelsLimits, false, cx)
                        });
                    }));
                });
                view.into()
            }
            Section::Overview => {
                let a = cx.entity().downgrade();
                let b = a.clone();
                let view = cx.new(views::overview::OverviewView::new);
                view.update(cx, |view, view_cx| {
                    view.set_navigation(
                        Some(Arc::new(move |app| {
                            let _ =
                                a.update(app, |shell, cx| shell.navigate(Section::Usage, true, cx));
                        })),
                        Some(Arc::new(move |app| {
                            let _ = b.update(app, |shell, cx| {
                                shell.navigate(Section::ModelsLimits, false, cx)
                            });
                        })),
                    );
                    view.set_visible(true, view_cx);
                });
                view.into()
            }
            Section::Combos => cx.new(views::combos::CombosView::new).into(),
            Section::Providers => cx.new(views::providers::ProvidersView::new).into(),
            Section::Keys => cx.new(views::keys::KeysView::new).into(),
            Section::Usage => {
                let view = cx.new(views::usage::UsageView::new);
                view.update(cx, |view, cx| view.set_visible(true, cx));
                view.into()
            }
            Section::ModelsLimits => {
                let shell = cx.entity().downgrade();
                let view = cx.new(views::models_limits::ModelsLimitsView::new);
                view.update(cx, |view, cx| {
                    view.set_visible(true, cx);
                    view.set_connection_navigation(Arc::new(
                        move |provider, connection_id, app| {
                            let provider = provider.to_owned();
                            let connection_id = connection_id.to_owned();
                            let _ = shell.update(app, |shell, cx| {
                                shell.navigate(Section::Providers, false, cx);
                                if let Some(providers) =
                                    shell.views.get(&Section::Providers).cloned()
                                    && let Ok(providers) =
                                        providers.downcast::<views::providers::ProvidersView>()
                                {
                                    providers.update(cx, |view, cx| {
                                        view.open_connection(&provider, &connection_id, cx);
                                    });
                                }
                            });
                        },
                    ));
                    cx.notify();
                });
                view.into()
            }
            Section::Logs => cx.new(views::logs::LogsView::new).into(),
            Section::Playground => cx.new(views::playground::PlaygroundView::new).into(),
        };
        self.views.insert(section, view.clone());
        view
    }

    fn set_view_visible(view: AnyView, active: bool, cx: &mut Context<Self>) {
        if let Ok(view) = view.clone().downcast::<views::overview::OverviewView>() {
            view.update(cx, |view, cx| view.set_visible(active, cx));
        } else if let Ok(view) = view.clone().downcast::<views::usage::UsageView>() {
            view.update(cx, |view, cx| view.set_visible(active, cx));
        } else if let Ok(view) = view.downcast::<views::models_limits::ModelsLimitsView>() {
            view.update(cx, |view, cx| view.set_visible(active, cx));
        }
    }

    fn navigate(&mut self, section: Section, use_24_hours: bool, cx: &mut Context<Self>) {
        if section == self.section && !use_24_hours {
            return;
        }
        if let Some(view) = self.views.get(&self.section).cloned() {
            Self::set_view_visible(view, false, cx);
        }
        self.section = section;
        if use_24_hours && !self.views.contains_key(&section) {
            let view = cx.new(views::usage::UsageView::new);
            self.views.insert(section, view.into());
        }
        let existing = self.views.contains_key(&section);
        let view = self.section_view(section, cx);
        if use_24_hours && let Ok(usage) = view.clone().downcast::<views::usage::UsageView>() {
            usage.update(cx, |usage, cx| usage.show_24_hours(cx));
        }
        if existing {
            Self::set_view_visible(view, true, cx);
        }
        cx.notify();
    }

    /// Ask the gateway whether it is alive. Health needs no key.
    fn check_health(&mut self, cx: &mut Context<Self>) {
        let base = api::app_mut(cx).global::<Session>().base().to_string();
        let client = ApiClient::new(base, "");
        api::spawn_request(
            cx,
            move || client.get_json::<Health>("/healthz"),
            |result, shell: &mut AppShell, cx| match result {
                Ok(health) => {
                    shell.health = Some(health);
                    // The gateway is back: an old "unreachable" banner would
                    // keep lying about the state of the connection.
                    if shell
                        .banner
                        .as_deref()
                        .is_some_and(|message| message.starts_with("Нет связи со шлюзом"))
                    {
                        shell.banner = None;
                    }
                    cx.notify();
                }
                Err(error) => {
                    shell.health = None;
                    shell.banner = Some(format!("Нет связи со шлюзом: {error}"));
                    cx.notify();
                }
            },
        );
    }

    /// Probe the gateway to decide whether the first-run key creation should
    /// be offered. Runs without a bearer token so a fresh database stays open.
    fn probe_first_run(&mut self, cx: &mut Context<Self>) {
        self.first_run = FirstRunState::Unknown;
        let base = api::app_mut(cx).global::<Session>().base().to_string();
        let client = ApiClient::new(base, "");
        api::spawn_request(
            cx,
            move || client.get_json::<KeysResponse>("/api/keys"),
            |result, shell: &mut AppShell, cx| {
                shell.first_run = classify_first_run(result.clone());
                match result {
                    Err(error) if error.status == 0 => {
                        shell.banner = Some(format!("Нет связи со шлюзом: {error}"));
                    }
                    Err(error) if error.status >= 500 => {
                        shell.banner = Some(format!("Шлюз недоступен: {error}"));
                    }
                    _ => {}
                }
                cx.notify();
            },
        );
    }

    /// Create the first operator key on a fresh gateway and sign in with it.
    fn create_first_key(&mut self, cx: &mut Context<Self>) {
        if self.creating_key {
            return;
        }
        self.creating_key = true;
        self.banner = None;
        cx.notify();

        let base = api::app_mut(cx).global::<Session>().base().to_string();
        let client = ApiClient::new(base, "");
        let body = CreateKeyBody {
            name: "operator".to_string(),
        };
        api::spawn_request(
            cx,
            move || client.post_json::<CreatedKey, _>("/api/keys", &body),
            |result, shell: &mut AppShell, cx| {
                shell.creating_key = false;
                match result {
                    Ok(created) => {
                        let key = created.key.trim().to_string();
                        let mut store_failed = None;
                        if let Err(error) = crate::secret::store(&key) {
                            // A failed credential write is not fatal: the
                            // operator can still work in this session, they
                            // just have to create or paste a key again after
                            // a restart.
                            store_failed = Some(format!("Не удалось сохранить ключ: {error}"));
                        }
                        cx.update_global::<Session, _>(|session, _| session.sign_in(&key));
                        shell.key_input.update(cx, |input, _| input.clear());
                        shell.banner = store_failed;
                        shell.check_health(cx);
                    }
                    Err(error) => {
                        shell.banner = Some(error.message);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Store the operator key and open the dashboard.
    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let key = cx.read_entity(&self.key_input, |input, _app| input.value().to_string());
        if key.trim().is_empty() {
            self.banner = Some("Введите ключ API оператора.".into());
            cx.notify();
            return;
        }

        if let Err(error) = crate::secret::store(key.trim()) {
            // A failed credential write is not fatal: the operator can still
            // work in this session, they just have to paste the key again
            // after a restart.
            self.banner = Some(format!("Не удалось сохранить ключ: {error}"));
        } else {
            self.banner = None;
        }

        cx.update_global::<Session, _>(|session, _| session.sign_in(key.trim()));
        self.key_input.update(cx, |input, _| input.clear());
        self.check_health(cx);
        cx.notify();
    }

    /// Forget the operator key and return to the sign-in screen.
    fn sign_out(&mut self, cx: &mut Context<Self>) {
        let _ = crate::secret::clear();
        cx.update_global::<Session, _>(|session, _| session.sign_out());
        self.views.clear();
        self.section = Section::Auto;
        self.banner = None;
        self.first_run = FirstRunState::Unknown;
        self.creating_key = false;
        self.probe_first_run(cx);
        cx.notify();
    }

    /// Render the sign-in screen.
    fn render_login(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let shell = cx.entity();
        let on_submit = {
            let shell = shell.clone();
            move |_: &mut Window, cx: &mut App| {
                shell.update(cx, |shell, cx| shell.sign_in(cx));
            }
        };

        let mut card = div()
            .flex()
            .flex_col()
            .gap_3()
            .w_full()
            .max_w(rems(26.0))
            .p_6()
            .bg(theme::panel())
            .border_1()
            .border_color(theme::border())
            .rounded(px(theme::RADIUS))
            .child(brand())
            .child(
                div()
                    .mt_1()
                    .text_size(rems(1.5))
                    .line_height(rems(30.0 / 16.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child("Подключение к шлюзу"),
            )
            .child(crate::widgets::muted(
                "Ключ хранится на этом Mac и подтверждает доступ к шлюзу.",
            ));

        if self.first_run == FirstRunState::Fresh {
            let on_create = {
                let shell = shell.clone();
                move |_: &mut Window, cx: &mut App| {
                    shell.update(cx, |shell, cx| shell.create_first_key(cx));
                }
            };
            let create_label = if self.creating_key {
                "Создаём ключ…"
            } else {
                "Создать первый ключ"
            };
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .pt(px(4.0))
                    .pb(px(4.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Первый запуск"),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme::muted())
                            .child("У этого шлюза ещё нет ключей."),
                    )
                    .child(crate::widgets::primary_button(
                        "login-create-first-key",
                        create_label,
                        !self.creating_key,
                        on_create,
                    )),
            );
        }

        card = card
            .child(
                div()
                    .mt_1()
                    .text_size(px(12.))
                    .text_color(theme::text())
                    .child("Ключ API оператора"),
            )
            .child(self.key_input.clone());
        card = if self.first_run == FirstRunState::Fresh {
            card.child(crate::widgets::button(
                "app-open-dashboard",
                "Открыть панель",
                on_submit,
            ))
        } else {
            card.child(crate::widgets::primary_button(
                "app-open-dashboard",
                "Открыть панель",
                true,
                on_submit,
            ))
        };

        let mut root = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p_4()
            .gap_3()
            .bg(theme::bg());

        if let Some(message) = self.banner.clone() {
            root = root.child(
                div()
                    .w_full()
                    .max_w(px(408.))
                    .child(crate::widgets::error_banner(message)),
            );
        }

        root.child(card).into_any_element()
    }

    fn reveal_focused_section(&self, window: &Window) {
        let mut item = 0;
        for (section, focus) in Section::ALL.into_iter().zip(&self.nav_focus) {
            item += usize::from(section.group_heading().is_some());
            if focus.is_focused(window) {
                self.nav_scroll.scroll_to_item(item);
                break;
            }
            item += 1;
        }
    }

    /// Render the sidebar.
    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let (health_label, color) = match &self.health {
            Some(health) => {
                let (label, color) = if health.status == "ok" {
                    ("Шлюз доступен".into(), theme::muted())
                } else {
                    (format!("Шлюз: {}", health.status), theme::muted())
                };
                if health.backend.is_empty() {
                    (label, color)
                } else {
                    (format!("{label} · {}", health.backend), color)
                }
            }
            None if self
                .banner
                .as_deref()
                .is_some_and(|s| s.starts_with("Нет связи со шлюзом")) =>
            {
                ("Нет связи со шлюзом".into(), theme::failure())
            }
            None => ("Проверяем шлюз…".into(), theme::pending()),
        };

        let mut items: Vec<AnyElement> = Vec::new();
        for (section, focus) in Section::ALL.into_iter().zip(&self.nav_focus) {
            if let Some(group) = section.group_heading() {
                items.push(
                    div()
                        .px_2()
                        .pt_2()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(rems(12.0 / 16.0))
                        .line_height(rems(1.0))
                        .text_color(theme::muted())
                        .child(group)
                        .into_any_element(),
                );
            }
            let active = section == self.section;
            let shell = cx.entity();
            let label = section.label();
            items.push(
                crate::widgets::nav_entry(
                    section.nav_key(),
                    label,
                    active,
                    Some(focus.clone()),
                    move |_: &mut Window, cx: &mut App| {
                        shell.update(cx, |shell, cx| {
                            shell.navigate(section, false, cx);
                        });
                    },
                )
                .into_any_element(),
            );
        }

        let shell = cx.entity();
        let sign_out = move |_: &mut Window, cx: &mut App| {
            shell.update(cx, |shell, cx| shell.sign_out(cx));
        };

        div()
            .flex()
            .flex_col()
            .gap_1()
            .w(px(theme::SIDEBAR_WIDTH))
            .min_w(rems(10.25))
            .h_full()
            .flex_shrink_0()
            .bg(theme::bg())
            .border_r_1()
            .border_color(theme::border())
            .px_2()
            .py_2()
            .child(div().px_2().py_2().flex_none().child(brand()))
            .child(
                div()
                    .id(theme::element_id("section-list"))
                    .track_scroll(&self.nav_scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_1()
                    .children(items),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_2()
                    .py_2()
                    .flex_none()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .min_w_0()
                            .text_size(rems(12.0 / 16.0))
                            .line_height(rems(1.0))
                            .text_color(color)
                            .child(health_label),
                    ),
            )
            .child(crate::widgets::nav_entry(
                "Sign out",
                "Выйти",
                false,
                None,
                sign_out,
            ))
            .into_any_element()
    }

    /// Render the active section.
    fn render_content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let view = self.section_view(self.section, cx);
        if self.section == Section::ModelsLimits {
            // Its tab owns scrolling: give the list the remaining height.
            return div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .bg(theme::bg())
                .child(view)
                .into_any_element();
        }
        div()
            .flex_1()
            .h_full()
            .min_w_0()
            .id(theme::element_id("app-content"))
            .overflow_y_scroll()
            .bg(theme::bg())
            .child(view)
            .into_any_element()
    }
}

impl Render for AppShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let authenticated = api::app_mut(cx).global::<Session>().is_authenticated();

        if !authenticated {
            return self.render_login(cx);
        }

        let banner = self.banner.clone();
        div()
            .flex()
            .size_full()
            .bg(theme::bg())
            .text_color(theme::paper())
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(match banner {
                        Some(message) => crate::widgets::error_banner(message).into_any_element(),
                        None => div().into_any_element(),
                    })
                    .child(self.render_content(cx)),
            )
            .into_any_element()
    }
}

/// Default window size of the desktop app.
pub const WINDOW_WIDTH: f32 = 1280.0;
/// Default window height of the desktop app.
pub const WINDOW_HEIGHT: f32 = 860.0;

/// Compute the default window bounds, centered on the primary display.
pub fn default_bounds(cx: &mut App) -> gpui::WindowBounds {
    gpui::WindowBounds::Windowed(gpui::Bounds::centered(
        None,
        size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)),
        cx,
    ))
}

/// Report an error from a view back to the shell: authentication failures
/// drop the session, everything else is logged.
pub fn report_error<T>(cx: &mut Context<'_, T>, error: &ApiError) {
    if theme::is_auth_error(error) {
        cx.update_global::<Session, _>(|session, _| session.sign_out());
        return;
    }
    tracing::warn!(%error, "api request failed");
}
