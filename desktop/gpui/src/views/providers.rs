//! Providers — the provider connections and their credentials.
//!
//! Ported from `desktop/ui/src/views/Providers.svelte`: the same columns, the
//! same "only problems" filter, the same write endpoint
//! (`PATCH /api/connections/{id}`) and the same restart prompt the web view
//! shows when the active flag flipped.
//!
//! The gateway never sends a credential — only whether one is stored — and
//! this view never invents one either.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, CursorStyle, Entity, FocusHandle, Hsla, IntoElement, Render,
    ScrollHandle, SharedString, Window, div, px, rems, rgba,
};

use crate::api::{
    self, AccountQuota, AccountQuotas, Connection, ConnectionsResponse, CreateConnectionBody,
    CreateConnectionResponse, MatrixEntry, ProviderCatalog, ProviderInfo, RestartResponse,
    UpdateConnectionBody,
};
use crate::theme;
use crate::widgets::{self, ColumnAlign, ColumnDef, ColumnSizing, TextInput, Tone};

mod oauth;
#[cfg(test)]
#[allow(dead_code)]
mod quota;

use super::overview::{
    click, parse_utc, percentage, report_auth, safe_error, stored_utc, unix_now, unix_utc,
};

/// The columns of the provider matrix.
///
/// The last column holds the probe button, so it carries no label — the
/// header cell is empty rather than missing.
const MATRIX_COLUMNS: [&str; 7] = [
    "Провайдер",
    "Название",
    "Формат",
    "Модели",
    "Причина",
    "Проверка UTC",
    "",
];

/// The layout of the provider matrix table.
fn matrix_columns() -> [ColumnDef; 7] {
    [
        ColumnDef {
            label: MATRIX_COLUMNS[0],
            sizing: ColumnSizing::Fixed(120),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: MATRIX_COLUMNS[1],
            sizing: ColumnSizing::GrowBasis(160),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: MATRIX_COLUMNS[2],
            sizing: ColumnSizing::Fixed(84),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: MATRIX_COLUMNS[3],
            sizing: ColumnSizing::Fixed(64),
            align: ColumnAlign::Right,
        },
        ColumnDef {
            label: MATRIX_COLUMNS[4],
            sizing: ColumnSizing::GrowBasis(150),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: MATRIX_COLUMNS[5],
            sizing: ColumnSizing::Fixed(210),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: MATRIX_COLUMNS[6],
            sizing: ColumnSizing::Fixed(80),
            align: ColumnAlign::Left,
        },
    ]
}

/// The groups the matrix is filtered by.
///
/// The groups are the reasons of the matrix, folded into the four the
/// operator works with: served, needs code, dead, waiting for a key — plus
/// the leftovers that belong to none of them.
const MATRIX_GROUPS: [(&str, &str); 6] = [
    ("all", "Все"),
    ("served", "Обслуживается"),
    ("code", "Нужна поддержка"),
    ("dead", "Недоступен"),
    ("key", "Нужен ключ"),
    ("other", "Прочие"),
];

/// The notice shown when a save flipped the active flag.
const RESTART_NOTICE: &str = "Активность сохранена. Чтобы применить изменение, перезапустите шлюз.";
/// The notice shown while the gateway is coming back.
const RESTART_WAITING: &str = "Перезапуск запрошен · ждём ответа шлюза…";

/// The response of `PATCH /api/connections/{id}`.
///
/// The gateway answers `{status, id, is_active, priority, restart_required}`;
/// `api.rs` carries no type for it, so the view keeps the one field it needs.
#[derive(Debug, Clone, serde::Deserialize)]
struct ConnectionUpdate {
    /// `true` when the active flag flipped — the gateway builds its backends
    /// at startup, so the change only lands after a restart.
    #[serde(default)]
    restart_required: bool,
}

/// The `/healthz` payload as the restart poller needs it.
///
/// `api::Health` carries the status and the backend only; the poll compares
/// `started_unix` to tell the new process from the one it asked to restart.
#[derive(Debug, Clone, serde::Deserialize)]
struct HealthProbe {
    /// `ok` when the gateway is serving.
    #[serde(default)]
    status: String,
    /// Unix time the serving process started.
    #[serde(default)]
    started_unix: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum RestartOutcome {
    UnknownStart,
    Unavailable,
    Unchanged,
    Confirmed,
}

fn restart_outcome(before: u64, probe: Option<HealthProbe>) -> RestartOutcome {
    match probe {
        Some(p) if p.status == "ok" => {
            if before == 0 || p.started_unix == 0 {
                RestartOutcome::UnknownStart
            } else if p.started_unix > before {
                RestartOutcome::Confirmed
            } else {
                RestartOutcome::Unchanged
            }
        }
        _ => RestartOutcome::Unavailable,
    }
}

/// The Providers section.
pub struct ProvidersView {
    /// The loaded payload.
    pub data: Option<ConnectionsResponse>,
    /// The last failure, rendered as a banner.
    pub error: Option<String>,
    /// Whether a request is in flight.
    pub loading: bool,
    /// The last successful action, rendered as a notice.
    notice: Option<String>,
    /// Show only the connections that need attention.
    only_problems: bool,
    connection_search: Entity<TextInput>,
    matrix_search: Entity<TextInput>,
    registry: bool,
    opened: Option<String>,
    target: Option<(String, String)>,
    details_focus: FocusHandle,
    row_focus: std::collections::HashMap<String, FocusHandle>,
    scroll: ScrollHandle,
    matrix_scroll: ScrollHandle,
    row_height: gpui::Pixels,
    connections_error: Option<String>,
    connections_at: Option<u64>,
    matrix_error: Option<String>,
    matrix_at: Option<u64>,
    matrix_loading: bool,
    quota_at: Option<u64>,
    quota_loading: bool,
    /// The connection being saved right now.
    saving_id: Option<String>,
    /// The gateway must restart before the last change takes effect.
    restart_pending: bool,
    /// A restart is in flight.
    restarting: bool,
    /// The connection whose name is being edited.
    editing_id: Option<String>,
    /// The edited name.
    name_draft: String,
    /// The text field of the name editor.
    name_input: Entity<TextInput>,

    /// Whether the "add provider" form is open.
    add_form_open: bool,
    /// The provider catalogue, loaded once when the form opens.
    catalog: Option<ProviderCatalog>,
    /// Whether the catalogue is being loaded.
    catalog_loading: bool,
    /// The last catalogue loading failure.
    catalog_error: Option<String>,
    /// The provider selected in the add form.
    selected_provider: Option<String>,
    /// The name of the new connection.
    new_connection_name: String,
    /// The credential of the new connection. Kept only while the form is open.
    new_api_key: String,
    /// The priority of the new connection, as typed.
    new_priority: String,
    /// Whether the new connection is being created.
    creating: bool,
    /// A validation or server error inside the add form.
    add_form_error: Option<String>,
    /// The name field of the add form.
    add_name_input: Entity<TextInput>,
    /// The key field of the add form.
    add_key_input: Entity<TextInput>,
    /// The priority field of the add form.
    add_priority_input: Entity<TextInput>,
    /// The search query over the provider catalogue.
    catalog_filter: String,
    /// The search field of the add form.
    catalog_filter_input: Entity<TextInput>,

    /// The whole registry with the measured reason of each provider (ADR-032).
    matrix: Vec<MatrixEntry>,
    /// Which group of the matrix is shown (`all` shows every row).
    matrix_group: &'static str,
    /// The provider being probed right now.
    probing_id: Option<String>,
    /// The latest per-account quota readings, when loaded.
    quotas: Option<AccountQuotas>,
    /// The last failure while loading the account quotas.
    quota_error: Option<String>,
    /// The native OAuth login panel.
    oauth: oauth::OAuthState,
}

impl ProvidersView {
    /// Build the view and load its data.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| TextInput::new(cx, ""));
        name_input.update(cx, |input, _| {
            input.set_placeholder("Название подключения");
        });

