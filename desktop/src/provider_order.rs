//! Independent display preferences. CLI provider order stays untouched.
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Div, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Stateful, StatefulInteractiveElement as _, Styled as _, Window,
    div, px,
};

use crate::model::{Provider, QuotaEntry};
use crate::store::{Snapshot, Store};
use crate::tr;
use crate::widgets::provider_glyph_for;

use crate::preferences::Preference;

// Keep indices only for custom lists. No provider/model snapshots are copied.
#[derive(Default)]
pub(crate) struct Order {
    pub(crate) ids: Vec<String>,
    indices: Vec<usize>,
}

impl Order {
    fn rebuild(&mut self, providers: &[Provider]) {
        if self.ids.is_empty() || providers.is_empty() {
            self.indices = Vec::new();
            return;
        }
        let mut ranks = std::collections::HashMap::with_capacity(self.ids.len());
        for (rank, id) in self.ids.iter().enumerate() {
            ranks.entry(id.as_str()).or_insert(rank);
        }
        self.indices.clear();
        self.indices.extend(0..providers.len());
        self.indices.sort_by_key(|&index| {
            ranks
                .get(providers[index].id.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
    }

    fn iter<'a>(&'a self, providers: &'a [Provider]) -> impl Iterator<Item = &'a Provider> {
        (0..providers.len()).map(|i| &providers[self.indices.get(i).copied().unwrap_or(i)])
    }
}

impl Store {
    fn provider_slice(&self) -> &[Provider] {
        self.providers
            .value
            .as_ref()
            .map_or(&[], |list| &list.providers)
    }

    pub(crate) fn reindex_orders(&mut self) {
        if let Some(list) = &self.providers.value {
            self.sidebar_order.rebuild(&list.providers);
            self.tray_order.rebuild(&list.providers);
        }
    }
}

fn quota_available(snapshot: &Snapshot<Vec<QuotaEntry>>) -> bool {
    snapshot.loading
        || snapshot.error.is_some()
        || snapshot.value.as_ref().is_some_and(|v| !v.is_empty())
}

pub(crate) fn quota_rows(store: &Store) -> Vec<(&Provider, &Snapshot<Vec<QuotaEntry>>)> {
    store
        .tray_order
        .iter(store.provider_slice())
        .filter(|p| p.enabled && !store.tray_hidden.contains(&p.id))
        .filter_map(|p| {
            let snapshot = store.quotas.get(&p.id)?;
            quota_available(snapshot).then_some((p, snapshot))
        })
        .collect()
}

pub(crate) fn has_hidden(store: &Store) -> bool {
    store
        .provider_slice()
        .iter()
        .any(|p| p.enabled && store.tray_hidden.contains(&p.id))
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum List {
    Sidebar,
    Tray,
    // Dragging visible tabs must leave hidden providers in their own slots.
    TrayTabs,
}

impl List {
    fn order(self, store: &Store) -> &Order {
        match self {
            Self::Sidebar => &store.sidebar_order,
            Self::Tray | Self::TrayTabs => &store.tray_order,
        }
    }

    fn includes(self, p: &Provider, store: &Store) -> bool {
        if self == Self::Sidebar {
            return true;
        }
        if !p.enabled {
            return false;
        }
        // Hidden items may have no snapshot on a cold start. Keep them restorable.
        if store.tray_hidden.contains(&p.id) {
            return self == Self::Tray;
        }
        store.quotas.get(&p.id).is_some_and(quota_available)
    }

    pub(crate) fn rows(self, store: &Store) -> impl Iterator<Item = &Provider> {
        self.order(store)
            .iter(store.provider_slice())
            .filter(move |p| self.includes(p, store))
    }

    fn save(self, ids: Vec<String>, store: &mut Store, cx: &mut Context<Store>) {
        let (order, key) = match self {
            Self::Sidebar => (&mut store.sidebar_order, Preference::SidebarOrder),
            Self::Tray | Self::TrayTabs => (&mut store.tray_order, Preference::TrayOrder),
        };
        order.ids = ids;
        if let Some(list) = &store.providers.value {
            order.rebuild(&list.providers);
        }
        store.save_preference(key, cx);
    }

    fn move_to(self, source: &str, target: &str, cx: &mut App) {
        if source == target {
            return;
        }
        Store::global(cx).update(cx, |store, cx| {
            // Re-resolve both IDs after any refresh. Only rotate displayed slots.
            let mut ids = Vec::with_capacity(store.provider_slice().len());
            let mut slots = Vec::new();
            let (mut from, mut to) = (None, None);
            for p in self.order(store).iter(store.provider_slice()) {
                if self.includes(p, store) {
                    if p.id == source {
                        from = Some(slots.len());
                    }
                    if p.id == target {
                        to = Some(slots.len());
                    }
                    slots.push(ids.len());
                }
                ids.push(p.id.clone());
            }
            let (Some(from), Some(to)) = (from, to) else {
                return;
            };
            if from < to {
                for pair in slots[from..=to].windows(2) {
                    ids.swap(pair[0], pair[1]);
                }
            } else {
                for pair in slots[to..=from].windows(2).rev() {
                    ids.swap(pair[0], pair[1]);
                }
            }
            self.save(ids, store, cx);
        });
    }
}

#[derive(Clone)]
struct DragProvider {
    list: List,
    id: String,
}

impl Render for DragProvider {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        div()
            .rounded_md()
            .px_2()
            .py_1()
            .text_xs()
            .max_w(px(220.0))
            .truncate()
            .bg(colors.accent)
            .text_color(colors.foreground)
            .child(
                Store::global(cx)
                    .read(cx)
                    .provider_slice()
                    .iter()
                    .find(|p| p.id == self.id)
                    .map(|p| p.display_name.clone())
                    .unwrap_or_default(),
            )
    }
}

pub(crate) fn draggable(row: Stateful<Div>, provider: &Provider, list: List) -> Stateful<Div> {
    let target = provider.id.clone();
    let drag = DragProvider {
        list,
        id: target.clone(),
    };
    row.on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone()))
        .drag_over::<DragProvider>(|style, _, _, cx| style.bg(cx.theme().colors.accent))
        .on_drop(move |drag: &DragProvider, _, cx| {
            if drag.list == list {
                list.move_to(&drag.id, &target, cx)
            }
        })
}

fn visibility(provider: &Provider, hidden: bool) -> impl IntoElement {
    let id = provider.id.clone();
    let (icon, label) = if hidden {
        (IconName::EyeOff, tr!("panel.show_provider"))
    } else {
        (IconName::Eye, tr!("panel.hide_provider"))
    };
    Button::new(ElementId::Name(format!("tray-visibility-{id}").into()))
        .ghost()
        .small()
        .icon(icon)
        .accessibility_label(format!("{label} {}", provider.display_name))
        .tooltip(label)
        .on_click(move |_, _, cx| {
            Store::global(cx).update(cx, |store, cx| {
                if !store
                    .provider_slice()
                    .iter()
                    .any(|p| p.enabled && p.id == id)
                {
                    return;
                }
                if store.tray_hidden.remove(&id) {
                    // Explicitly refresh even if an older snapshot is still cached.
                    store.refresh_quota(&id, cx);
                } else {
                    store.tray_hidden.insert(id.clone());
                }
                store.save_visibility(&id, cx);
            });
        })
}

pub(crate) fn retry_save(key: Preference, id: &'static str) -> impl IntoElement {
    Button::new(id)
        .ghost()
        .xsmall()
        .label(tr!("panel.retry_save"))
        .on_click(move |_, _, cx| {
            Store::global(cx).update(cx, |store, cx| store.save_preference(key, cx));
        })
}

pub(crate) fn editor(list: List, done: Button, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors;
    let store = Store::global(cx).read(cx);
    let defaults = list.order(store).ids.is_empty();
    let rows: Vec<_> = list.rows(store).collect();
    let hint = if list == List::Tray {
        tr!("panel.visibility_hint")
    } else {
        tr!("panel.order_hint")
    };
    let actions = h_flex()
        .gap_1()
        .child(
            div()
                .flex_1()
                .text_xs()
                .text_color(colors.muted_foreground)
                .child(hint),
        )
        .child(
            Button::new("order-reset")
                .ghost()
                .xsmall()
                .disabled(defaults)
                .label(tr!("panel.reset_order_only"))
                .on_click(move |_, _, cx| {
                    Store::global(cx).update(cx, |store, cx| list.save(Vec::new(), store, cx));
                }),
        )
        .child(done);
    v_flex()
        .gap_1()
        .child(actions)
        .children(rows.iter().enumerate().map(|(index, provider)| {
            let hidden = list == List::Tray && store.tray_hidden.contains(&provider.id);
            let step = |key: &'static str, icon, label: gpui_kit::SharedString, offset: isize| {
                let id = provider.id.clone();
                let target = index
                    .checked_add_signed(offset)
                    .and_then(|i| rows.get(i))
                    .map(|p| p.id.clone());
                Button::new(ElementId::Name(format!("order-{key}-{id}").into()))
                    .ghost()
                    .small()
                    .icon(icon)
                    .disabled(target.is_none())
                    .tooltip(label.clone())
                    .accessibility_label(label)
                    .on_click(move |_, _, cx| {
                        if let Some(target) = &target {
                            list.move_to(&id, target, cx);
                        }
                    })
            };
            let row = h_flex()
                .id(ElementId::Name(format!("order-row-{}", provider.id).into()))
                .rounded_md()
                .gap_2()
                .px_1()
                .h(px(34.0))
                .flex_none()
                .cursor_grab()
                .hover(|style| style.bg(colors.accent.opacity(0.5)))
                .child(
                    Icon::new(IconName::GripVertical)
                        .small()
                        .text_color(colors.muted_foreground),
                )
                .child(provider_glyph_for(provider, 16.0, colors.foreground, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .child(provider.display_name.clone()),
                )
                .children(hidden.then(|| {
                    div()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(tr!("panel.hidden"))
                }))
                .children((list == List::Tray).then(|| visibility(provider, hidden)))
                .child(step("up", IconName::ChevronUp, tr!("panel.order_up"), -1))
                .child(step(
                    "down",
                    IconName::ChevronDown,
                    tr!("panel.order_down"),
                    1,
                ));
            draggable(row, provider, list)
        }))
}
