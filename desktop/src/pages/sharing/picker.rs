//! Stage provider scopes separately from the invite so cancelling never widens a grant.
use super::*;
use crate::model::{QuotaEntry, ShareMeter};
use crate::widgets::{provider_logo, provider_logo_for};
use gpui_kit::ElementId;
use gpui_kit::component::checkbox::Checkbox;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
enum Limit {
    Requests(&'static str),
    Window {
        id: String,
        label: String,
        prefixes: Option<Vec<String>>,
    },
}

impl Limit {
    fn key(&self) -> String {
        match self {
            Self::Requests(period) => period.to_string(),
            Self::Window { id, .. } => format!("window:{id}"),
        }
    }

    fn label(&self) -> SharedString {
        match self {
            Self::Requests("day") => tr!("share.day"),
            Self::Requests(_) => tr!("share.month"),
            Self::Window { label, .. } => label.clone().into(),
        }
    }

    fn permits(&self, model: &ShareModel) -> bool {
        if let Self::Window {
            prefixes: Some(prefixes),
            ..
        } = self
        {
            return model
                .origin
                .as_ref()
                .is_some_and(|origin| prefixes.iter().any(|p| origin.model_id.starts_with(p)));
        }
        true
    }

    fn rule(&self, provider: &str, amount: u64) -> Value {
        match self {
            Self::Requests(period) => {
                json!({"provider_id":provider,"source":"custom","unit":"requests","period":period,"total":amount,"percent":100})
            }
            Self::Window { id, .. } => {
                json!({"provider_id":provider,"source":"sampled","unit":"percent","quota_id":id,"percent":amount})
            }
        }
    }
}

#[derive(Clone)]
struct Picked {
    title: String,
    ids: BTreeSet<String>,
    budget: Option<(Limit, u64)>,
}

#[derive(Default, Clone)]
pub(super) struct Selection(BTreeMap<String, Picked>);

impl Selection {
    pub(super) fn title(&self) -> SharedString {
        if self.0.is_empty() {
            return tr!("share.all");
        }
        let models: usize = self.0.values().map(|group| group.ids.len()).sum();
        tr!("share.count", providers = self.0.len(), models = models)
    }

    pub(super) fn summaries(&self) -> Vec<String> {
        self.0
            .values()
            .map(|group| {
                let cap = match &group.budget {
                    Some((kind, amount)) => format!(
                        "{} {}",
                        kind.label(),
                        if matches!(kind, Limit::Window { .. }) {
                            format!("{amount}%")
                        } else {
                            format!("{amount} {}", t!("share.requests"))
                        }
                    ),
                    None => t!("share.unlimited").to_string(),
                };
                format!(
                    "{} · {} · {cap}",
                    group.title,
                    t!("share.model_count", n = group.ids.len())
                )
            })
            .collect()
    }

    pub(super) fn policy(&self) -> Option<Value> {
        if self.0.is_empty() {
            return None;
        }
        let ids: Vec<_> = self.0.values().flat_map(|group| group.ids.iter()).collect();
        let budgets: Vec<_> = self
            .0
            .iter()
            .filter_map(|(id, group)| {
                group
                    .budget
                    .as_ref()
                    .map(|(kind, value)| kind.rule(id, *value))
            })
            .collect();
        Some(json!({"models":ids,"budgets":budgets}))
    }
}

struct ProviderDraft {
    id: String,
    title: String,
    models: Vec<ShareModel>,
    picked: BTreeSet<String>,
    limit: Option<Limit>,
    percent: Entity<InputState>,
    requests: Entity<InputState>,
}

impl ProviderDraft {
    fn allowed(&self, model: &ShareModel) -> bool {
        self.limit.as_ref().is_none_or(|limit| limit.permits(model))
    }