        let add_name_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "");
            input.set_placeholder("Название подключения");
            input
        });
        let add_key_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "");
            input.set_placeholder("Ключ API");
            input.set_password(true);
            input
        });
        let add_priority_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "");
            input.set_placeholder("Необязательно");
            input
        });
        let catalog_filter_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "");
            input.set_placeholder("Найти площадку");
            input
        });

        let mut view = Self {
            data: None,
            error: None,
            loading: false,
            notice: None,
            only_problems: false,
            connection_search: cx.new(|cx| {
                let mut input = TextInput::new(cx, "");
                input.set_placeholder("Найти провайдера или подключение");
                input
            }),
            matrix_search: cx.new(|cx| {
                let mut input = TextInput::new(cx, "");
                input.set_placeholder("Найти площадку");
                input
            }),
            registry: false,
            opened: None,
            target: None,
            details_focus: cx.focus_handle(),
            row_focus: Default::default(),
            scroll: ScrollHandle::new(),
            matrix_scroll: ScrollHandle::new(),
            row_height: px(36.),
            connections_error: None,
            connections_at: None,
            matrix_error: None,
            matrix_at: None,
            matrix_loading: false,
            quota_at: None,
            quota_loading: false,
            saving_id: None,
            restart_pending: false,
            restarting: false,
            editing_id: None,
            name_draft: String::new(),
            name_input,
            add_form_open: false,
            catalog: None,
            catalog_loading: false,
            catalog_error: None,
            selected_provider: None,
            new_connection_name: String::new(),
            new_api_key: String::new(),
            new_priority: String::new(),
            creating: false,
            add_form_error: None,
            add_name_input,
            add_key_input,
            add_priority_input,
            catalog_filter: String::new(),
            catalog_filter_input,
            matrix: Vec::new(),
            matrix_group: "all",
            probing_id: None,
            quotas: None,
            quota_error: None,
            oauth: oauth::OAuthState::new(),
        };

        for (search, scroll) in [
            (&view.connection_search, &view.scroll),
            (&view.matrix_search, &view.matrix_scroll),
        ] {
            let owner = cx.weak_entity();
            let scroll = scroll.clone();
            search.update(cx, |input, _| {
                input.set_on_change(move |_, cx| {
                    scroll.set_offset(gpui::point(px(0.), px(0.)));
                    let _ = owner.update(cx, |_, cx| cx.notify());
                });
            });
        }

        // The name editor reports every keystroke back to the view.
        let weak = cx.weak_entity();
        view.name_input.update(cx, |input, _| {
            let changed = weak.clone();
            input.set_on_change(move |value, cx| {
                let _ = changed.update(cx, |view, cx| {
                    view.name_draft = value.to_string();
                    cx.notify();
                });
            });
            let submitted = weak.clone();
            input.set_on_submit(move |value, _window, cx| {
                let _ = submitted.update(cx, |view, cx| {
                    view.commit_name(value.to_string(), cx);
                });
            });
        });

        // The add form fields report every keystroke back to the view.
        let weak_name = cx.weak_entity();
        view.add_name_input.update(cx, |input, _| {
            let changed = weak_name.clone();
            input.set_on_change(move |value, cx| {
                let _ = changed.update(cx, |view, cx| {
                    view.new_connection_name = value.to_string();
                    view.add_form_error = None;
                    cx.notify();
                });
            });
            let submitted = weak_name.clone();
            input.set_on_submit(move |_value, _window, cx| {
                let _ = submitted.update(cx, |view, cx| {
                    view.submit_add_connection(cx);
                });
            });
        });

        let weak_key = cx.weak_entity();
        view.add_key_input.update(cx, |input, _| {
            let changed = weak_key.clone();
            input.set_on_change(move |value, cx| {
                let _ = changed.update(cx, |view, cx| {
                    view.new_api_key = value.to_string();
                    view.add_form_error = None;
                    cx.notify();
                });
            });
            let submitted = weak_key.clone();
            input.set_on_submit(move |_value, _window, cx| {
                let _ = submitted.update(cx, |view, cx| {
                    view.submit_add_connection(cx);
                });
            });
        });

        let weak_priority = cx.weak_entity();
        view.add_priority_input.update(cx, |input, _| {
            let changed = weak_priority.clone();
            input.set_on_change(move |value, cx| {
                let _ = changed.update(cx, |view, cx| {
                    view.new_priority = value.to_string();
                    view.add_form_error = None;
                    cx.notify();
                });
            });
            let submitted = weak_priority.clone();
            input.set_on_submit(move |_value, _window, cx| {
                let _ = submitted.update(cx, |view, cx| {
                    view.submit_add_connection(cx);
                });
            });
        });

        // The catalogue holds hundreds of providers: the search field is what
        // makes one of them findable.
        let weak_filter = cx.weak_entity();
        view.catalog_filter_input.update(cx, |input, _| {
            let changed = weak_filter.clone();
            input.set_on_change(move |value, cx| {
                let _ = changed.update(cx, |view, cx| {
                    view.catalog_filter = value.to_string();
                    cx.notify();
                });
            });
        });

        view.refresh(cx);
        view
    }

    /// Called by the shell after navigating from Models & Limits. No API read by ID.
    #[allow(dead_code)] // caller is owned by the shell
    pub fn open_connection(&mut self, provider: &str, connection_id: &str, cx: &mut Context<Self>) {
        if provider.is_empty() || connection_id.is_empty() {
            return;
        }
        self.registry = false;
        self.target = Some((provider.into(), connection_id.into()));
        cx.notify();
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_connections(cx);
        self.load_matrix(cx);
        self.load_accounts(cx);
        self.load_oauth_providers(cx);
    }

    fn load_connections(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.loading {
            return;
        }
        self.loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<ConnectionsResponse>("/api/connections"),
            |result, view: &mut Self, cx| {
                view.loading = false;
                match result {
                    Ok(data) if data.connection_error.is_none() => {
                        let old = view.keys(cx, false);
                        view.row_focus
                            .retain(|id, _| data.connections.iter().any(|row| row.id == *id));
                        view.data = Some(data);
                        if view
                            .opened
                            .as_deref()
                            .is_some_and(|id| view.connection(id).is_none())
                        {
                            view.opened = None;
                            view.editing_id = None;
                        }
                        restore_scroll(&view.scroll, &old, &view.keys(cx, false), view.row_height);
                        view.connections_error = None;
                        view.connections_at = u64::try_from(unix_now()).ok();
                    }
                    Ok(_) => {
                        view.connections_error = Some("Хранилище подключений недоступно".into())
                    }
                    Err(error) => {
                        view.connections_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn load_matrix(&mut self, cx: &mut Context<Self>) {
        if self.probing_id.is_some() {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.matrix_loading {
            return;
        }
        self.matrix_loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<ProviderCatalog>("/api/providers"),
            |result, view: &mut Self, cx| {
                view.matrix_loading = false;
                match result {
                    Ok(catalog) => {
                        let old = view.keys(cx, true);
                        view.matrix = catalog.matrix;
                        restore_scroll(
                            &view.matrix_scroll,
                            &old,
                            &view.keys(cx, true),
                            view.row_height,
                        );
                        view.matrix_error = None;
                        view.matrix_at = u64::try_from(unix_now()).ok();
                    }
                    Err(error) => {
                        view.matrix_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn load_accounts(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.quota_loading {
            return;
        }
        self.quota_loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<AccountQuotas>("/api/accounts/quota"),
            |result, view: &mut Self, cx| {
                view.quota_loading = false;
                match result {
                    Ok(data) if data.connection_error.is_none() => {
                        view.quotas = Some(data);
                        view.quota_error = None;
                        view.quota_at = u64::try_from(unix_now()).ok();
                    }
                    Ok(_) => view.quota_error = Some("Хранилище подключений недоступно".into()),
                    Err(error) => {
                        view.quota_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn matrix_matches(&self, row: &MatrixEntry, query: &str) -> bool {
        (self.matrix_group == "all" || matrix_group_of(&row.reason) == self.matrix_group)
            && (row.id.to_lowercase().contains(query) || row.name.to_lowercase().contains(query))
    }

    fn keys(&self, cx: &Context<Self>, registry: bool) -> Vec<String> {
        if registry {
            let query = self.matrix_search.read(cx).value().trim().to_lowercase();
            self.matrix
                .iter()
                .filter(|row| self.matrix_matches(row, &query))
                .map(|row| row.id.clone())
                .collect()
        } else {
            let query = self
                .connection_search
                .read(cx)
                .value()
                .trim()
                .to_lowercase();
            self.data
                .iter()
                .flat_map(|data| &data.connections)
                .filter(|row| matches_connection(row, &query, self.only_problems))
                .map(|row| row.id.clone())
                .collect()
        }
    }

    /// Probe one provider again — a measurement goes stale.
    fn probe_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.probing_id.is_some() || self.matrix_loading {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        let path = format!("/api/providers/{id}/probe");
        self.probing_id = Some(id.to_string());
        self.matrix_error = None;

        api::spawn_request(
            cx,
            move || client.post_json::<serde_json::Value, _>(&path, &serde_json::json!({})),
            |result, view: &mut ProvidersView, cx| {
                view.probing_id = None;
                match result {
                    Ok(_) => view.load_matrix(cx),
                    Err(error) => {
                        view.matrix_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// The provider matrix — the whole registry with the measured reason.
    ///
    /// The groups are the filter: served, needs code, dead, waiting for a
    /// key. The reason on every row is what the platform answered, not what
    /// the registry claims (ADR-032).
    fn render_matrix(&self, cx: &Context<Self>) -> AnyElement {
        let mut section = div()
            .flex()
            .flex_col()
            .w_full()
            .gap_2()
            .child(widgets::page_header(
                "Реестр",
                "Статус площадки не определяет состояние авторизации аккаунта.",
            ));

        // The group filter: the active group is the highlighted one.
        let mut filters = div().flex().flex_wrap().items_center().gap_2();
        for (id, label) in MATRIX_GROUPS {
            let count = self
                .matrix
                .iter()
                .filter(|row| id == "all" || matrix_group_of(&row.reason) == id)
                .count();
            let view = cx.entity();
            let group = id;
            let text = format!("{label} {count}");
            let on_click = move |_window: &mut Window, cx: &mut App| {
                view.update(cx, |view, cx| {
                    view.matrix_group = group;
                    view.matrix_scroll.set_offset(gpui::point(px(0.), px(0.)));
                    cx.notify();
                });
            };
            let button = if self.matrix_group == id {
                widgets::primary_button(
                    format!("providers-matrix-group:{id}"),
                    text,
                    true,
                    on_click,
                )
                .into_any_element()
            } else {
                widgets::compact_button(
                    format!("providers-matrix-group:{id}"),
                    text,
                    true,
                    on_click,
                )
            };
            filters = filters.child(button);
        }
        let query = self.matrix_search.read(cx).value().trim().to_lowercase();
        let rows: Vec<_> = self
            .matrix
            .iter()
            .filter(|row| self.matrix_matches(row, &query))
            .map(|row| self.render_matrix_row(row, cx))
            .collect();
        section = section
            .child(snapshot_status(
                "Реестр",
                self.matrix_at,
                self.matrix_loading,
                self.matrix_error.as_deref(),
            ))
            .child(widgets::button(
                "providers-reload-matrix",
                "Прочитать реестр",
                click(cx, |view, _, cx| view.load_matrix(cx)),
            ))
            .child(self.matrix_search.clone())
            .child(filters)
            .when(rows.is_empty() && self.matrix_at.is_some(), |panel| {
                panel.child(widgets::empty_state(
                    "Нет совпадений · очистите поиск или смените группу",
                ))
            })
            .child(widgets::defined_header(&matrix_columns()))
            .child(
                div()
                    .id("providers-registry-list")
                    .overflow_y_scroll()
                    .track_scroll(&self.matrix_scroll)
                    .flex()
                    .flex_col()
                    .max_h(rems(20.))
                    .children(rows),
            );
        section.into_any_element()
    }

    /// One row of the provider matrix.
    fn render_matrix_row(&self, row: &MatrixEntry, cx: &Context<Self>) -> AnyElement {
        let probing = self.probing_id.as_deref() == Some(row.id.as_str());
        let view = cx.entity();
        let id = row.id.clone();
        let on_click = move |_window: &mut Window, cx: &mut App| {
            view.update(cx, |view, cx| view.probe_provider(&id, cx));
        };
        let probe = widgets::compact_button(
            format!("providers-matrix-probe:{}", row.id),
            if probing {
                "Проверяем…"
            } else {
                "Проверить"
            },
            self.probing_id.is_none() && !self.matrix_loading,
            on_click,
        );

        let short_utc = |ts: Option<&str>| {
            let full = stored_utc(ts);
            if full.len() >= 16 && full.as_bytes().get(4) == Some(&b'-') {
                full[5..16].to_string()
            } else {
                full
            }
        };
        let probe_label = match &row.last_probe {
            Some(probe) => {
                let status = probe
                    .status
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "—".to_string());
                format!(
                    "{status} · {}{}",
                    short_utc(Some(&probe.at)),
                    if probe.stale { " · старая" } else { "" }
                )
            }
            None => "Проба: нет".to_string(),
        };
        let probe_text = format!(
            "{probe_label}\nАккаунты: {}/{}",
            row.accounts.active, row.accounts.total
        );

        let cells = vec![
            mono_truncated(row.id.clone()).into_any_element(),
            muted_truncated(dash(&row.name)).into_any_element(),
            mono_truncated(dash(&row.format)).into_any_element(),
            widgets::number(row.models.to_string()).into_any_element(),
            widgets::compact_badge(
                reason_label(&row.reason),
                if row.served { Tone::Ok } else { Tone::Bad },
            )
            .into_any_element(),
            mono_muted(probe_text).into_any_element(),
            probe.into_any_element(),
        ];

        widgets::defined_row(&matrix_columns(), cells, f32::from(self.row_height))
    }

    /// Patch one connection.
    ///
    /// `restart_required` in the answer means the active flag flipped: the
    /// gateway builds its backends at startup, so the change waits for a
    /// restart.
    fn save(&mut self, id: &str, patch: UpdateConnectionBody, cx: &mut Context<Self>) {
        if self.saving_id.is_some() {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        let path = format!("/api/connections/{id}");
        self.saving_id = Some(id.to_string());
        self.error = None;
        self.notice = None;

        api::spawn_request(
            cx,
            move || client.patch_json::<ConnectionUpdate, _>(&path, &patch),
            |result, view: &mut ProvidersView, cx| {
                match result {
                    Ok(updated) => {
                        view.notice = Some(if updated.restart_required {
                            view.restart_pending = true;
                            RESTART_NOTICE.to_string()
                        } else {
                            "Сохранено.".to_string()
                        });
                        view.refresh(cx);
                    }
                    Err(error) => {
                        view.error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                view.saving_id = None;
                cx.notify();
            },
        );
    }

    /// Flip the active flag of a connection.
    fn set_active(&mut self, id: &str, active: bool, cx: &mut Context<Self>) {
        self.save(
            id,
            UpdateConnectionBody {
                is_active: Some(active),
                ..Default::default()
            },
            cx,
        );
    }

    /// Move a connection one step up or down the dispatch order.
    fn set_priority(&mut self, id: &str, priority: i64, cx: &mut Context<Self>) {
        self.save(
            id,
            UpdateConnectionBody {
                priority: Some(priority),
                ..Default::default()
            },
            cx,
        );
    }

    /// Start editing the display name of a connection.
    fn start_editing(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(row) = self
            .data
            .as_ref()
            .and_then(|data| data.connections.iter().find(|row| row.id == id))
        else {
            return;
        };
        let name = row.name.clone();
        self.editing_id = Some(id.to_string());
        self.name_draft = name.clone();
        self.name_input.update(cx, |input, _| input.set_value(name));
        cx.notify();
    }

    /// Save the edited display name.
    fn commit_name(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(id) = self.editing_id.clone() else {
            return;
        };
        self.editing_id = None;
        self.name_draft.clear();

        let name = name.trim().to_string();
        if name.is_empty() {
            self.error = Some("Введите название подключения".to_string());
            cx.notify();
            return;
        }

        self.save(
            &id,
            UpdateConnectionBody {
                name: Some(name),
                ..Default::default()
            },
            cx,
        );
    }

    /// Ask the gateway to restart and wait until it serves again.
    ///
    /// An unsupervised gateway requires a manual restart.
    fn restart_gateway(&mut self, cx: &mut Context<Self>) {
        if self.restarting {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if cx.global::<api::Session>().bundled {
            cx.restart();
            return;
        }
        self.restarting = true;
        self.error = None;
        self.notice = Some(RESTART_WAITING.to_string());

        api::spawn_request(
            cx,
            move || {
                let before = client
                    .get_json::<HealthProbe>("/healthz")
                    .map(|probe| probe.started_unix)?;
                if before == 0 {
                    return Ok(RestartOutcome::UnknownStart);
                }

                client.post_json::<RestartResponse, _>("/api/restart", &serde_json::json!({}))?;

                // The gateway re-execs about two seconds after the 202, so the
                // poll waits for a process that did not exist before.
                let mut outcome = RestartOutcome::Unavailable;
                for _ in 0..30 {
                    std::thread::sleep(Duration::from_secs(2));
                    let probe = client.get_json::<HealthProbe>("/healthz").ok();
                    outcome = restart_outcome(before, probe);
                    if outcome == RestartOutcome::Confirmed {
                        break;
                    }
                }
                Ok(outcome)
            },
            |result, view: &mut ProvidersView, cx| {
                view.restarting = false;
                view.notice = None;
                match result {
                    Ok(RestartOutcome::Confirmed) => {
                        view.error = None;
                        view.notice = Some("Шлюз перезапущен и доступен.".to_string());
                        view.restart_pending = false;
                        view.refresh(cx);
                    }
                    Ok(outcome) => {
                        view.error = Some(
                            match outcome {
                                RestartOutcome::UnknownStart => {
                                    "Не удалось определить время запуска шлюза."
                                }
                                RestartOutcome::Unchanged => {
                                    "Шлюз доступен, но перезапуск не подтверждён."
                                }
                                _ => "Шлюз пока недоступен. Проверьте службу.",
                            }
                            .into(),
                        );
                    }
                    Err(error) => {
                        view.error = Some(if error.status == 409 {
                            "Перезапустите шлюз вручную: он не управляется launchd (HTTP 409)"
                                .into()
                        } else {
                            safe_error(&error)
                        });
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// The name cell: the display name, or the editor when it is open.
    fn render_name_cell(&self, row: &Connection, cx: &Context<Self>) -> AnyElement {
        if self.editing_id.as_deref() == Some(row.id.as_str()) {
            return self.render_name_editor(cx);
        }

        let view = cx.entity();
        let id = row.id.clone();
        let label = if row.name.is_empty() {
            "—".to_string()
        } else {
            row.name.clone()
        };

        div()
            .id(theme::element_id(format!("cell-name:{}", row.id)))
            .w_full()
            .min_w_0()
            .text_size(px(13.0))
            .text_color(theme::text())
            .truncate()
            .cursor(CursorStyle::PointingHand)
            .focusable()
            .tab_stop(true)
            .focus(|style| style.shadow(theme::focus_ring()))
            .on_click(move |_event, window, cx| {
                view.update(cx, |view, cx| view.start_editing(&id, cx));
                // The editor is open — put the caret in the field.
                let handle = {
                    let state = view.read(cx);
                    let input = state.name_input.read(cx);
                    input.focus_handle().clone()
                };
                window.focus(&handle);
            })
            .child(label)
            .into_any_element()
    }

    /// The name editor: the field plus save and cancel.
    fn render_name_editor(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();

        let saver = view.clone();
        let save = widgets::compact_button(
            "providers-name-save",
            "Сохранить",
            true,
            move |_window: &mut Window, cx: &mut App| {
                saver.update(cx, |view, cx| {
                    let draft = view.name_draft.clone();
                    view.commit_name(draft, cx);
                });
            },
        );

        let canceller = view.clone();
        let cancel = widgets::compact_button(
            "providers-name-cancel",
            "Отмена",
            true,
            move |_window: &mut Window, cx: &mut App| {
                canceller.update(cx, |view, cx| {
                    view.editing_id = None;
                    view.name_draft.clear();
                    cx.notify();
                });
            },
        );

        div()
            .flex()
            .items_center()
            .gap_1()
            .child(div().w(px(150.0)).child(self.name_input.clone()))
            .child(save)
            .child(cancel)
            .into_any_element()
    }

    /// One row of the connections table.
    fn render_details(&self, row: &Connection, cx: &Context<Self>) -> AnyElement {
        let saving = self.saving_id.is_some();
        let view = cx.entity();

        // active — on/off, disabled while this row is being saved
        let active_row = view.clone();
        let active_id = row.id.clone();
        let active_button = widgets::compact_button(
            format!("providers-active:{}", row.id),
            if row.is_active {
                "Отключить"
            } else {
                "Включить"
            },
            !saving,
            move |_window: &mut Window, cx: &mut App| {
                active_row.update(cx, |view, cx| {
                    let Some(row) = view.connection(&active_id) else {
                        return;
                    };
                    let active = !row.is_active;
                    view.set_active(&active_id, active, cx);
                });
            },
        );

        // priority — one step down, the value, one step up
        let lower_row = view.clone();
        let lower_id = row.id.clone();
        let lower = widgets::compact_button(
            format!("providers-priority-down:{}", row.id),
            "−",
            !saving,
            move |_window: &mut Window, cx: &mut App| {
                lower_row.update(cx, |view, cx| {
                    let Some(row) = view.connection(&lower_id) else {
                        return;
                    };
                    let priority = row.priority.saturating_sub(1);
                    view.set_priority(&lower_id, priority, cx);
                });
            },
        );

        let upper_row = view.clone();
        let upper_id = row.id.clone();
        let upper = widgets::compact_button(
            format!("providers-priority-up:{}", row.id),
            "+",
            !saving,
            move |_window: &mut Window, cx: &mut App| {
                upper_row.update(cx, |view, cx| {
                    let Some(row) = view.connection(&upper_id) else {
                        return;
                    };
                    let priority = row.priority.saturating_add(1);
                    view.set_priority(&upper_id, priority, cx);
                });
            },
        );

        let priority = div()
            .flex()
            .items_center()
            .gap_1()
            .child(lower)
            .child(widgets::number(row.priority.to_string()))
            .child(upper);

        let (credential_label, credential_tone) = credential_label(row);
        let test = row.test_status.as_deref().unwrap_or_default();
        let (test_label, test_tone) = match test {
            "ok" | "success" | "passed" | "valid" | "active" => {
                ("Проверка пройдена", Tone::Neutral)
            }
            "expired" | "needs_relogin" => ("Авторизация истекла", Tone::Warn),
            "error" | "failed" | "failure" | "invalid" => ("Проверка не пройдена", Tone::Bad),
            "stale" | "warning" => ("Проверка устарела", Tone::Warn),
            _ => ("Нет результата проверки", Tone::Neutral),
        };
        let account = self.account_for(row);
        let reading = account.and_then(|quota| quota.reading.as_ref());
        div()
            .id("providers-connection-details")
            .track_focus(&self.details_focus)
            .tab_stop(true)
            .focus(|style| style.shadow(theme::focus_ring()))
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    view.close_details(window, cx);
                    cx.stop_propagation();
                }
            }))
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .bg(theme::raised())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.render_name_cell(row, cx)),
                    )
                    .child(widgets::compact_button(
                        "providers-close-details",
                        "Свернуть",
                        true,
                        click(cx, Self::close_details),
                    )),
            )
            .child(widgets::muted(format!("Авторизация · {}", row.auth_type)))
            .child(widgets::compact_badge(credential_label, credential_tone))
            .child(widgets::compact_badge(test_label, test_tone))
            .child(widgets::muted(format!(
                "Срок авторизации: {}",
                stored_utc(row.expires_at.as_deref())
            )))
            .when(
                row.last_error
                    .as_ref()
                    .is_some_and(|error| !error.is_empty()),
                |d| d.child(widgets::muted("Зафиксирован сбой подключения")),
            )
            .child(widgets::muted(if row.servable {
                "Площадка: есть бэкенд"
            } else {
                "Площадка: нет бэкенда"
            }))
            .child(widgets::muted(format!(
                "Квота аккаунта · {}",
                quota_state(account)
            )))
            .child(widgets::mono(quota_windows(account)))
            .child(widgets::muted(format!(
                "Сброс короткого окна: {} · Сброс недельного: {}",
                unix_utc(reading.and_then(|r| r.short_reset_at)),
                unix_utc(reading.and_then(|r| r.weekly_reset_at))
            )))
            .child(widgets::muted(format!(
                "Измерено: {}",
                unix_utc(reading.map(|r| r.checked_at))
            )))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(widgets::muted("Приоритет"))
                    .child(priority),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(active_button)
                    .child(widgets::muted(if self.restart_pending {
                        "Нужен перезапуск шлюза, чтобы применить изменения"
                    } else {
                        "Изменение активности требует перезапуска шлюза"
                    })),
            )
            .into_any_element()
    }

    fn account_for(&self, row: &Connection) -> Option<&AccountQuota> {
        account_for(&self.quotas.as_ref()?.accounts, &row.provider, &row.id)
    }

    fn close_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.opened.take().and_then(|id| self.row_focus.get(&id));
        self.editing_id = None;
        window.focus(focus.unwrap_or(self.connection_search.read(cx).focus_handle()));
        cx.notify();
    }

    /// The connection with that id, if the gateway still knows it.
    fn connection(&self, id: &str) -> Option<&Connection> {
        self.data
            .as_ref()
            .and_then(|data| data.connections.iter().find(|row| row.id == id))
    }

    /// Open or close the add-provider form.
    fn toggle_add_form(&mut self, cx: &mut Context<Self>) {
        if self.add_form_open {
            self.close_add_form(cx);
            return;
        }
        self.add_form_open = true;
        self.add_form_error = None;
        self.notice = None;
        self.error = None;
        if self.catalog.is_none() {
            self.load_catalog(cx);
        }
        cx.notify();
    }

    /// Close the form and clear every secret and draft value from memory.
    fn close_add_form(&mut self, cx: &mut Context<Self>) {
        self.add_form_open = false;
        self.add_form_error = None;
        self.creating = false;
        self.selected_provider = None;
        self.new_connection_name.clear();
        self.new_api_key.clear();
        self.new_priority.clear();
        self.catalog_filter.clear();
        self.add_name_input.update(cx, |input, _| input.clear());
        self.add_key_input.update(cx, |input, _| input.clear());
        self.add_priority_input.update(cx, |input, _| input.clear());
        self.catalog_filter_input
            .update(cx, |input, _| input.clear());
        cx.notify();
    }

    /// Load the provider catalogue once and keep it in memory.
    fn load_catalog(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            self.catalog_error = Some("Нет активной сессии.".to_string());
            return;
        };
        self.catalog_loading = true;
        self.catalog_error = None;
        api::spawn_request(
            cx,
            move || client.get_json::<ProviderCatalog>("/api/providers"),
            |result, view: &mut ProvidersView, cx| {
                match result {
                    Ok(catalog) => {
                        view.catalog = Some(catalog);
                        view.catalog_error = None;
                    }
                    Err(error) => {
                        view.catalog_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                view.catalog_loading = false;
                cx.notify();
            },
        );
    }

    /// Pick a provider for the new connection.
    fn select_provider(&mut self, id: String, cx: &mut Context<Self>) {
        self.selected_provider = Some(id.clone());
        self.add_form_error = None;

        // A keyless or OAuth provider does not take a key: drop anything typed.
        let needs_key = self
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.providers.iter().find(|provider| provider.id == id))
            .map(|provider| provider.needs_key && provider.auth_type != "oauth")
            .unwrap_or(false);
        if !needs_key {
            self.new_api_key.clear();
            self.add_key_input.update(cx, |input, _| input.clear());
        }
        cx.notify();
    }

    /// The provider selected in the add form, if the catalogue still holds it.
    fn selected_provider_info(&self) -> Option<&ProviderInfo> {
        let id = self.selected_provider.as_deref()?;
        self.catalog
            .as_ref()
            .and_then(|catalog| catalog.providers.iter().find(|provider| provider.id == id))
    }

    /// Validate the form and create the connection.
    fn submit_add_connection(&mut self, cx: &mut Context<Self>) {
        if self.creating {
            return;
        }
        self.add_form_error = None;
        self.notice = None;
        self.error = None;

        let Some(provider_id) = self.selected_provider.clone() else {
            self.add_form_error = Some("Выберите провайдера.".to_string());
            cx.notify();
            return;
        };
        let Some(info) = self.selected_provider_info().cloned() else {
            self.add_form_error = Some("Выбранный провайдер недоступен.".to_string());
            cx.notify();
            return;
        };

        let name = self.new_connection_name.trim().to_string();
        if name.is_empty() {
            self.add_form_error = Some("Введите название подключения.".to_string());
            cx.notify();
            return;
        }

        if info.auth_type == "oauth" {
            self.add_form_error =
                Some("Для этого провайдера воспользуйтесь входом через OAuth.".to_string());
            cx.notify();
            return;
        }

        let needs_key = info.needs_key;
        let api_key = self.new_api_key.trim().to_string();
        if needs_key && api_key.is_empty() {
            self.add_form_error = Some("Введите ключ.".to_string());
            cx.notify();
            return;
        }

        let priority = if self.new_priority.trim().is_empty() {
            None
        } else {
            match self.new_priority.trim().parse::<i64>() {
                Ok(value) => Some(value),
                Err(_) => {
                    self.add_form_error = Some("Приоритет должен быть целым числом.".to_string());
                    cx.notify();
                    return;
                }
            }
        };

        let Some(client) = api::session_client(cx) else {
            self.add_form_error = Some("Нет активной сессии.".to_string());
            cx.notify();
            return;
        };

        let created_active = true;
        let body = CreateConnectionBody {
            provider: provider_id,
            name,
            api_key: if needs_key { api_key } else { String::new() },
            priority,
            is_active: Some(created_active),
        };

        self.creating = true;
        cx.notify();

        api::spawn_request(
            cx,
            move || client.post_json::<CreateConnectionResponse, _>("/api/connections", &body),
            move |result, view: &mut ProvidersView, cx| {
                // The secret is never kept after the request finishes.
                view.new_api_key.clear();
                view.add_key_input.update(cx, |input, _| input.clear());

                match result {
                    Ok(created) => {
                        view.close_add_form(cx);
                        view.error = None;
                        view.restart_pending = created.restart_required || created_active;
                        view.notice = Some(if view.restart_pending {
                            "Провайдер добавлен. Чтобы начать обслуживание, перезапустите шлюз."
                                .to_string()
                        } else {
                            "Провайдер добавлен.".to_string()
                        });
                        view.refresh(cx);
                    }
                    Err(error) => {
                        view.add_form_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                view.creating = false;
                cx.notify();
            },
        );
    }

    /// The "add provider" button and the form panel.
    fn render_add_section(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();

        let toggle = {
            let view = view.clone();
            widgets::compact_button(
                "providers-add-toggle",
                if self.add_form_open {
                    "Скрыть форму"
                } else {
                    "Добавить провайдера"
                },
                !self.creating,
                move |_window: &mut Window, cx: &mut App| {
                    view.update(cx, |view, cx| view.toggle_add_form(cx));
                },
            )
        };

        let oauth_view = view.clone();
        let oauth = widgets::compact_button(
            "providers-oauth-toggle",
            if self.oauth.open {
                "Скрыть OAuth"
            } else {
                "Вход через OAuth"
            },
            true,
            move |_window: &mut Window, cx: &mut App| {
                oauth_view.update(cx, |view, cx| view.toggle_oauth_panel(cx));
            },
        );

        let mut section = div()
            .flex()
            .flex_col()
            .gap_2()
            // Buttons are content-sized: inside a column they would stretch
            // to the full width of the page.
            .child(div().flex().gap_2().child(toggle).child(oauth));
        if self.add_form_open {
            section = section.child(self.render_add_form(cx));
        }
        if self.oauth.open {
            section = section.child(self.render_oauth_panel(cx));
        }
        section.into_any_element()
    }

    /// The form for creating a provider connection.
    fn render_add_form(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();

        let mut form = div()
            .flex()
            .flex_col()
            .gap_2()
            .p(px(12.0))
            .border_1()
            .border_color(theme::border())
            .rounded(px(theme::RADIUS))
            .bg(theme::panel());

        if let Some(error) = &self.catalog_error {
            form = form.child(widgets::error_banner(error.clone()));
            let retry = {
                let view = view.clone();
                widgets::compact_button(
                    "providers-catalog-retry",
                    "Повторить",
                    !self.catalog_loading,
                    move |_window: &mut Window, cx: &mut App| {
                        view.update(cx, |view, cx| view.load_catalog(cx));
                    },
                )
            };
            form = form.child(retry);
        } else if self.catalog_loading || self.catalog.is_none() {
            form = form.child(widgets::muted("Получаем список провайдеров…"));
            return form.into_any_element();
        }

        let all_providers = self
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers.as_slice())
            .unwrap_or(&[]);

        if all_providers.is_empty() {
            form = form.child(widgets::muted("Список провайдеров пуст."));
            return form.into_any_element();
        }

        // The search narrows the catalogue by name or id.
        let query = self.catalog_filter.trim();
        let providers: Vec<&ProviderInfo> = all_providers
            .iter()
            .filter(|provider| matches_query(provider, query))
            .collect();

        form = form.child(
            div()
                .text_size(px(13.0))
                .text_color(theme::text())
                .child("Провайдер"),
        );
        form = form.child(self.catalog_filter_input.clone());

        if providers.is_empty() {
            form = form.child(widgets::muted("Нет совпадений · очистите поиск."));
            return form.into_any_element();
        }

        let mut provider_rows: Vec<AnyElement> = Vec::new();
        for provider in providers {
            let id = provider.id.clone();
            let selected = self.selected_provider.as_deref() == Some(provider.id.as_str());
            let label = format!("{} ({})", provider.name, provider.id);
            let mut details = vec![provider.auth_type.clone(), provider.format.clone()];
            if provider.needs_key {
                details.push("Нужен ключ".to_string());
            } else {
                details.push("Ключ не нужен".to_string());
            }
            let details = details
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let row_view = view.clone();
            provider_rows.push(
                div()
                    .id(theme::element_id(format!(
                        "provider-option:{}",
                        provider.id
                    )))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p(px(8.0))
                    .rounded(px(theme::RADIUS_SM))
                    .border_1()
                    .border_color(if selected {
                        theme::accent()
                    } else {
                        theme::border()
                    })
                    .bg(if selected {
                        theme::panel_2()
                    } else {
                        theme::panel()
                    })
                    .cursor(CursorStyle::PointingHand)
                    .on_click(move |_event, _window, cx| {
                        row_view.update(cx, |view, cx| view.select_provider(id.clone(), cx));
                    })
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme::text())
                            .child(label),
                    )
                    .child(widgets::muted(details))
                    .into_any_element(),
            );
        }

        form = form.child(
            div()
                .id(theme::element_id("providers-catalog-list"))
                .flex()
                .flex_col()
                .gap_1()
                .h(px(180.0))
                .overflow_y_scroll()
                .children(provider_rows),
        );

        if let Some(selected) = self.selected_provider_info() {
            form = form.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme::text())
                            .child("Название подключения"),
                    )
                    .child(self.add_name_input.clone()),
            );

            if selected.auth_type == "oauth" {
                form = form.child(widgets::notice_banner(
                    "Для этого провайдера воспользуйтесь входом через OAuth.".to_string(),
                ));
            } else if selected.needs_key {
                form = form.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(theme::text())
                                .child("Ключ API"),
                        )
                        .child(self.add_key_input.clone()),
                );
            } else {
                form = form.child(widgets::muted("Этому провайдеру ключ не нужен."));
            }

            form = form.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme::text())
                            .child("Приоритет (необязательно)"),
                    )
                    .child(self.add_priority_input.clone()),
            );

            if let Some(error) = &self.add_form_error {
                form = form.child(widgets::error_banner(error.clone()));
            }

            let can_submit = !self.creating && selected.auth_type != "oauth";
            let save = {
                let view = view.clone();
                widgets::primary_button(
                    "providers-add-save",
                    if self.creating {
                        "Сохраняем…"
                    } else {
                        "Сохранить"
                    },
                    can_submit,
                    move |_window: &mut Window, cx: &mut App| {
                        view.update(cx, |view, cx| view.submit_add_connection(cx));
                    },
                )
            };
            let cancel = {
                let view = view.clone();
                widgets::compact_button(
                    "providers-add-cancel",
                    "Отмена",
                    !self.creating,
                    move |_window: &mut Window, cx: &mut App| {
                        view.update(cx, |view, cx| view.close_add_form(cx));
                    },
                )
            };

            form = form.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(save)
                    .child(cancel),
            );
        } else {
            form = form.child(widgets::muted("Выберите провайдера из реестра."));
        }

        form.into_any_element()
    }
}

impl Render for ProvidersView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.row_height = window.rem_size() * 2.25;
        if let Some((provider, id)) = self.target.clone()
            && self
                .connection(&id)
                .is_some_and(|row| row.provider == provider)
        {
            if !self.keys(cx, false).contains(&id) {
                self.only_problems = false;
                self.connection_search.update(cx, |input, _| input.clear());
            }
            if let Some(index) = self.keys(cx, false).iter().position(|key| *key == id) {
                self.scroll.scroll_to_item(index);
            }
            self.opened = Some(id);
            self.editing_id = None;
            self.target = None;
            window.focus(&self.details_focus);
        }
        let mut tabs = div().flex().gap_2();
        for (registry, label) in [(false, "Подключения"), (true, "Реестр")] {
            tabs = tabs.child(
                div()
                    .id(theme::element_id(format!("providers-tab-{registry}")))
                    .focusable()
                    .tab_stop(true)
                    .focus(|style| style.shadow(theme::focus_ring()))
                    .cursor(CursorStyle::PointingHand)
                    .px_2()
                    .py_1()
                    .border_b_2()
                    .border_color(if self.registry == registry {
                        theme::paper()
                    } else {
                        theme::bg()
                    })
                    .child(label)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.registry = registry;
                        cx.notify();
                    })),
            );
        }
        let mut page = div()
            .flex()
            .flex_col()
            .w_full()
            .gap_3()
            .child(widgets::page_header(
                "Провайдеры",
                "Подключения и доступность площадок — разные сведения.",
            ))
            .child(tabs);
        if let Some(error) = &self.error {
            page = page.child(widgets::error_banner(error.clone()));
        }
        if let Some(notice) = &self.notice {
            page = page.child(widgets::notice_banner(notice.clone()));
        }
        if self.restart_pending {
            page = page.child(widgets::compact_button(
                "providers-restart",
                if cx.global::<api::Session>().bundled {
                    "Перезапустить приложение и встроенный шлюз"
                } else if self.restarting {
                    "Перезапускаем…"
                } else {
                    "Перезапустить шлюз"
                },
                !self.restarting,
                click(cx, |view, _, cx| view.restart_gateway(cx)),
            ));
        }
        if self.registry {
            page = page.child(self.render_matrix(cx));
        } else {
            page = page.child(self.render_add_section(cx));
            let keys = self.keys(cx, false);
            for id in &keys {
                self.row_focus
                    .entry(id.clone())
                    .or_insert_with(|| cx.focus_handle());
            }
            let shown = keys.len();
            let total = self.data.as_ref().map_or(0, |data| data.connections.len());
            let rows = keys
                .iter()
                .filter_map(|id| {
                    let row = self.connection(id)?;
                    let focus = self.row_focus.get(id)?;
                    let selected = self.opened.as_ref() == Some(id);
                    let id = id.clone();
                    let account = self.account_for(row);
                    Some(
                        div()
                            .id(theme::element_id(format!("providers-row:{id}")))
                            .track_focus(focus)
                            .tab_stop(true)
                            .focus(|style| style.shadow(theme::focus_ring()))
                            .h(self.row_height)
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .border_b_1()
                            .border_color(theme::rule())
                            .cursor(CursorStyle::PointingHand)
                            .text_color(theme::paper())
                            .hover(|style| style.bg(theme::raised()))
                            .when(selected, |row| row.bg(theme::selected()))
                            .child(div().flex_1().min_w_0().truncate().child(
                                if row.name.is_empty() {
                                    "Без названия".to_string()
                                } else {
                                    row.name.clone()
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(widgets::mono(row.provider.clone())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(widgets::muted(connection_state(row))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(widgets::mono(quota_windows(account))),
                            )
                            .on_click(cx.listener(move |view, _, window, cx| {
                                if view.opened.as_ref() == Some(&id) {
                                    view.close_details(window, cx);
                                } else {
                                    view.opened = Some(id.clone());
                                    view.editing_id = None;
                                    window.focus(&view.details_focus);
                                    cx.notify();
                                }
                            })),
                    )
                })
                .collect::<Vec<_>>();
            page = page
                .child(snapshot_status(
                    "Подключения",
                    self.connections_at,
                    self.loading,
                    self.connections_error.as_deref(),
                ))
                .child(snapshot_status(
                    "Квоты аккаунтов",
                    self.quota_at,
                    self.quota_loading,
                    self.quota_error.as_deref(),
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(widgets::button(
                            "providers-reload-connections",
                            if self.connections_error.is_some() {
                                "Повторить чтение подключений"
                            } else {
                                "Прочитать подключения"
                            },
                            click(cx, |view, _, cx| view.load_connections(cx)),
                        ))
                        .child(widgets::button(
                            "providers-reload-quotas",
                            if self.quota_error.is_some() {
                                "Повторить чтение квот"
                            } else {
                                "Прочитать квоты"
                            },
                            click(cx, |view, _, cx| view.load_accounts(cx)),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w(rems(12.))
                                .child(self.connection_search.clone()),
                        )
                        .child(checkbox(
                            "providers-only-problems",
                            "Только проблемы",
                            self.only_problems,
                            click(cx, |view, _, cx| {
                                view.only_problems = !view.only_problems;
                                view.scroll.set_offset(gpui::point(px(0.), px(0.)));
                                cx.notify();
                            }),
                        ))
                        .child(widgets::muted(format!("{shown} / {total}"))),
                );
            if rows.is_empty() && self.connections_at.is_some() {
                page = page.child(widgets::empty_state(if total == 0 {
                    "Нет подключений"
                } else {
                    "Нет совпадений · очистите поиск или измените фильтр"
                }));
            }
            if let Some(row) = self
                .opened
                .as_deref()
                .filter(|id| keys.iter().any(|key| key == id))
                .and_then(|id| self.connection(id))
            {
                page = page.child(self.render_details(row, cx));
            }
            page = page.child(
                div()
                    .id("providers-connections-scroll")
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col()
                    .max_h(rems(18.))
                    .children(rows),
            );
        }
        div()
            .id("providers-page")
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .p(px(theme::CONTENT_PADDING_X))
                    .child(page),
            )
    }
}

fn restore_scroll(scroll: &ScrollHandle, old: &[String], new: &[String], row_height: gpui::Pixels) {
    if old == new || old.is_empty() || new.is_empty() {
        return;
    }
    let (top, offset) = scroll.logical_scroll_top();
    let next = (0..old.len())
        .find_map(|distance| {
            [top.saturating_add(distance), top.saturating_sub(distance)]
                .into_iter()
                .find_map(|i| {
                    old.get(i)
                        .and_then(|key| new.iter().position(|row| row == key))
                })
        })
        .unwrap_or_else(|| top.min(new.len() - 1));
    scroll.set_offset(gpui::point(px(0.), offset - row_height * next as f32));
}

fn snapshot_status(
    label: &str,
    at: Option<u64>,
    loading: bool,
    error: Option<&str>,
) -> impl IntoElement {
    let state = if loading {
        "Получаем снимок…".into()
    } else if let Some(error) = error {
        format!("Недоступно · {error}")
    } else {
        String::new()
    };
    widgets::muted(format!(
        "{label}: {state}{}",
        if at.is_some() {
            format!(" Получено {}", unix_utc(at))
        } else {
            " Нет снимка".into()
        }
    ))
}

fn account_for<'a>(
    accounts: &'a [AccountQuota],
    provider: &str,
    connection_id: &str,
) -> Option<&'a AccountQuota> {
    if connection_id.is_empty() {
        return None;
    }
    accounts
        .iter()
        .find(|quota| quota.connection_id == connection_id && quota.provider == provider)
}

fn quota_state(quota: Option<&AccountQuota>) -> &'static str {
    match quota.map(|q| q.status.as_str()) {
        Some("fresh") => "Свежий замер",
        Some("stale") => "Устарело",
        Some("disabled") => "Отключено",
        Some("unsupported") => "Не поддерживается",
        Some("needs_key") => "Нужен ключ",
        _ => "Нет замера",
    }
}

fn quota_windows(quota: Option<&AccountQuota>) -> String {
    let Some(reading) = quota.and_then(|q| q.reading.as_ref()) else {
        return quota_state(quota).into();
    };
    let short = if quota.is_some_and(|q| q.provider == "codex") {
        "5 ч"
    } else {
        "Короткое"
    };
    let stale = if quota.is_some_and(|q| q.status == "stale") {
        " · Устарело"
    } else {
        ""
    };
    format!(
        "{short}: {} · Неделя: {}{stale}",
        percentage(reading.short_remaining_pct),
        percentage(reading.weekly_remaining_pct)
    )
}

fn connection_state(row: &Connection) -> &'static str {
    if !row.is_active {
        "Отключено"
    } else if authorization_expired(row) {
        "Авторизация истекла"
    } else if needs_attention(row) {
        "Нужно внимание"
    } else {
        "Включено"
    }
}

fn authorization_expired(row: &Connection) -> bool {
    matches!(
        row.test_status.as_deref(),
        Some("expired" | "needs_relogin")
    ) || row.auth_type == "oauth"
        && row
            .expires_at
            .as_deref()
            .and_then(parse_utc)
            .is_some_and(|expires| expires <= unix_now().max(0) as u64)
}

/// A checkbox — gpui has none, so the view draws one.
fn checkbox(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    checked: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(theme::element_id(key))
        .focusable()
        .tab_stop(true)
        .focus(|style| style.bg(theme::panel_2()))
        .flex()
        .items_center()
        .gap_2()
        .cursor(CursorStyle::PointingHand)
        .on_click(move |_event, window, cx| on_click(window, cx))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .w(px(14.0))
                .h(px(14.0))
                .rounded(px(3.0))
                .border_1()
                .border_color(if checked {
                    theme::accent()
                } else {
                    theme::border()
                })
                .bg(if checked {
                    theme::accent()
                } else {
                    gpui::transparent_black()
                })
                .text_size(px(10.0))
                .text_color(Hsla::from(rgba(0x06101fff)))
                .child(if checked { "✓" } else { "" }),
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme::muted())
                .child(label.into()),
        )
}

