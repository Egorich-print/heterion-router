//! Снимки плана Auto и замеров площадок — независимые источники.

use std::collections::HashSet;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Render, SharedString, Timer, Window, div, px, rems};

use crate::api::{self, ApiError, CatalogResponse, PlanCandidate, QuotaResponse, RoutingPlan};
use crate::theme;
use crate::widgets::{self, Tone};

use super::overview::{
    Navigate, click, percentage, report_auth, safe_error, stored_utc, unix_now, unix_utc,
};

const LADDER_PAGE: usize = 25;
const INTERVALS: [u64; 3] = [2, 5, 15];

#[derive(Default)]
struct Reading<T> {
    data: Option<T>,
    at: Option<u64>,
    error: Option<String>,
    loading: bool,
}

impl<T> Reading<T> {
    fn apply<V: 'static>(&mut self, result: Result<T, ApiError>, cx: &mut Context<V>) {
        self.loading = false;
        match result {
            Ok(value) => {
                self.data = Some(value);
                self.at = u64::try_from(unix_now()).ok();
                self.error = None;
            }
            Err(error) => {
                self.error = Some(safe_error(&error));
                report_auth(cx, &error);
            }
        }
        cx.notify();
    }

    fn status(&self) -> String {
        let stamp = self
            .at
            .map(|at| format!(" · Получено {}", unix_utc(Some(at))))
            .unwrap_or_default();
        if self.loading {
            format!("Получаем снимок…{stamp}")
        } else if let Some(error) = &self.error {
            format!("Снимок недоступен: {error}{stamp}")
        } else if self.at.is_some() {
            format!("Получено {}", unix_utc(self.at))
        } else {
            "Нет снимка".into()
        }
    }
}

pub struct AutoView {
    plan: [Reading<RoutingPlan>; 2],
    quota: Reading<QuotaResponse>,
    catalog: Reading<CatalogResponse>,
    interval_secs: u64,
    tools: bool,
    show_all: bool,
    expanded: HashSet<String>,
    poller: Option<gpui::Task<()>>,
    navigate_models: Option<Navigate>,
}