    fn windows(&self, cx: &App) -> Vec<(Limit, SharedString)> {
        let store = Store::global(cx).read(cx);
        let rows = store.quotas.get(&self.id).and_then(|s| s.value.as_ref());
        rows.into_iter()
            .flatten()
            .filter_map(|row| {
                let id = row.quota_id.as_ref()?;
                if row.error.is_some() {
                    return None;
                }
                let limit = row
                    .limit
                    .filter(|limit| limit.is_finite() && *limit > 0.0)?;
                let used = row.used.filter(|used| (0.0..=limit).contains(used))?;
                let resettable =
                    row.reset_at.is_some() || (used == 0.0 && row.window_seconds.is_some());
                // Only an explicit non-renewing wallet may skip a reset time.
                if !resettable && !row.is_lifetime_total() {
                    return None;
                }
                let window = Limit::Window {
                    id: id.clone(),
                    label: row.label.clone(),
                    prefixes: row.model_prefixes.clone(),
                };
                if !self.models.iter().any(|model| window.permits(model)) {
                    return None;
                }
                let label = window_label(row);
                Some((window, label))
            })
            .collect()
    }
}

fn window_label(row: &QuotaEntry) -> SharedString {
    match row.remaining_fraction() {
        Some(fraction) => tr!(
            "share.window_remaining",
            label = &row.label,
            left = format!("{:.1}", fraction * 100.)
        ),
        None => row.label.clone().into(),
    }
}

struct Picker {
    providers: Vec<ProviderDraft>,
    current: usize,
    error: Option<SharedString>,
    _store: Subscription,
}

impl Picker {
    fn new(
        models: Vec<ShareModel>,
        selection: &Selection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = Store::global(cx);
        let mut groups: BTreeMap<String, Vec<ShareModel>> = BTreeMap::new();
        for model in models {
            if let Some(id) = model.owned_by.clone() {
                groups.entry(id).or_default().push(model);
            }
        }
        let mut providers = Vec::new();
        for (id, models) in groups {
            let saved = selection.0.get(&id);
            let title = models
                .first()
                .and_then(|m| m.origin.as_ref())
                .map_or_else(|| id.clone(), |o| o.provider_display_name.clone());
            let picked = models
                .iter()
                .filter(|m| saved.is_some_and(|s| s.ids.contains(&m.id)))
                .map(|m| m.id.clone())
                .collect();
            let budget = saved.and_then(|s| s.budget.clone());
            // Half of the full official window is the initial, editable share.
            let percent = match budget {
                Some((Limit::Window { .. }, n)) => n.to_string(),
                _ => "50".into(),
            };
            let requests = match budget {
                Some((Limit::Requests(_), n)) => n.to_string(),
                _ => String::new(),
            };
            providers.push(ProviderDraft {
                id,
                title,
                models,
                picked,
                limit: budget.map(|(kind, _)| kind),
                percent: cx.new(|cx| InputState::new(window, cx).default_value(percent)),
                requests: cx.new(|cx| {
                    InputState::new(window, cx)
                        .default_value(requests)
                        .placeholder(t!("share.request_hint"))
                }),
            });
        }
        providers.sort_by_cached_key(|p| p.title.to_lowercase());
        let current = providers
            .iter()
            .position(|p| !p.picked.is_empty())
            .unwrap_or_default();
        let mut picker = Self {
            providers,
            current,
            error: None,
            _store: cx.observe(&store, |_, _, cx| cx.notify()),
        };
        picker.select(current, cx);
        picker
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.current = index;
        self.error = None;
        if let Some(group) = self.providers.get(index) {
            Store::global(cx).update(cx, |store, cx| store.refresh_quota(&group.id, cx));
        }
        cx.notify();
    }