/// Monospaced muted text — the `td.mono.muted` of the CSS bundle.
///
/// A long value (an error message, an expiry stamp) is cut with an ellipsis
/// instead of stretching the column.
fn mono_muted(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .font(gpui::font(theme::MONO_FAMILY))
        .text_size(px(12.0))
        .text_color(theme::muted())
        .truncate()
        .child(text.into())
}

/// Monospaced text that is cut with an ellipsis when the column is too narrow.
fn mono_truncated(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .font(gpui::font(theme::MONO_FAMILY))
        .text_size(px(12.0))
        .text_color(theme::text())
        .truncate()
        .child(text.into())
}

/// Muted text that is cut with an ellipsis when the column is too narrow.
fn muted_truncated(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .text_size(px(13.0))
        .text_color(theme::muted())
        .truncate()
        .child(text.into())
}

/// Whether a catalogue entry matches the search query.
///
/// An empty query matches everything. The query is matched against the id and
/// the display name, case-insensitively — the id is what the operator knows
/// from the registry, the name is what the catalogue shows.
fn matches_query(provider: &ProviderInfo, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    provider.id.to_lowercase().contains(&query) || provider.name.to_lowercase().contains(&query)
}

/// The em dash the Svelte view shows for an empty cell.
fn dash(value: &str) -> String {
    if value.is_empty() {
        "—".to_string()
    } else {
        value.to_string()
    }
}