impl AutoView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            plan: Default::default(),
            quota: Reading::default(),
            catalog: Reading::default(),
            interval_secs: 5,
            tools: true,
            show_all: false,
            expanded: HashSet::new(),
            navigate_models: None,
            poller: None,
        };
        view.refresh(cx);
        view.start_poller(cx);
        view
    }

    fn start_poller(&mut self, cx: &mut Context<Self>) {
        let interval = Duration::from_secs(self.interval_secs);
        self.poller = Some(cx.spawn(async move |this, cx| {
            loop {
                Timer::after(interval).await;
                if this.update(cx, |view, cx| view.refresh(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    pub fn set_navigation(&mut self, models: Navigate) {
        self.navigate_models = Some(models);
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_plan(cx);
        self.refresh_quota(cx);
        self.refresh_catalog(cx);
    }

    fn refresh_plan(&mut self, cx: &mut Context<Self>) {
        let index = usize::from(self.tools);
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.plan[index].loading {
            return;
        }
        self.plan[index].loading = true;
        let path = if self.tools {
            "/api/routing/plan?model=auto&tools=1"
        } else {
            "/api/routing/plan?model=auto"
        };
        api::spawn_request(
            cx,
            move || {
                let plan = client.get_json::<RoutingPlan>(path)?;
                // HTTP 200 can contain only an error; default fields must not turn it into an empty plan.
                if !matches!(plan.model.as_str(), "auto" | "heterion-router/auto")
                    || plan.tools != (index == 1)
                    || plan.images
                {
                    return Err(ApiError::transport("invalid plan"));
                }
                Ok(plan)
            },
            move |result, view: &mut Self, cx| view.plan[index].apply(result, cx),
        );
        cx.notify();
    }

    fn refresh_quota(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.quota.loading {
            return;
        }
        self.quota.loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<QuotaResponse>("/api/providers/quota"),
            |result, view: &mut Self, cx| view.quota.apply(result, cx),
        );
        cx.notify();
    }

    fn refresh_catalog(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.catalog.loading {
            return;
        }
        self.catalog.loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<CatalogResponse>("/api/providers/catalog"),
            |result, view: &mut Self, cx| view.catalog.apply(result, cx),
        );
        cx.notify();
    }
}

fn next_candidate(rows: &[PlanCandidate]) -> Option<usize> {
    rows.iter()
        .position(|row| row.excluded.is_empty() && row.effective > 0.0)
}

// Group consecutive skips only. A later run of the same reason stays at its place.
fn runs(rows: &[PlanCandidate]) -> impl Iterator<Item = (usize, &[PlanCandidate])> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at;
        let reason = &rows.get(start)?.excluded;
        at += 1;
        while !reason.is_empty() && rows.get(at).is_some_and(|row| &row.excluded == reason) {
            at += 1;
        }
        Some((start, &rows[start..at]))
    })
}

fn reason(code: &str) -> &'static str {
    match code {
        "no_backend" => "Нет бэкенда",
        "no_vision" => "Без поддержки изображений",
        "no_tools" => "Без поддержки инструментов",
        "pseudo_tools" => "Нет нативных инструментов",
        "context" => "Не помещается контекст",
        "cooldown" => "На паузе",
        "breaker" => "Бэкенд временно отключён",
        "zero_score" => "Нулевой приоритет",
        "task_demand_unavailable" => "Нет требований для класса задачи",
        "outside_auto_cost_scope" => "За пределами разрешённой стоимости",
        "no_free_evidence" => "Бесплатность не подтверждена",
        "free_evidence_expired" => "Подтверждение бесплатности устарело",
        "free_model_not_covered" => "Бесплатный доступ не охватывает модель",
        "mixed_credential_pool" => "Смешанный пул учётных данных",
        "no_reasoning" => "Нет поддержки рассуждений",
        "unknown_cost_class" => "Стоимость неизвестна",
        "stale_intelligence" => "Оценка модели устарела",
        "unknown_intelligence" => "Нет оценки модели",
        "below_intelligence_minimum" => "Оценка ниже минимума задачи",
        _ => "Причина не распознана",
    }
}

fn filter_button(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    selected: bool,
    action: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(theme::element_id(key))
        .focusable()
        .tab_stop(true)
        .focus(|s| s.shadow(theme::focus_ring()))
        .cursor(gpui::CursorStyle::PointingHand)
        .px_2()
        .py_1()
        .min_h(rems(2.0))
        .text_size(rems(0.875))
        .border_b_2()
        .border_color(if selected {
            theme::paper()
        } else {
            theme::bg()
        })
        .hover(|s| s.bg(theme::raised()))
        .child(label.into())
        .on_click(move |_, window, cx| action(window, cx))
}