    fn apply(&mut self, cx: &mut Context<Self>) -> Option<Selection> {
        let mut result = Selection::default();
        for (index, p) in self
            .providers
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.picked.is_empty())
        {
            let budget = if let Some(kind) = &p.limit {
                let percentage = matches!(kind, Limit::Window { .. });
                let input = if percentage { &p.percent } else { &p.requests };
                let value = input
                    .read(cx)
                    .value()
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0 && (!percentage || *n <= 100));
                let Some(value) = value else {
                    self.current = index;
                    self.error = Some(tr!("share.bad_value"));
                    cx.notify();
                    return None;
                };
                Some((kind.clone(), value))
            } else {
                None
            };
            result.0.insert(
                p.id.clone(),
                Picked {
                    title: p.title.clone(),
                    ids: p.picked.clone(),
                    budget,
                },
            );
        }
        if result.0.is_empty() {
            self.error = Some(tr!("share.choose_model"));
            cx.notify();
            return None;
        }
        Some(result)
    }

    fn limit_control(&self, p: &ProviderDraft, cx: &mut Context<Self>) -> impl IntoElement {
        let mut modes = p.windows(cx);
        modes.extend([
            (Limit::Requests("day"), tr!("share.day")),
            (Limit::Requests("month"), tr!("share.month")),
        ]);
        let sampled = modes
            .iter()
            .any(|(kind, _)| matches!(kind, Limit::Window { .. }));
        let current = p.limit.as_ref().map(Limit::key);
        let mut rows: Vec<_> = modes
            .iter()
            .map(|(mode, label)| (mode.key(), label.clone()))
            .collect();
        if let Some(limit) = &p.limit
            && !rows.iter().any(|(id, _)| Some(id) == current.as_ref())
        {
            rows.push((limit.key(), limit.label()));
        }
        let picker = cx.entity().downgrade();
        let index = self.current;
        let menu = choice_button(
            "share-provider-budget",
            current,
            Some(tr!("share.unlimited")),
            rows,
            move |choice, cx| {
                picker
                    .update(cx, |view, cx| {
                        let item = &mut view.providers[index];
                        if let Some(key) = choice {
                            let Some((limit, _)) = modes.iter().find(|(mode, _)| mode.key() == key)
                            else {
                                return;
                            };
                            item.limit = Some(limit.clone());
                            item.picked.retain(|id| {
                                item.models.iter().any(|m| &m.id == id && limit.permits(m))
                            });
                        } else {
                            item.limit = None;
                        }
                        view.error = None;
                        cx.notify();
                    })
                    .ok();
            },
        );
        let quota = Store::global(cx).read(cx).quotas.get(&p.id);
        let waiting = quota.is_some_and(|q| q.loading);
        let hint = if matches!(p.limit, Some(Limit::Window { .. })) {
            tr!("share.estimate")
        } else if p.limit.is_some() {
            tr!("share.reset")
        } else if waiting {
            tr!("share.checking")
        } else if sampled {
            tr!("share.window_hint")
        } else {
            tr!("share.no_window")
        };
        let colors = cx.theme().colors;
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(div().text_sm().font_semibold().child(t!("share.budget")))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(menu)
                            .when_some(p.limit.as_ref(), |row, kind| {
                                let percent = matches!(kind, Limit::Window { .. });
                                row.child(
                                    div().w_16().child(
                                        Input::new(if percent { &p.percent } else { &p.requests })
                                            .small(),
                                    ),
                                )
                                .child(div().text_sm().child(if percent {
                                    SharedString::from("%")
                                } else {
                                    tr!("share.requests")
                                }))
                            })
                            .child(
                                Button::new("reload-windows")
                                    .small()
                                    .ghost()
                                    .icon(IconName::RefreshCw)
                                    .disabled(waiting)
                                    .tooltip(t!("share.refresh"))
                                    .on_click(
                                        cx.listener(move |view, _, _, cx| view.select(index, cx)),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(hint),
            )
    }
}