/// The group a measured reason belongs to.
///
/// The reasons are the ones the gateway classifies (`provider_status.rs`);
/// the groups are the four the operator works with — served, needs code,
/// dead, waiting for a key — and the leftovers.
fn matrix_group_of(reason: &str) -> &'static str {
    match reason {
        "served" => "served",
        "unsupported_format" | "no_web_adapter" => "code",
        "dead_endpoint" | "not_a_chat_api" => "dead",
        "needs_key" | "no_connection_row" => "key",
        _ => "other",
    }
}

/// The short label of a measured reason.
///
/// The reason says what the platform answered; the label says what it means
/// for the operator.
fn reason_label(reason: &str) -> &'static str {
    match reason {
        "served" => "Обслуживается",
        "needs_key" => "Нужен ключ",
        "credits_required" => "Нужен баланс",
        "not_served" => "Не обслуживается",
        "no_connection_row" => "Нет подключения",
        "no_web_adapter" => "Нужен адаптер",
        "unsupported_format" => "Не поддержан формат",
        "not_a_chat_api" => "Не API чата",
        "dead_endpoint" => "Адрес недоступен",
        _ => "Причина неизвестна",
    }
}

/// Match stored rows directly, even for providers absent from the model registry.
fn matches_connection(row: &Connection, query: &str, only_problems: bool) -> bool {
    (!only_problems || needs_attention(row))
        && (query.is_empty()
            || row.provider.to_lowercase().contains(query)
            || row.name.to_lowercase().contains(query))
}