fn row(rank: usize, candidate: &PlanCandidate, next: bool) -> impl IntoElement {
    let mark = if next {
        "└─"
    } else if candidate.excluded.is_empty() {
        ""
    } else {
        "╵"
    };
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x_3()
        .px_2()
        .py_1()
        .min_h(rems(2.0))
        .border_b_1()
        .border_color(theme::rule())
        .when(next, |row| row.bg(theme::selected()))
        .child(widgets::mono(format!("{} {mark}", rank + 1)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(format!("{}/{}", candidate.provider, candidate.model)),
        )
        .child(widgets::number(candidate.effective.to_string()))
        .when(next, |row| row.child(widgets::muted("Следующий в снимке")))
        .when(!candidate.excluded.is_empty(), |row| {
            row.child(widgets::muted(format!(
                "{} ({})",
                reason(&candidate.excluded),
                candidate.excluded
            )))
        })
}

impl Render for AutoView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let plan = &self.plan[usize::from(self.tools)];
        let candidates = plan
            .data
            .as_ref()
            .map_or(&[][..], |p| p.candidates.as_slice());
        let next = next_candidate(candidates);
        let head = match (plan.data.is_some(), plan.error.is_some(), next) {
            (true, false, Some(i)) => format!("{}/{}", candidates[i].provider, candidates[i].model),
            (true, false, None) if candidates.iter().all(|row| !row.excluded.is_empty()) => {
                "Нет подходящих кандидатов".into()
            }
            _ => "Выбор пока неизвестен".into(),
        };
        let mut controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(widgets::muted("Интервал"));
        for seconds in INTERVALS {
            controls = controls.child(filter_button(
                format!("auto-interval-{seconds}"),
                format!("{seconds} с"),
                self.interval_secs == seconds,
                click(cx, move |view, _, cx| {
                    view.interval_secs = seconds;
                    view.start_poller(cx);
                    cx.notify();
                }),
            ));
        }
        for (tools, label) in [(false, "Без инструментов"), (true, "С инструментами")]
        {
            controls = controls.child(filter_button(
                format!("auto-tools-{tools}"),
                label,
                self.tools == tools,
                click(cx, move |view, _, cx| {
                    view.tools = tools;
                    view.refresh_plan(cx);
                    cx.notify();
                }),
            ));
        }
        controls = controls.child(widgets::button(
            "auto-refresh",
            "Обновить снимки",
            click(cx, |view, _, cx| view.refresh(cx)),
        ));
        let mut ladder = div().flex().flex_col().gap_1();
        let limit = if self.show_all {
            candidates.len()
        } else {
            candidates.len().min(LADDER_PAGE)
        };
        for (start, group) in runs(candidates).take_while(|(start, _)| *start < limit) {
            if group.len() == 1 {
                ladder = ladder.child(row(
                    start,
                    &group[0],
                    plan.error.is_none() && next == Some(start),
                ));
                continue;
            }
            let first = &group[0];
            let key = format!(
                "{}:{}:{}:{}",
                self.tools, first.excluded, first.provider, first.model
            );
            let open = self.expanded.contains(&key);
            let toggle = key.clone();
            ladder = ladder.child(filter_button(
                format!("auto-group:{key}"),
                format!(
                    "{} · №{}–{} · {} ({})",
                    if open {
                        "Свернуть"
                    } else {
                        "Раскрыть"
                    },
                    start + 1,
                    start + group.len(),
                    reason(&first.excluded),
                    first.excluded
                ),
                open,
                click(cx, move |view, _, cx| {
                    if !view.expanded.remove(&toggle) {
                        view.expanded.insert(toggle.clone());
                    }
                    cx.notify();
                }),
            ));
            if open {
                ladder = ladder.children(
                    group
                        .iter()
                        .enumerate()
                        .map(|(index, candidate)| row(start + index, candidate, false)),
                );
            }
        }
        if candidates.is_empty() && plan.data.is_some() {
            ladder = ladder.child(widgets::empty_state("В снимке нет кандидатов"));
        }
        if candidates.len() > LADDER_PAGE {
            ladder = ladder.child(widgets::button(
                "auto-show-all",
                if self.show_all {
                    "Свернуть список"
                } else {
                    "Показать все"
                },
                click(cx, |view, _, cx| {
                    view.show_all = !view.show_all;
                    cx.notify();
                }),
            ));
        }
        let mut quota = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(widgets::section_title("Квоты площадок"))
            .child(widgets::muted(self.quota.status()));
        if self.quota.error.is_some() {
            quota = quota.child(widgets::button(
                "auto-retry-quota",
                "Повторить чтение квот",
                click(cx, |view, _, cx| view.refresh_quota(cx)),
            ));
        }
        if let Some(data) = &self.quota.data {
            // Only genuinely unscoped readings belong in this provider summary.
            let rows: Vec<AnyElement> = data
                .providers
                .iter()
                .filter(|row| row.connection_id.is_empty())
                .map(|row| {
                    let (label, tone) = match row.state.as_str() {
                        "available" => ("Доступно", Tone::Neutral),
                        "exhausted" => ("Исчерпано", Tone::Warn),
                        "credits_required" => ("Нужен баланс", Tone::Warn),
                        "needs_key" => ("Нужен ключ", Tone::Warn),
                        _ => ("Нет данных", Tone::Neutral),
                    };
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .border_b_1()
                        .border_color(theme::rule())
                        .py_1()
                        .child(widgets::mono(row.provider.clone()))
                        .child(widgets::compact_badge(
                            if row.stale {
                                format!("{label} · Устарело")
                            } else {
                                label.into()
                            },
                            tone,
                        ))
                        .child(widgets::number(percentage(row.remaining_percentage)))
                        .child(widgets::muted(if row.window.is_empty() {
                            "Окно неизвестно".into()
                        } else {
                            row.window.clone()
                        }))
                        .child(widgets::muted(format!(
                            "Измерено {}",
                            stored_utc(row.measured_at.as_deref())
                        )))
                        .into_any_element()
                })
                .collect();
            quota = if rows.is_empty() {
                quota.child(widgets::empty_state(
                    "Нет общих замеров без привязки к аккаунту",
                ))
            } else {
                quota.children(rows)
            };
        }
        if let Some(navigate) = &self.navigate_models {
            let navigate = navigate.clone();
            quota = quota.child(widgets::button(
                "auto-open-models",
                "Модели и лимиты · замеры по аккаунтам",
                move |_, cx| navigate(cx),
            ));
        }
        let mut root = div()
            .flex()
            .flex_col()
            .gap_3()
            .px(px(theme::CONTENT_PADDING_X))
            .py(px(theme::CONTENT_PADDING_Y))
            .child(widgets::page_header(
                "Автомаршрутизация",
                "heterion-router/auto",
            ))
            .child(widgets::muted(
                "Следующий кандидат · прогноз по снимку, не результат запроса",
            ))
            .child(
                div()
                    .text_size(rems(2.0))
                    .line_height(rems(38.0 / 16.0))
                    .child(head),
            )
            .child(widgets::muted(format!(
                "{} · Без изображений · {}",
                if self.tools {
                    "С инструментами"
                } else {
                    "Без инструментов"
                },
                plan.status()
            )))
            .child(controls);
        if plan.error.is_some() {
            root = root.child(widgets::button(
                "auto-retry-plan",
                "Повторить чтение плана",
                click(cx, |view, _, cx| view.refresh_plan(cx)),
            ));
        }
        root = root
            .child(widgets::section_title(format!(
                "Порядок маршрутизации · {}",
                candidates.len()
            )))
            .child(widgets::muted(
                "Номер · Модель · Точный эффективный приоритет · Причина пропуска",
            ))
            .child(ladder)
            .child(quota);
        let catalog_status = self
            .catalog
            .data
            .as_ref()
            .map(|data| {
                format!(
                    " · {} моделей",
                    data.providers.iter().map(|p| p.count).sum::<usize>()
                )
            })
            .unwrap_or_default();
        root = root.child(widgets::muted(format!(
            "Каталоги: {}{catalog_status}",
            self.catalog.status()
        )));
        if self.catalog.error.is_some() {
            root = root.child(widgets::button(
                "auto-retry-catalog",
                "Повторить чтение каталогов",
                click(cx, |view, _, cx| view.refresh_catalog(cx)),
            ));
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_twelve_rows_without_reordering_the_plan_or_rounding_priority() {
        let candidate = |excluded: &str, effective| PlanCandidate {
            provider: "sample".into(),
            model: "model".into(),
            base_priority: 1.0,
            quality_score: 1.0,
            availability: 1.0,
            soft_cooldown: 1.0,
            effective,
            excluded: excluded.into(),
        };
        let mut rows = vec![candidate("cooldown", 0.0); 12];
        assert_eq!(next_candidate(&rows), None);
        rows.extend([
            candidate("", 50.000_1),
            candidate("cooldown", 0.0),
            candidate("", 51.0),
        ]);
        assert_eq!(next_candidate(&rows), Some(12));
        assert_eq!(rows[12].effective.to_string(), "50.0001");
        assert_eq!(
            runs(&rows)
                .map(|(i, rows)| (i, rows.len()))
                .collect::<Vec<_>>(),
            [(0, 12), (12, 1), (13, 1), (14, 1)]
        );
    }
}