impl Render for Picker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let Some(provider) = self.providers.get(self.current) else {
            return div().child(t!("share.choose_model")).into_any_element();
        };
        // Use the live snapshot so a late provider refresh also updates logos.
        // Published model owners use the instance ID behind the official row.
        let store = Store::global(cx);
        let catalog = store.read(cx).providers.value.as_ref();
        let left = v_flex()
            .w(px(216.))
            .flex_none()
            .gap_1()
            .pr_3()
            .border_r_1()
            .border_color(colors.border)
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .child(t!("console.page.providers")),
            )
            .child(
                v_flex()
                    .id("share-providers")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(self.providers.iter().enumerate().map(|(index, p)| {
                        let logo = if p
                            .models
                            .iter()
                            .any(|m| m.origin.as_ref().is_some_and(|o| o.route_kind.is_some()))
                        {
                            provider_logo("mixin", false, cx)
                        } else if let Some(row) = catalog.and_then(|list| {
                            list.providers.iter().find(|row| {
                                row.id == p.id || row.instance_id.as_deref() == Some(p.id.as_str())
                            })
                        }) {
                            provider_logo_for(row, false, cx)
                        } else {
                            provider_logo("custom", false, cx)
                        };
                        h_flex()
                            .id(SharedString::from(format!("share-{}", p.id)))
                            .h_11()
                            .flex_none()
                            .gap_2()
                            .px_2()
                            .cursor_pointer()
                            .rounded(cx.theme().radius)
                            .when(index == self.current, |row| row.bg(colors.list_active))
                            .when(index != self.current, |row| {
                                row.hover(|s| s.bg(colors.list_hover))
                            })
                            .child(logo)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .child(p.title.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if p.picked.is_empty() {
                                        colors.muted_foreground
                                    } else {
                                        colors.primary
                                    })
                                    .child(format!("{}/{}", p.picked.len(), p.models.len())),
                            )
                            .on_click(cx.listener(move |view, _, _, cx| view.select(index, cx)))
                    })),
            );
        let all = provider
            .models
            .iter()
            .filter(|m| provider.allowed(m))
            .all(|m| provider.picked.contains(&m.id));
        let index = self.current;
        let models = v_flex()
            .id(SharedString::from(format!("share-list-{}", provider.id)))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .children(provider.models.iter().map(|model| {
                let id = model.id.clone();
                let allowed = provider.allowed(model);
                let title = model.display_name.clone().unwrap_or_else(|| id.clone());
                let picker = cx.entity().downgrade();
                div().py_1p5().child(
                    Checkbox::new(ElementId::Name(format!("share-pick-{id}").into()))
                        .label(SharedString::from(title))
                        .disabled(!allowed)
                        .checked(provider.picked.contains(&id))
                        .on_change(move |checked, _, cx| {
                            picker
                                .update(cx, |view, cx| {
                                    if *checked {
                                        view.providers[index].picked.insert(id.clone());
                                    } else {
                                        view.providers[index].picked.remove(&id);
                                    }
                                    view.error = None;
                                    cx.notify();
                                })
                                .ok();
                        }),
                )
            }));
        let right = v_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(provider.title.clone()),
                    )
                    .child(
                        Button::new("share-all-current")
                            .ghost()
                            .small()
                            .label(if all {
                                tr!("share.clear")
                            } else {
                                tr!("share.check_all")
                            })
                            .on_click(cx.listener(move |view, _, _, cx| {
                                let p = &mut view.providers[index];
                                p.picked = if all {
                                    BTreeSet::new()
                                } else {
                                    p.models
                                        .iter()
                                        .filter(|m| p.allowed(m))
                                        .map(|m| m.id.clone())
                                        .collect()
                                };
                                view.error = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(models)
            .child(row_divider(cx))
            .child(self.limit_control(provider, cx))
            .when_some(self.error.clone(), |column, error| {
                column.child(div().text_sm().text_color(colors.danger).child(error))
            });
        h_flex()
            .size_full()
            .items_stretch()
            .gap_4()
            .child(left)
            .child(right)
            .into_any_element()
    }
}

pub(super) fn open(
    models: Vec<ShareModel>,
    selection: &Selection,
    window: &mut Window,
    cx: &mut Context<super::SharingPage>,
) {
    let picker = cx.new(|cx| Picker::new(models, selection, window, cx));
    let parent = cx.entity().downgrade();
    window.open_dialog(cx, move |dialog, _, _| {
        let all = parent.clone();
        let save = parent.clone();
        let draft = picker.clone();
        dialog
            .centered()
            .w(px(770.))
            .title(tr!("share.configure"))
            .child(div().h(px(370.)).child(picker.clone()))
            .footer(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        Button::new("share-everything")
                            .ghost()
                            .small()
                            .label(t!("share.follow"))
                            .tooltip(t!("share.limits"))
                            .on_click(move |_, window, cx| {
                                all.update(cx, |panel, cx| {
                                    panel.selection = Selection::default();
                                    cx.notify();
                                })
                                .ok();
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("cancel-scope")
                                    .secondary()
                                    .label(t!("common.cancel"))
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                            .child(
                                Button::new("apply-scope")
                                    .primary()
                                    .label(t!("common.apply"))
                                    .on_click(move |_, window, cx| {
                                        if let Some(selection) =
                                            draft.update(cx, |picker, cx| picker.apply(cx))
                                        {
                                            save.update(cx, |panel, cx| {
                                                panel.selection = selection;
                                                cx.notify();
                                            })
                                            .ok();
                                            window.close_dialog(cx);
                                        }
                                    }),
                            ),
                    ),
            )
    });
}

pub(super) fn meter_row(meter: &ShareMeter, cx: &App) -> impl IntoElement {
    let percent = meter.unit == "percent";
    let amount = if percent {
        format!("{:.4}% / {}%", meter.used, meter.limit)
    } else {
        format!(
            "{} / {} {}",
            meter.used,
            meter.limit,
            if meter.unit == "tokens" {
                "Token".to_string()
            } else {
                t!("share.requests").to_string()
            }
        )
    };
    let mut text = vec![
        meter
            .provider_id
            .clone()
            .unwrap_or_else(|| t!("share.all").to_string()),
    ];
    if let Some(label) = &meter.label {
        text.push(label.clone());
    }
    if percent {
        text.push(t!("share.estimated").to_string());
    }
    text.push(amount);
    match meter.sample_status.as_deref() {
        Some("exhausted" | "upstream_exhausted") => text.push(t!("share.exhausted").to_string()),
        Some("idle") => text.push(t!("share.idle").to_string()),
        Some("active") | None => {}
        Some(_) => text.push(t!("share.paused").to_string()),
    }
    let mut detail = String::new();
    if let Some(a) = &meter.last_allocation {
        detail = t!(
            "share.debit",
            delta = format!("{:.4}", a.delta),
            portion = format!("{:.4}", a.points),
            mine = a.requests,
            all = a.total_requests
        )
        .to_string();
        if let (Some(mine), Some(total)) = (a.usd, a.total_usd) {
            detail.push_str(&format!(" · ${mine:.6} / ${total:.6}"));
        }
    }
    v_flex()
        .px_4()
        .pb_2()
        .gap_1()
        .child(div().text_sm().child(text.join(" · ")))
        .when(!detail.is_empty(), |block| {
            block.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(detail),
            )
        })
}