/// Whether a connection needs the operator's attention.
///
/// The Svelte filter keeps the inactive rows, the rows without a credential,
/// the rows the gateway cannot serve and the rows with a last error.
fn needs_attention(row: &Connection) -> bool {
    !row.is_active
        || !row.has_credential
        || !row.servable
        || authorization_expired(row)
        || row
            .last_error
            .as_deref()
            .is_some_and(|error| !error.is_empty())
}

/// The credential label and its tone — never the credential itself.
fn credential_label(row: &Connection) -> (&'static str, Tone) {
    if row.has_credential {
        if row.auth_type == "oauth" {
            ("Токен есть", Tone::Ok)
        } else {
            ("Ключ есть", Tone::Ok)
        }
    } else {
        ("Нет учётных данных", Tone::Bad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn bundled_restart_reopens_the_shell_without_requesting_launchd(cx: &mut gpui::TestAppContext) {
        let mut session = api::Session::new("http://127.0.0.1:0");
        session.bundled = true;
        cx.set_global(session);
        let view = cx.new(ProvidersView::new);
        let called = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = called.clone();
        let _subscription = cx.update(|app| {
            app.global_mut::<api::Session>().sign_in("fixture");
            app.on_app_restart(move |_| flag.set(true))
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.restart_pending = true;
            view.restart_gateway(cx);
            assert!(!view.restarting);
            assert!(view.notice.is_none());
        });
        assert!(called.get());
    }

    #[test]
    fn restart_requires_a_new_healthy_process() {
        let probe = |started_unix| {
            Some(HealthProbe {
                status: "ok".into(),
                started_unix,
            })
        };
        assert_eq!(restart_outcome(10, probe(10)), RestartOutcome::Unchanged);
        assert_eq!(restart_outcome(10, probe(9)), RestartOutcome::Unchanged);
        assert_eq!(restart_outcome(10, None), RestartOutcome::Unavailable);
        assert_eq!(restart_outcome(10, probe(0)), RestartOutcome::UnknownStart);
        assert_eq!(restart_outcome(0, probe(11)), RestartOutcome::UnknownStart);
        assert_eq!(restart_outcome(10, probe(11)), RestartOutcome::Confirmed);
    }

    #[test]
    fn connections_keep_siblings_and_providers_outside_the_catalog() {
        let rows: Vec<Connection> = serde_json::from_value(serde_json::json!([
            {"id":"a", "provider":"example", "name":"Primary", "is_active":true,
             "servable":true, "has_credential":true},
            {"id":"b", "provider":"example", "name":"Backup", "is_active":false},
            {"id":"c", "provider":"unlisted", "name":null, "is_active":true}
        ]))
        .unwrap();
        let count = |q: &str, problems| {
            rows.iter()
                .filter(|row| matches_connection(row, q, problems))
                .count()
        };
        assert_eq!(count("", false), 3);
        assert_eq!(count("example", false), 2);
        assert_eq!(count("backup", false), 1);
        assert_eq!(count("example", true), 1);
        assert_eq!(count("unlisted", true), 1);
        assert_eq!(count("primary", true), 0);
    }

    fn provider(id: &str, name: &str) -> ProviderInfo {
        ProviderInfo {
            id: id.to_string(),
            name: name.to_string(),
            auth_type: "apikey".to_string(),
            format: "openai".to_string(),
            needs_key: true,
            base_url: "https://example.invalid/v1".to_string(),
        }
    }

    #[test]
    fn an_empty_query_matches_every_provider() {
        let gemini = provider("gemini", "Gemini");
        assert!(matches_query(&gemini, ""));
        assert!(matches_query(&gemini, "   "));
    }

    #[test]
    fn the_query_matches_the_id_and_the_name() {
        let gemini = provider("gemini", "Google Gemini");
        assert!(matches_query(&gemini, "gemini"));
        assert!(matches_query(&gemini, "GEMINI"));
        assert!(matches_query(&gemini, "google"));
        assert!(!matches_query(&gemini, "openai"));
    }

    #[test]
    fn quota_windows_require_an_exact_account_and_keep_small_positive_values() {
        let row = |provider: &str, id: &str| {
            serde_json::from_value(serde_json::json!({
                "provider": provider, "connection_id": id, "status": "fresh", "reading": {
                    "short_remaining_pct": 0.4, "weekly_remaining_pct": 0.0,
                }
            }))
            .unwrap()
        };
        let accounts = [row("codex", ""), row("sample", "1"), row("codex", "2")];
        assert!(super::account_for(&accounts, "codex", "").is_none());
        assert!(super::account_for(&accounts, "codex", "1").is_none());
        assert_eq!(
            super::quota_windows(super::account_for(&accounts, "codex", "2")),
            "5 ч: <1 % · Неделя: 0 %"
        );
    }
}
