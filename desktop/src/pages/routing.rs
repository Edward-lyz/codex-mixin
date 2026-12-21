//! Routing page: failover, fusion and schedule routes. The editor works on
//! the saved route JSON so fields it does not show are preserved; the CLI
//! validates and stores the result.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, Timelike as _};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IndexPath, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, AppContext as _, Bounds, BoxShadow,
    Context, ElementId, Entity, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Path, PathBuilder, Pixels, Point, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, WeakEntity, Window, canvas, div, fill, point,
    prelude::FluentBuilder as _, px, relative, size,
};
use rust_i18n::t;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{is_busy, placeholder, run_change, run_change_then};
use crate::store::{Change, Store, query};
use crate::theme;
use crate::tr;
use crate::widgets::{Segmented, help_tip, pill, row_divider, section, setting_row, status_dot};

/// Virtual models created by fusion and schedule routes; they cannot be the
/// target of another route.
const VIRTUAL_PREFIX: &str = "auto/";
const MAX_FALLBACKS: usize = 4;
const MAX_TIME_SLOTS: usize = 24;
const TIMEOUTS_SECONDS: [u64; 5] = [30, 60, 120, 300, 600];
const SLOT_STEP_MINUTES: u64 = 30;
const DAY_MINUTES: u64 = 24 * 60;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Failover,
    Fusion,
    Schedule,
}

impl Kind {
    fn parse(value: &str) -> Self {
        match value {
            "fusion" => Kind::Fusion,
            "schedule" => Kind::Schedule,
            _ => Kind::Failover,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Kind::Failover => "failover",
            Kind::Fusion => "fusion",
            Kind::Schedule => "schedule",
        }
    }

    fn title(self) -> SharedString {
        match self {
            Kind::Failover => tr!("routing.kind.failover"),
            Kind::Fusion => tr!("routing.kind.fusion"),
            Kind::Schedule => tr!("routing.kind.schedule"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Kind::Failover => IconName::Shield,
            Kind::Fusion => IconName::Layers,
            Kind::Schedule => IconName::Clock,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RouteList {
    routes: Vec<Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RouteModels {
    models: Vec<RouteModel>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct RouteModel {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
}

impl SearchableListItem for RouteModel {
    type Value = String;

    fn title(&self) -> SharedString {
        self.display_name.as_deref().unwrap_or(&self.id).into()
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }

    fn matches(&self, query: &str) -> bool {
        let query = query.to_lowercase();
        self.id.to_lowercase().contains(&query)
            || self
                .display_name
                .as_ref()
                .is_some_and(|name| name.to_lowercase().contains(&query))
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let name = self.display_name.as_ref().filter(|name| *name != &self.id);
        v_flex()
            .h_8()
            .min_w_0()
            .flex_1()
            .justify_center()
            .when_some(name, |row, name| {
                row.child(div().truncate().child(SharedString::from(name.clone())))
            })
            .child(
                div()
                    .truncate()
                    .font_family(cx.theme().mono_font_family.clone())
                    .when(name.is_some(), |id| {
                        id.text_xs().text_color(cx.theme().colors.muted_foreground)
                    })
                    .child(SharedString::from(self.id.clone())),
            )
    }
}

struct Draft {
    kind: Kind,
    /// Entry model of the saved route being edited.
    replace_model: Option<String>,
    payload: Map<String, Value>,
    dirty: bool,
}

impl Draft {
    fn text(&self, field: &str) -> Option<String> {
        self.payload
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn list(&self, field: &str) -> Vec<String> {
        self.payload
            .get(field)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn set(&mut self, field: &str, value: Value) {
        self.payload.insert(field.to_owned(), value);
        self.dirty = true;
    }

    fn remove(&mut self, field: &str) {
        self.payload.remove(field);
        self.dirty = true;
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FusionPreview {
    #[default]
    Single,
    Cascade,
    Critique,
}

impl FusionPreview {
    fn for_effort(effort: &str) -> Self {
        match effort {
            "standard" => Self::Single,
            "max" => Self::Critique,
            _ => Self::Cascade,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Single => 0,
            Self::Cascade => 1,
            Self::Critique => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Cascade,
            2 => Self::Critique,
            _ => Self::Single,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Cascade => "cascade",
            Self::Critique => "critique",
        }
    }
}

pub struct RoutingPage {
    routes: Option<Vec<Value>>,
    models: Arc<Vec<RouteModel>>,
    error: Option<SharedString>,
    selected: Option<String>,
    draft: Option<Draft>,
    name: Entity<InputState>,
    /// Whether the failover flow previews a failing entry model.
    simulating: bool,
    /// Which adaptive Fusion execution path is animated on the topology map.
    fusion_preview: FusionPreview,
    revision: u64,
    _subscriptions: Vec<Subscription>,
}

fn route_model(route: &Value) -> String {
    route
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn route_kind(route: &Value) -> Kind {
    Kind::parse(
        route
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )
}

fn format_minute(minute: u64) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

impl RoutingPage {
    pub fn has_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.dirty)
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("routing.name_placeholder")));
        let name_subscription = cx.subscribe(&name, |page, state, event, cx| {
            if !matches!(event, InputEvent::Change) {
                return;
            }
            let value = state.read(cx).value().trim().to_owned();
            if let Some(draft) = &mut page.draft {
                draft.set("id", Value::String(value));
                cx.notify();
            }
        });
        let store = Store::global(cx);
        let store_subscription = cx.observe(&store, |page, store: Entity<Store>, cx| {
            let revision = store.read(cx).revision;
            if revision != page.revision {
                page.revision = revision;
                page.reload(cx);
            }
        });
        let mut page = Self {
            routes: None,
            models: Arc::default(),
            error: None,
            selected: None,
            draft: None,
            name,
            simulating: false,
            fusion_preview: FusionPreview::default(),
            revision: store.read(cx).revision,
            _subscriptions: vec![name_subscription, store_subscription],
        };
        page.reload(cx);
        page
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let routes = query::<RouteList>(vec!["route".into(), "list".into(), "--json".into()], cx);
        let models =
            query::<RouteModels>(vec!["route".into(), "models".into(), "--json".into()], cx);
        cx.spawn(async move |page, cx| {
            let routes = routes.await;
            let models = models.await;
            page.update(cx, |page, cx| {
                match (routes, models) {
                    (Ok(routes), Ok(models)) => {
                        page.error = None;
                        let models: Vec<_> = models
                            .models
                            .into_iter()
                            .filter(|model| !model.id.starts_with(VIRTUAL_PREFIX))
                            .collect();
                        if *page.models != models {
                            page.models = Arc::new(models);
                        }
                        page.routes = Some(routes.routes);
                        let clean = page.draft.as_ref().is_none_or(|draft| !draft.dirty);
                        if clean {
                            page.draft = None;
                        }
                    }
                    (Err(error), _) | (_, Err(error)) => page.error = Some(error.message.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn model_label(&self, id: &str) -> SharedString {
        self.models
            .iter()
            .find(|model| model.id == id)
            .and_then(|model| model.display_name.clone())
            .unwrap_or_else(|| id.to_owned())
            .into()
    }

    fn select(&mut self, route: &Value, window: &mut Window, cx: &mut Context<Self>) {
        let model = route_model(route);
        let mut payload = route.as_object().cloned().unwrap_or_default();
        for transient in ["model", "enabled", "missing_models", "activity", "kind"] {
            payload.remove(transient);
        }
        let name = payload
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.draft = Some(Draft {
            kind: route_kind(route),
            replace_model: Some(model.clone()),
            payload,
            dirty: false,
        });
        self.selected = Some(model);
        self.fusion_preview = FusionPreview::Single;
        cx.notify();
    }

    fn create(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        let first = self
            .models
            .first()
            .map(|model| model.id.clone())
            .unwrap_or_default();
        let second = self
            .models
            .get(1)
            .map_or_else(|| first.clone(), |model| model.id.clone());
        let (name, payload) = match kind {
            Kind::Failover => (
                String::new(),
                json!({ "source": first, "fallbacks": [second] }),
            ),
            Kind::Fusion => (
                "fusion".to_owned(),
                if first != second {
                    json!({ "id": "fusion", "effort": "high", "fast_model": first, "critic_models": [first, second], "judge_model": first, "final_model": second })
                } else {
                    json!({ "id": "fusion", "effort": "high", "critic_models": [first, second], "judge_model": first, "final_model": second })
                },
            ),
            Kind::Schedule => (
                "schedule".to_owned(),
                json!({
                    "id": "schedule",
                    "final_model": first,
                    "critic_models": [],
                    "judge_model": first,
                    "time_routes": [{ "start_minute": 9 * 60, "end_minute": 18 * 60, "model": second }],
                }),
            ),
        };
        self.name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.draft = Some(Draft {
            kind,
            replace_model: None,
            payload: payload.as_object().cloned().unwrap_or_default(),
            dirty: true,
        });
        self.selected = None;
        self.fusion_preview = FusionPreview::Single;
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = &mut self.draft else {
            return;
        };
        let mut payload = draft.payload.clone();
        payload.insert("kind".to_owned(), Value::String(draft.kind.id().to_owned()));
        if payload
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(str::is_empty)
        {
            payload.remove("id");
        }
        if payload
            .get("fast_model")
            .and_then(Value::as_str)
            .is_some_and(|model| model.trim().is_empty())
        {
            payload.remove("fast_model");
        }
        let mut args = vec![
            "route".to_owned(),
            "set".to_owned(),
            "--route-json".to_owned(),
            Value::Object(payload).to_string(),
        ];
        if let Some(previous) = &draft.replace_model {
            args.extend(["--replace-model".to_owned(), previous.clone()]);
        }
        let saved = run_change_then(Change::new(t!("routing.save_label"), args).applied(), cx);
        let editing = self.selected.clone();
        cx.spawn(async move |page, cx| {
            if saved.await {
                page.update(cx, |page, cx| {
                    // Leave a route the user opened while the save ran.
                    if page.selected == editing {
                        page.draft = None;
                        page.selected = None;
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn update_draft(view: &WeakEntity<Self>, cx: &mut App, edit: impl FnOnce(&mut Draft)) {
        view.update(cx, |page, cx| {
            if let Some(draft) = &mut page.draft {
                edit(draft);
                cx.notify();
            }
        })
        .ok();
    }
}

impl RoutingPage {
    /// A searchable picker for a model in one position of the route.
    fn model_picker(
        &self,
        id: impl Into<ElementId>,
        current: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_pick: impl Fn(&mut Draft, String) + 'static,
    ) -> AnyElement {
        self.model_picker_with_placeholder(
            id,
            current,
            tr!("routing.choose_model"),
            window,
            cx,
            on_pick,
        )
    }

    fn model_picker_with_placeholder(
        &self,
        id: impl Into<ElementId>,
        current: Option<String>,
        empty_placeholder: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_pick: impl Fn(&mut Draft, String) + 'static,
    ) -> AnyElement {
        let id = id.into();
        let current_index = self
            .models
            .iter()
            .position(|model| Some(&model.id) == current.as_ref())
            .map(|index| IndexPath::default().row(index));
        let view = cx.entity().downgrade();
        let picker = window.use_keyed_state(id.clone(), cx, |window, cx| {
            let state = cx.new(|cx| {
                SelectState::new(
                    SearchableVec::new(self.models.as_ref().clone()),
                    current_index,
                    window,
                    cx,
                )
                .searchable(true)
            });
            let subscription = window.subscribe(&state, cx, move |_, event, _, cx| {
                if let SelectEvent::Confirm(Some(model)) = event {
                    Self::update_draft(&view, cx, |draft| on_pick(draft, model.clone()));
                }
            });
            (state, self.models.clone(), subscription)
        });
        let (state, catalog, _) = picker.read(cx);
        let state = state.clone();
        let catalog_changed = !Arc::ptr_eq(catalog, &self.models);
        let available = current.as_ref().filter(|_| current_index.is_some());
        if catalog_changed || state.read(cx).selected_value() != available {
            if catalog_changed {
                picker.update(cx, |(_, catalog, _), _| *catalog = self.models.clone());
            }
            state.update(cx, |state, cx| {
                if catalog_changed {
                    state.set_items(SearchableVec::new(self.models.as_ref().clone()), window, cx);
                }
                if let Some(model) = &current {
                    state.set_selected_value(model, window, cx);
                } else {
                    state.set_selected_index(None, window, cx);
                }
            });
        }
        let placeholder = current.map_or(empty_placeholder, SharedString::from);
        div()
            .h_7()
            .w_full()
            .min_w_0()
            .max_w_64()
            .child(
                Select::new(&state)
                    .id(id)
                    .small()
                    .placeholder(placeholder)
                    .accessibility_label(t!("routing.choose_model"))
                    .search_placeholder(t!("routing.search_models"))
                    .menu_width(px(360.0))
                    .menu_max_h(px(360.0))
                    .empty(|_, cx| {
                        div()
                            .p_3()
                            .text_sm()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child(t!("models.no_results"))
                    }),
            )
            .into_any_element()
    }

    /// The list's minus button: discards a route that was never saved, or
    /// deletes the saved route open in the editor after a confirmation.
    fn remove_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = &self.draft else {
            return;
        };
        let Some(model) = draft.replace_model.clone() else {
            self.draft = None;
            self.selected = None;
            cx.notify();
            return;
        };
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let model = model.clone();
            let view = view.clone();
            dialog
                .title(tr!("routing.delete_title"))
                .description(tr!("routing.delete_detail", model = model))
                .confirm()
                .ok_text(t!("routing.delete"))
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    // Close the editor so unsaved edits cannot recreate the
                    // deleted route.
                    view.update(cx, |page, cx| {
                        page.draft = None;
                        page.selected = None;
                        cx.notify();
                    })
                    .ok();
                    run_change(
                        Change::new(
                            t!("routing.delete_label"),
                            ["route", "delete", "--model", model.as_str()],
                        )
                        .applied(),
                        cx,
                    );
                    true
                })
        });
    }

    fn render_list(&self, routes: &[Value], cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let can_remove = self.draft.is_some() && !is_busy(cx);
        let view = cx.entity().downgrade();
        let rows = routes.iter().map(|route| {
            let model = route_model(route);
            let kind = route_kind(route);
            let enabled = route
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let missing = route
                .get("missing_models")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty());
            let detail_tag = match kind {
                Kind::Fusion => Some(
                    match route
                        .get("effort")
                        .and_then(Value::as_str)
                        .unwrap_or("high")
                    {
                        "standard" => tr!("routing.effort_standard"),
                        "max" => tr!("routing.effort_max"),
                        _ => tr!("routing.effort_high"),
                    },
                ),
                Kind::Schedule => {
                    let count = route
                        .get("time_routes")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    Some(tr!("routing.schedule_slots_count", count = count))
                }
                Kind::Failover => {
                    let count = route
                        .get("fallbacks")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    Some(tr!("routing.failover_fallback_count", count = count))
                }
            };
            let selected = self.selected.as_ref() == Some(&model);
            let target = route.clone();
            let toggle_model = model.clone();
            h_flex()
                .id(ElementId::Name(format!("route-{model}").into()))
                .gap_2p5()
                .px_2()
                .py_1p5()
                .rounded_lg()
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .cursor_pointer()
                .when(selected, |row| {
                    row.bg(colors.background)
                        .border_color(colors.border)
                        .shadow_xs()
                })
                .when(!selected, |row| {
                    row.hover(|style| style.bg(colors.list_hover))
                })
                .on_click(cx.listener(move |page, _, window, cx| page.select(&target, window, cx)))
                .child(
                    div()
                        .size_8()
                        .flex_none()
                        .rounded_md()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(colors.muted)
                        .child(Icon::new(kind.icon()).small().text_color(if selected {
                            colors.foreground
                        } else {
                            colors.muted_foreground
                        })),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .font_medium()
                                .truncate()
                                .child(self.model_label(&model)),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(kind.title())
                                .when_some(detail_tag, |line, detail_tag| {
                                    line.child("\u{00b7}").child(detail_tag)
                                })
                                .when(missing, |line| {
                                    line.child(pill(t!("routing.missing"), colors.warning))
                                }),
                        ),
                )
                .child(
                    div()
                        .id(ElementId::Name(
                            format!("route-enabled-wrap-{model}").into(),
                        ))
                        .flex_none()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            Switch::new(ElementId::Name(format!("route-enabled-{model}").into()))
                                .small()
                                .checked(enabled)
                                .disabled(is_busy(cx))
                                .tooltip(t!("routing.toggle_label"))
                                .on_change(move |enable, _, cx| {
                                    cx.stop_propagation();
                                    let command = if *enable { "enable" } else { "disable" };
                                    run_change(
                                        Change::new(
                                            t!("routing.toggle_label"),
                                            ["route", command, "--model", toggle_model.as_str()],
                                        )
                                        .applied(),
                                        cx,
                                    );
                                }),
                        ),
                )
        });
        // A route being created shows in the list until it is saved or
        // discarded, so the list never looks empty while the editor is open.
        let new_draft = self
            .draft
            .as_ref()
            .filter(|draft| draft.replace_model.is_none())
            .map(|draft| {
                h_flex()
                    .gap_2p5()
                    .px_2()
                    .py_1p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.background)
                    .shadow_xs()
                    .child(
                        div()
                            .size_8()
                            .flex_none()
                            .rounded_md()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(colors.muted)
                            .child(
                                Icon::new(draft.kind.icon())
                                    .small()
                                    .text_color(colors.muted_foreground),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .truncate()
                                    .child(tr!("routing.new_kind", kind = draft.kind.title())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(t!("routing.draft_state")),
                            ),
                    )
            });
        v_flex()
            .w_72()
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(colors.border)
            .bg(colors.muted.opacity(0.35))
            .child(
                h_flex()
                    .pl_4()
                    .pr_2()
                    .pt_2()
                    .pb_1()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(colors.muted_foreground)
                            .child(t!("console.page.routing")),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.input)
                            .bg(colors.background)
                            .shadow_xs()
                            .overflow_hidden()
                            .child(
                                Button::new("new-route")
                                    .ghost()
                                    .small()
                                    .rounded_none()
                                    .icon(IconName::Plus)
                                    .tooltip(t!("routing.new"))
                                    .disabled(self.models.is_empty())
                                    .dropdown_menu_with_anchor(
                                        Anchor::TopRight,
                                        move |menu, _, _| {
                                            [Kind::Failover, Kind::Fusion, Kind::Schedule]
                                                .into_iter()
                                                .fold(menu, |menu, kind| {
                                                    let view = view.clone();
                                                    menu.item(
                                                        PopupMenuItem::new(kind.title())
                                                            .icon(kind.icon())
                                                            .on_click(move |_, window, cx| {
                                                                view.update(cx, |page, cx| {
                                                                    page.create(kind, window, cx)
                                                                })
                                                                .ok();
                                                            }),
                                                    )
                                                })
                                        },
                                    ),
                            )
                            .child(div().w_px().h_4().bg(colors.border))
                            .child(
                                Button::new("delete-route")
                                    .ghost()
                                    .small()
                                    .rounded_none()
                                    .icon(IconName::Minus)
                                    .tooltip(t!("routing.delete"))
                                    .disabled(!can_remove)
                                    .on_click(cx.listener(|page, _, window, cx| {
                                        page.remove_selected(window, cx)
                                    })),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id("route-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .gap_1()
                    .children(new_draft)
                    .children(rows),
            )
    }

    fn render_failover(
        &self,
        draft: &Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let source = draft.text("source");
        let fallbacks = draft.list("fallbacks");
        let has_fallbacks = !fallbacks.is_empty();
        let simulating = self.simulating && has_fallbacks;
        let view = cx.entity().downgrade();
        let can_add = fallbacks.len() < MAX_FALLBACKS;
        // The success leaf, each fallback, and the optional add leaf.
        let children = 1 + fallbacks.len() + usize::from(can_add);
        let picker_slot =
            |picker: AnyElement| div().flex_1().min_w_0().overflow_hidden().child(picker);

        let fallback_nodes: Vec<AnyElement> = fallbacks
            .iter()
            .enumerate()
            .map(|(index, model)| {
                let remove_view = view.clone();
                let up_view = view.clone();
                let picker = self.model_picker(
                    ElementId::Name(format!("fallback-{index}").into()),
                    Some(model.clone()),
                    window,
                    cx,
                    move |draft, picked| {
                        let mut list = draft.list("fallbacks");
                        if let Some(slot) = list.get_mut(index) {
                            *slot = picked;
                        }
                        draft.set("fallbacks", json!(list));
                    },
                );
                let trying = simulating && index == 0;
                h_flex()
                    .absolute()
                    .left(px(CHILD_LEFT))
                    .top(px(child_top(index + 1)))
                    .w(px(CHILD_WIDTH))
                    .h(px(NODE_HEIGHT))
                    .pl_2p5()
                    .pr_1p5()
                    .gap_2()
                    .items_center()
                    .rounded_xl()
                    .border_1()
                    .when(trying, |card| {
                        card.bg(colors.popover)
                            .border_color(colors.primary.opacity(0.65))
                            .shadow_sm()
                    })
                    .when(!trying, |card| {
                        card.bg(colors.background).border_color(colors.border)
                    })
                    .when(!simulating, |card| card.opacity(0.75))
                    .child(
                        div()
                            .size_5()
                            .flex_none()
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .font_semibold()
                            .when(trying, |badge| {
                                badge
                                    .bg(colors.primary)
                                    .text_color(colors.primary_foreground)
                            })
                            .when(!trying, |badge| {
                                badge.bg(colors.muted).text_color(colors.muted_foreground)
                            })
                            .child(format!("{}", index + 1)),
                    )
                    .child(picker_slot(picker))
                    .when(trying, |card| {
                        card.child(pill(t!("routing.failover_badge_takeover"), colors.primary))
                    })
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_0p5()
                            .child(
                                Button::new(ElementId::Name(format!("fallback-up-{index}").into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ChevronUp)
                                    .disabled(index == 0)
                                    .on_click(move |_, _, cx| {
                                        Self::update_draft(&up_view, cx, |draft| {
                                            let mut list = draft.list("fallbacks");
                                            list.swap(index, index - 1);
                                            draft.set("fallbacks", json!(list));
                                        });
                                    }),
                            )
                            .child(
                                Button::new(ElementId::Name(
                                    format!("fallback-remove-{index}").into(),
                                ))
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .on_click(move |_, _, cx| {
                                    Self::update_draft(&remove_view, cx, |draft| {
                                        let mut list = draft.list("fallbacks");
                                        list.remove(index);
                                        draft.set("fallbacks", json!(list));
                                    });
                                }),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        let source_picker =
            self.model_picker("failover-source", source, window, cx, |draft, picked| {
                draft.set("source", json!(picked))
            });
        let root_border = if simulating {
            colors.warning.opacity(0.6)
        } else {
            colors.primary.opacity(0.55)
        };
        let root_badge_color = if simulating {
            colors.warning
        } else {
            colors.muted_foreground
        };
        let root =
            v_flex()
                .absolute()
                .left(px(MAP_PAD))
                .top(px(root_top(children) - (ROOT_HEIGHT - NODE_HEIGHT) / 2.0))
                .w(px(ROOT_WIDTH))
                .h(px(ROOT_HEIGHT))
                .px_3()
                .py_2()
                .justify_between()
                .rounded_xl()
                .bg(colors.popover)
                .border_1()
                .border_color(root_border)
                .shadow_sm()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(Icon::new(IconName::LogIn).xsmall().text_color(
                                    if simulating {
                                        colors.warning
                                    } else {
                                        colors.foreground
                                    },
                                ))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .child(t!("routing.entry_model")),
                                ),
                        )
                        .child(pill(
                            if simulating {
                                tr!("routing.failover_badge_failed")
                            } else {
                                tr!("routing.failover_badge_active")
                            },
                            root_badge_color,
                        )),
                )
                .child(picker_slot(source_picker));

        let success = h_flex()
            .absolute()
            .left(px(CHILD_LEFT))
            .top(px(child_top(0)))
            .h(px(NODE_HEIGHT))
            .px_3()
            .gap_2()
            .items_center()
            .rounded_xl()
            .border_1()
            .when(!simulating, |card| {
                card.bg(colors.popover)
                    .border_color(colors.primary.opacity(0.55))
                    .shadow_sm()
            })
            .when(simulating, |card| {
                card.bg(colors.background)
                    .border_color(colors.border)
                    .opacity(0.55)
            })
            .child(
                Icon::new(IconName::CircleCheck)
                    .size_4()
                    .text_color(if simulating {
                        colors.muted_foreground
                    } else {
                        colors.foreground
                    }),
            )
            .child(
                div()
                    .text_sm()
                    .font_medium()
                    .text_color(if simulating {
                        colors.muted_foreground
                    } else {
                        colors.foreground
                    })
                    .child(t!("routing.finish")),
            );

        let first = self
            .models
            .first()
            .map(|model| model.id.clone())
            .unwrap_or_default();
        let add_view = view.clone();
        let add = can_add.then(|| {
            h_flex()
                .id("add-fallback")
                .absolute()
                .left(px(CHILD_LEFT))
                .top(px(child_top(children - 1)))
                .h(px(NODE_HEIGHT))
                .px_3()
                .gap_2()
                .items_center()
                .rounded_xl()
                .border_1()
                .border_dashed()
                .border_color(colors.border)
                .bg(colors.background.opacity(0.7))
                .text_sm()
                .text_color(colors.muted_foreground)
                .cursor_pointer()
                .hover(|style| {
                    style
                        .bg(colors.list_hover)
                        .border_color(colors.muted_foreground.opacity(0.5))
                        .text_color(colors.foreground)
                })
                .child(Icon::new(IconName::Plus).size_4())
                .child(t!("routing.add_fallback"))
                .on_click(move |_, _, cx| {
                    let first = first.clone();
                    Self::update_draft(&add_view, cx, move |draft| {
                        let mut list = draft.list("fallbacks");
                        list.push(first);
                        draft.set("fallbacks", json!(list));
                    });
                })
        });

        let failover_cache = window.use_keyed_state("failover-path-cache", cx, |_, _| {
            Rc::new(RefCell::new(None::<CachedPathLayer>))
        });
        let failover_cache = failover_cache.read(cx).clone();
        let stage = div()
            .relative()
            .flex_none()
            .w(px(MAP_MIN_WIDTH))
            .h(px(map_height(children)))
            .child(map_branches(
                children,
                can_add,
                simulating,
                failover_cache,
                cx,
            ))
            .child(root)
            .child(success)
            .children(fallback_nodes)
            .children(add);

        let sim_view = view.clone();
        let first_fallback_name = fallbacks
            .first()
            .map(|id| self.model_label(id))
            .unwrap_or_else(|| tr!("routing.flow.backup_1"));
        let (caption_color, caption_text) = if simulating {
            (
                colors.warning,
                tr!(
                    "routing.failover_caption_failed",
                    model = first_fallback_name
                ),
            )
        } else {
            (colors.success, tr!("routing.failover_caption_healthy"))
        };

        let topology_card = v_flex()
            .rounded_xl()
            .overflow_hidden()
            .border_1()
            .border_color(colors.border)
            .bg(colors.group_box)
            .shadow_xs()
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_3()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(colors.border)
                    .bg(colors.muted.opacity(0.28))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::Shield)
                                    .small()
                                    .text_color(colors.muted_foreground),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t!("routing.failover_map_title")),
                            )
                            .child(pill(
                                tr!("routing.failover_fallback_count", count = fallbacks.len()),
                                colors.muted_foreground,
                            )),
                    )
                    .child(
                        Segmented::new("failover-preview-mode")
                            .items([
                                tr!("routing.failover_preview_healthy"),
                                tr!("routing.failover_preview_failed"),
                            ])
                            .selected(usize::from(simulating))
                            .on_change(move |index, _, cx| {
                                let next = *index == 1 && has_fallbacks;
                                sim_view
                                    .update(cx, |page, cx| {
                                        page.simulating = next;
                                        cx.notify();
                                    })
                                    .ok();
                            }),
                    ),
            )
            .child(
                div()
                    .id("failover-map")
                    .relative()
                    .w_full()
                    .overflow_x_scroll()
                    .bg(colors.muted.opacity(0.16))
                    .child(precision_grid(cx))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(MAP_MIN_WIDTH))
                            .flex()
                            .justify_center()
                            .py_2()
                            .child(stage),
                    ),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_2()
                    .items_center()
                    .border_t_1()
                    .border_color(colors.border)
                    .bg(colors.muted.opacity(0.2))
                    .child(status_dot(caption_color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .line_height(relative(1.4))
                            .text_color(colors.muted_foreground)
                            .child(caption_text),
                    ),
            );

        let rules_grid = div().grid().grid_cols(3).gap_3().p_3().children(
            [
                (
                    IconName::TriangleAlert,
                    tr!("routing.failover_rule_trigger_title"),
                    tr!("routing.failover_rule_trigger_detail"),
                ),
                (
                    IconName::Route,
                    tr!("routing.failover_rule_order_title"),
                    tr!("routing.failover_rule_order_detail"),
                ),
                (
                    IconName::CircleCheck,
                    tr!("routing.failover_rule_visibility_title"),
                    tr!("routing.failover_rule_visibility_detail"),
                ),
            ]
            .into_iter()
            .map(|(icon, title, detail)| {
                v_flex()
                    .gap_1p5()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.background)
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Icon::new(icon).xsmall().text_color(colors.muted_foreground))
                            .child(div().text_xs().font_semibold().child(title)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .line_height(relative(1.4))
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    )
            }),
        );

        v_flex()
            .gap_5()
            .child(topology_card)
            .child(section(
                t!("routing.failover_rules_title"),
                None,
                rules_grid,
                cx,
            ))
            .into_any_element()
    }

    fn number_picker(
        &self,
        id: impl Into<ElementId>,
        current: u64,
        options: Vec<(u64, SharedString)>,
        cx: &mut Context<Self>,
        on_pick: impl Fn(&mut Draft, u64) + 'static,
    ) -> AnyElement {
        let label = options
            .iter()
            .find(|(value, _)| *value == current)
            .map_or_else(
                || SharedString::from(current.to_string()),
                |(_, label)| label.clone(),
            );
        let view = cx.entity().downgrade();
        let on_pick = std::rc::Rc::new(on_pick);
        Button::new(id)
            .secondary()
            .small()
            .label(label)
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                options.iter().fold(
                    menu.scrollable(true).max_h(gpui_kit::px(320.0)),
                    |menu, (value, label)| {
                        let view = view.clone();
                        let on_pick = on_pick.clone();
                        let value = *value;
                        menu.item(
                            PopupMenuItem::new(label.clone())
                                .checked(value == current)
                                .on_click(move |_, _, cx| {
                                    let on_pick = on_pick.clone();
                                    Self::update_draft(&view, cx, move |draft| {
                                        on_pick(draft, value)
                                    });
                                }),
                        )
                    },
                )
            })
            .into_any_element()
    }

    fn render_fusion(
        &self,
        draft: &Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let effort = draft.text("effort").unwrap_or_else(|| "high".to_owned());
        // Both built-in Cascade tiers accept an adequate (3/5) draft.
        let cascade_score = 3u8;
        let (max_critics, critique_enabled) = match effort.as_str() {
            "standard" => (0usize, false),
            "max" => (3usize, true),
            _ => (2usize, true),
        };
        let fast_model = draft.text("fast_model");
        let judge_model = draft.text("judge_model");
        let final_model = draft.text("final_model");
        let critics = if draft.payload.contains_key("critic_models") {
            draft.list("critic_models")
        } else {
            draft.list("panel_models")
        };

        let effort_body = self.render_fusion_effort(&effort, window, cx);
        let topology_card = self.render_fusion_topology(
            &effort,
            cascade_score,
            max_critics,
            critique_enabled,
            fast_model.as_deref(),
            judge_model.as_deref(),
            final_model.as_deref(),
            &critics,
            window,
            cx,
        );
        let roles_body = self.render_fusion_roles(
            max_critics,
            critique_enabled,
            fast_model,
            judge_model,
            final_model,
            &critics,
            window,
            cx,
        );
        let options_body = self.render_fusion_options(draft, critics.len(), cx);

        v_flex()
            .gap_5()
            .child(section(
                t!("routing.effort"),
                Some(tr!("routing.effort_detail")),
                effort_body,
                cx,
            ))
            .child(topology_card)
            .child(section(
                t!("routing.fusion_roles"),
                Some(tr!("routing.fusion_roles_detail")),
                roles_body,
                cx,
            ))
            .child(section(
                t!("routing.fusion_options"),
                None,
                options_body,
                cx,
            ))
            .into_any_element()
    }

    fn render_fusion_effort(
        &self,
        effort: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let view = cx.entity().downgrade();
        let tier_specs = [
            (
                "standard",
                tr!("routing.effort_standard"),
                false,
                tr!("routing.effort_standard_tag_1"),
                tr!("routing.effort_standard_tag_2"),
                tr!("routing.effort_standard_detail"),
            ),
            (
                "high",
                tr!("routing.effort_high"),
                true,
                tr!("routing.effort_high_tag_1"),
                tr!("routing.effort_high_tag_2"),
                tr!("routing.effort_high_detail"),
            ),
            (
                "max",
                tr!("routing.effort_max"),
                false,
                tr!("routing.effort_max_tag_1"),
                tr!("routing.effort_max_tag_2"),
                tr!("routing.effort_max_detail"),
            ),
        ];
        let effort_cards: Vec<AnyElement> = tier_specs
            .into_iter()
            .map(|(tier_id, title, recommended, tag_a, tag_b, detail)| {
                let selected = effort == tier_id;
                let pick_view = view.clone();
                let key_view = view.clone();
                let focus = window
                    .use_keyed_state(
                        ElementId::Name(format!("fusion-effort-focus-{tier_id}").into()),
                        cx,
                        |_, cx| cx.focus_handle().tab_stop(true),
                    )
                    .read(cx)
                    .clone();
                let key_focus = focus.clone();
                let chip = |text: SharedString| {
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_md()
                        .text_size(px(11.0))
                        .font_medium()
                        .bg(colors.muted)
                        .text_color(if selected {
                            colors.foreground
                        } else {
                            colors.muted_foreground
                        })
                        .child(text)
                };
                v_flex()
                    .id(ElementId::Name(format!("fusion-effort-{tier_id}").into()))
                    .track_focus(&focus)
                    .tab_stop(true)
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .cursor_pointer()
                    .when(selected, |card| {
                        card.border_color(colors.primary.opacity(0.75))
                            .bg(colors.primary.opacity(0.035))
                            .shadow_xs()
                    })
                    .when(!selected, |card| {
                        card.border_color(colors.border)
                            .bg(colors.background)
                            .hover(|style| {
                                style
                                    .bg(colors.list_hover)
                                    .border_color(colors.muted_foreground.opacity(0.4))
                            })
                    })
                    .focus_visible(move |card| {
                        card.border_color(colors.primary).shadow(vec![BoxShadow {
                            color: colors.ring,
                            offset: point(px(0.0), px(0.0)),
                            blur_radius: px(0.0),
                            spread_radius: px(2.0),
                            inset: false,
                        }])
                    })
                    .on_click(move |_, _, cx| {
                        let next_preview = FusionPreview::for_effort(tier_id);
                        pick_view
                            .update(cx, |page, cx| {
                                page.fusion_preview = next_preview;
                                if let Some(draft) = &mut page.draft
                                    && draft.text("effort").as_deref().unwrap_or("high") != tier_id
                                {
                                    draft.set("effort", json!(tier_id));
                                }
                                cx.notify();
                            })
                            .ok();
                    })
                    .on_key_down(move |event: &gpui_kit::KeyDownEvent, window, cx| {
                        if key_focus.is_focused(window)
                            && matches!(event.keystroke.key.as_str(), "enter" | "space")
                        {
                            let next_preview = FusionPreview::for_effort(tier_id);
                            key_view
                                .update(cx, |page, cx| {
                                    page.fusion_preview = next_preview;
                                    if let Some(draft) = &mut page.draft
                                        && draft.text("effort").as_deref().unwrap_or("high")
                                            != tier_id
                                    {
                                        draft.set("effort", json!(tier_id));
                                    }
                                    cx.notify();
                                })
                                .ok();
                            cx.stop_propagation();
                        }
                    })
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(div().text_sm().font_semibold().child(title))
                                    .when(recommended, |row| {
                                        row.child(pill(
                                            t!("routing.effort_recommended"),
                                            colors.muted_foreground,
                                        ))
                                    }),
                            )
                            .child(if selected {
                                div()
                                    .size_4()
                                    .flex_none()
                                    .rounded_full()
                                    .bg(colors.primary)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::Check)
                                            .size(px(10.0))
                                            .text_color(colors.primary_foreground),
                                    )
                            } else {
                                div()
                                    .size_4()
                                    .flex_none()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(colors.border)
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .child(chip(tag_a))
                            .child(chip(tag_b)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .line_height(relative(1.4))
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    )
                    .into_any_element()
            })
            .collect();
        div()
            .grid()
            .grid_cols(3)
            .gap_3()
            .p_3()
            .children(effort_cards)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_fusion_topology(
        &self,
        effort: &str,
        cascade_score: u8,
        max_critics: usize,
        critique_enabled: bool,
        fast_model: Option<&str>,
        judge_model: Option<&str>,
        final_model: Option<&str>,
        critics: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let view = cx.entity().downgrade();
        let preview = self.fusion_preview;

        let fast_display = fast_model
            .map(|id| self.model_label(id))
            .unwrap_or_else(|| tr!("routing.fusion_node_fast_auto"));
        let root_display = final_model
            .map(|id| self.model_label(id))
            .unwrap_or_else(|| tr!("routing.none_selected"));
        let judge_display = judge_model
            .map(|id| self.model_label(id))
            .unwrap_or_else(|| tr!("routing.none_selected"));
        let critics_display: SharedString = match critics {
            [] => tr!("routing.none_selected"),
            [single] => self.model_label(single),
            [first, rest @ ..] => format!("{} +{}", self.model_label(first), rest.len()).into(),
        };

        let fast_active = matches!(preview, FusionPreview::Single | FusionPreview::Cascade);
        let root_active = matches!(preview, FusionPreview::Cascade | FusionPreview::Critique);
        let judge_active = preview == FusionPreview::Cascade;
        let critics_active = preview == FusionPreview::Critique && critique_enabled;

        let router_focus = window
            .use_keyed_state("fusion-node-router-focus", cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        let fast_focus = window
            .use_keyed_state("fusion-node-fast-focus", cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        let root_focus = window
            .use_keyed_state("fusion-node-root-focus", cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        let judge_focus = window
            .use_keyed_state("fusion-node-judge-focus", cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        let critics_focus = window
            .use_keyed_state("fusion-node-critics-focus", cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();

        let map_node = |id: &'static str,
                        focus: &gpui_kit::FocusHandle,
                        left: f32,
                        top: f32,
                        width: f32,
                        height: f32,
                        active: bool,
                        dimmed: bool| {
            v_flex()
                .id(ElementId::Name(id.into()))
                .track_focus(focus)
                .tab_stop(true)
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(width))
                .h(px(height))
                .px_3()
                .py_2p5()
                .justify_between()
                .rounded_xl()
                .border_1()
                .cursor_pointer()
                .when(active, |card| {
                    card.bg(colors.popover)
                        .border_color(colors.primary.opacity(0.6))
                        .shadow_sm()
                })
                .when(!active, |card| {
                    card.bg(colors.background)
                        .border_color(colors.border)
                        .hover(|style| style.border_color(colors.muted_foreground.opacity(0.45)))
                })
                .focus_visible(move |card| {
                    card.border_color(colors.primary).shadow(vec![BoxShadow {
                        color: colors.ring,
                        offset: point(px(0.0), px(0.0)),
                        blur_radius: px(0.0),
                        spread_radius: px(2.0),
                        inset: false,
                    }])
                })
                .when(dimmed, |card| card.opacity(0.55))
        };

        let step_tag = |label: SharedString, active: bool| {
            div()
                .flex_none()
                .px_1p5()
                .py_0p5()
                .rounded_full()
                .text_size(px(10.5))
                .font_medium()
                .when(active, |tag| {
                    tag.text_color(colors.primary)
                        .bg(colors.primary.opacity(0.11))
                })
                .when(!active, |tag| {
                    tag.text_color(colors.muted_foreground).bg(colors.muted)
                })
                .child(label)
        };

        let effort_label = match effort {
            "standard" => tr!("routing.effort_standard"),
            "max" => tr!("routing.effort_max"),
            _ => tr!("routing.effort_high"),
        };
        let router_summary: SharedString = if critique_enabled {
            format!(
                "{effort_label} \u{00b7} \u{2265}{cascade_score}/5 \u{00b7} \u{2264}{max_critics}"
            )
            .into()
        } else {
            tr!("routing.fusion_preview_single")
        };

        let router_key_focus = router_focus.clone();
        let router_node = map_node(
            "fusion-node-router",
            &router_focus,
            FUSION_ROUTER_LEFT,
            FUSION_ROUTER_TOP,
            FUSION_ROUTER_W,
            FUSION_ROUTER_H,
            true,
            false,
        )
        .on_click(cx.listener(|page, _, _, cx| {
            page.fusion_preview = match page.fusion_preview {
                FusionPreview::Single => FusionPreview::Cascade,
                FusionPreview::Cascade => FusionPreview::Critique,
                FusionPreview::Critique => FusionPreview::Single,
            };
            cx.notify();
        }))
        .on_key_down(
            cx.listener(move |page, event: &gpui_kit::KeyDownEvent, window, cx| {
                if router_key_focus.is_focused(window)
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    page.fusion_preview = match page.fusion_preview {
                        FusionPreview::Single => FusionPreview::Cascade,
                        FusionPreview::Cascade => FusionPreview::Critique,
                        FusionPreview::Critique => FusionPreview::Single,
                    };
                    cx.notify();
                    cx.stop_propagation();
                }
            }),
        )
        .child(
            h_flex()
                .gap_1p5()
                .items_center()
                .child(
                    Icon::new(IconName::Route)
                        .xsmall()
                        .text_color(colors.muted_foreground),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_semibold()
                        .text_color(colors.muted_foreground)
                        .child(t!("routing.fusion_router_badge")),
                ),
        )
        .child(
            v_flex()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .truncate()
                        .child(t!("routing.fusion_router_title")),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(colors.muted_foreground)
                        .truncate()
                        .child(t!("routing.fusion_router_signals")),
                ),
        )
        .child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .bg(colors.muted)
                .text_size(px(10.5))
                .font_medium()
                .text_color(colors.foreground)
                .truncate()
                .child(router_summary),
        );

        let fast_badge = match preview {
            FusionPreview::Single => Some(tr!("routing.fusion_badge_direct")),
            FusionPreview::Cascade => Some(tr!("routing.fusion_badge_step_draft")),
            _ => None,
        };
        let fast_key_focus = fast_focus.clone();
        let fast_node = map_node(
            "fusion-node-fast",
            &fast_focus,
            FUSION_COL2_LEFT,
            FUSION_TOP_ROW,
            FUSION_COL2_W,
            FUSION_NODE_H,
            fast_active,
            !fast_active,
        )
        .on_click(cx.listener(|page, _, _, cx| {
            page.fusion_preview = if page.fusion_preview == FusionPreview::Single {
                FusionPreview::Cascade
            } else {
                FusionPreview::Single
            };
            cx.notify();
        }))
        .on_key_down(
            cx.listener(move |page, event: &gpui_kit::KeyDownEvent, window, cx| {
                if fast_key_focus.is_focused(window)
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    page.fusion_preview = if page.fusion_preview == FusionPreview::Single {
                        FusionPreview::Cascade
                    } else {
                        FusionPreview::Single
                    };
                    cx.notify();
                    cx.stop_propagation();
                }
            }),
        )
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_1()
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::Zap)
                                .xsmall()
                                .text_color(if fast_active {
                                    colors.foreground
                                } else {
                                    colors.muted_foreground
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .truncate()
                                .child(t!("routing.fusion_node_fast")),
                        ),
                )
                .when_some(fast_badge, |row, label| row.child(step_tag(label, true))),
        )
        .child(
            div()
                .text_sm()
                .font_medium()
                .truncate()
                .when(fast_model.is_none(), |text| {
                    text.text_color(colors.muted_foreground)
                })
                .child(fast_display),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(colors.muted_foreground)
                .truncate()
                .child(t!("routing.fusion_node_fast_sub")),
        );

        let root_badge = match preview {
            FusionPreview::Cascade => Some(tr!("routing.fusion_badge_step_repair")),
            FusionPreview::Critique if critique_enabled => {
                Some(tr!("routing.fusion_badge_step_revise"))
            }
            _ => None,
        };
        let root_key_focus = root_focus.clone();
        let root_node = map_node(
            "fusion-node-root",
            &root_focus,
            FUSION_COL2_LEFT,
            FUSION_BOT_ROW,
            FUSION_COL2_W,
            FUSION_NODE_H,
            root_active,
            !root_active,
        )
        .on_click(cx.listener(|page, _, _, cx| {
            page.fusion_preview = if page.fusion_preview == FusionPreview::Critique {
                FusionPreview::Cascade
            } else {
                FusionPreview::Critique
            };
            cx.notify();
        }))
        .on_key_down(
            cx.listener(move |page, event: &gpui_kit::KeyDownEvent, window, cx| {
                if root_key_focus.is_focused(window)
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    page.fusion_preview = if page.fusion_preview == FusionPreview::Critique {
                        FusionPreview::Cascade
                    } else {
                        FusionPreview::Critique
                    };
                    cx.notify();
                    cx.stop_propagation();
                }
            }),
        )
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_1()
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::Brain)
                                .xsmall()
                                .text_color(if root_active {
                                    colors.foreground
                                } else {
                                    colors.muted_foreground
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .truncate()
                                .child(t!("routing.fusion_node_root")),
                        ),
                )
                .when_some(root_badge, |row, label| row.child(step_tag(label, true))),
        )
        .child(
            div()
                .text_sm()
                .font_medium()
                .truncate()
                .when(final_model.is_none(), |text| {
                    text.text_color(colors.warning)
                })
                .child(root_display),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(colors.muted_foreground)
                .truncate()
                .child(t!("routing.fusion_node_root_sub")),
        );

        let judge_badge = if judge_active {
            step_tag(tr!("routing.fusion_badge_step_score"), true)
        } else {
            step_tag(
                SharedString::from(format!("\u{2265}{cascade_score}/5")),
                false,
            )
        };
        let judge_key_focus = judge_focus.clone();
        let judge_node =
            map_node(
                "fusion-node-judge",
                &judge_focus,
                FUSION_COL3_LEFT,
                FUSION_TOP_ROW,
                FUSION_COL3_W,
                FUSION_NODE_H,
                judge_active,
                !judge_active,
            )
            .on_click(cx.listener(|page, _, _, cx| {
                page.fusion_preview = FusionPreview::Cascade;
                cx.notify();
            }))
            .on_key_down(
                cx.listener(move |page, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if judge_key_focus.is_focused(window)
                        && matches!(event.keystroke.key.as_str(), "enter" | "space")
                    {
                        page.fusion_preview = FusionPreview::Cascade;
                        cx.notify();
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .min_w_0()
                            .child(Icon::new(IconName::Gauge).xsmall().text_color(
                                if judge_active {
                                    colors.foreground
                                } else {
                                    colors.muted_foreground
                                },
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .truncate()
                                    .child(t!("routing.fusion_node_judge")),
                            ),
                    )
                    .child(judge_badge),
            )
            .child(
                div()
                    .text_sm()
                    .font_medium()
                    .truncate()
                    .when(judge_model.is_none(), |text| {
                        text.text_color(colors.warning)
                    })
                    .child(judge_display),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(colors.muted_foreground)
                    .truncate()
                    .child(tr!("routing.fusion_node_judge_sub", score = cascade_score)),
            );

        let critics_badge = if !critique_enabled {
            step_tag(tr!("routing.fusion_badge_off"), false)
        } else if critics_active {
            step_tag(tr!("routing.fusion_badge_step_review"), true)
        } else {
            step_tag(
                SharedString::from(format!("\u{00d7}{}", critics.len())),
                false,
            )
        };
        let critics_sub = if critique_enabled {
            tr!("routing.fusion_node_critics_sub", max = max_critics)
        } else {
            tr!("routing.fusion_node_critics_off")
        };
        let critics_key_focus = critics_focus.clone();
        let critics_node =
            map_node(
                "fusion-node-critics",
                &critics_focus,
                FUSION_COL3_LEFT,
                FUSION_BOT_ROW,
                FUSION_COL3_W,
                FUSION_NODE_H,
                critics_active,
                !critics_active,
            )
            .on_click(cx.listener(|page, _, _, cx| {
                page.fusion_preview = FusionPreview::Critique;
                cx.notify();
            }))
            .on_key_down(
                cx.listener(move |page, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if critics_key_focus.is_focused(window)
                        && matches!(event.keystroke.key.as_str(), "enter" | "space")
                    {
                        page.fusion_preview = FusionPreview::Critique;
                        cx.notify();
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .min_w_0()
                            .child(Icon::new(IconName::Layers).xsmall().text_color(
                                if critics_active {
                                    colors.foreground
                                } else {
                                    colors.muted_foreground
                                },
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .truncate()
                                    .child(t!("routing.fusion_node_critics")),
                            ),
                    )
                    .child(critics_badge),
            )
            .child(
                div()
                    .text_sm()
                    .font_medium()
                    .truncate()
                    .when(critics.is_empty(), |text| text.text_color(colors.warning))
                    .child(critics_display),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(colors.muted_foreground)
                    .truncate()
                    .child(critics_sub),
            );

        let score_tag = div()
            .absolute()
            .left(px(FUSION_COL2_LEFT + FUSION_COL2_W + 6.0))
            .top(px(FUSION_TOP_ROW + FUSION_NODE_H / 2.0 - 22.0))
            .w(px(FUSION_COL3_LEFT
                - (FUSION_COL2_LEFT + FUSION_COL2_W)
                - 12.0))
            .flex()
            .justify_center()
            .text_size(px(10.5))
            .font_medium()
            .text_color(if judge_active {
                colors.primary
            } else {
                colors.muted_foreground.opacity(0.7)
            })
            .child(t!("routing.fusion_edge_score"));

        let escalate_tag = div()
            .absolute()
            .left(px(430.0))
            .top(px(FUSION_GUTTER_Y - 11.0))
            .w(px(76.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border_1()
            .text_size(px(10.5))
            .font_medium()
            .when(judge_active, |tag| {
                tag.bg(colors.popover)
                    .border_color(colors.primary.opacity(0.65))
                    .text_color(colors.primary)
                    .shadow_xs()
            })
            .when(!judge_active, |tag| {
                tag.bg(colors.background)
                    .border_color(colors.border)
                    .text_color(colors.muted_foreground.opacity(0.75))
            })
            .child(t!("routing.fusion_edge_escalate"));

        let review_tag = div()
            .absolute()
            .left(px(FUSION_COL2_LEFT + FUSION_COL2_W + 6.0))
            .top(px(FUSION_CRITIQUE_OUT_Y - 19.0))
            .w(px(FUSION_COL3_LEFT
                - (FUSION_COL2_LEFT + FUSION_COL2_W)
                - 12.0))
            .flex()
            .justify_center()
            .text_size(px(10.5))
            .font_medium()
            .text_color(if critics_active {
                colors.primary
            } else {
                colors.muted_foreground.opacity(0.65)
            })
            .child(t!("routing.fusion_edge_review"));

        let revise_tag = div()
            .absolute()
            .left(px(FUSION_COL2_LEFT + FUSION_COL2_W + 6.0))
            .top(px(FUSION_CRITIQUE_IN_Y + 8.0))
            .w(px(FUSION_COL3_LEFT
                - (FUSION_COL2_LEFT + FUSION_COL2_W)
                - 12.0))
            .flex()
            .justify_center()
            .text_size(px(10.5))
            .font_medium()
            .text_color(if critics_active {
                colors.primary
            } else {
                colors.muted_foreground.opacity(0.65)
            })
            .child(t!("routing.fusion_edge_revise"));

        let fusion_cache = window.use_keyed_state("fusion-path-cache", cx, |_, _| {
            Rc::new(RefCell::new(None::<CachedPathLayer>))
        });
        let fusion_cache = fusion_cache.read(cx).clone();
        let stage = div()
            .relative()
            .flex_none()
            .w(px(FUSION_MAP_WIDTH))
            .h(px(FUSION_MAP_HEIGHT))
            .child(fusion_map_curves(
                preview,
                critique_enabled,
                fusion_cache,
                cx,
            ))
            .child(router_node)
            .child(fast_node)
            .child(root_node)
            .child(judge_node)
            .child(critics_node)
            .child(score_tag)
            .child(escalate_tag)
            .child(review_tag)
            .child(revise_tag);

        let (caption_color, caption_text) = match preview {
            FusionPreview::Single => (colors.primary, tr!("routing.fusion_caption_single")),
            FusionPreview::Cascade if critique_enabled => (
                colors.primary,
                tr!("routing.fusion_caption_cascade", score = cascade_score),
            ),
            FusionPreview::Critique if critique_enabled => (
                colors.primary,
                tr!("routing.fusion_caption_critique", max = max_critics),
            ),
            FusionPreview::Cascade | FusionPreview::Critique => {
                (colors.warning, tr!("routing.fusion_caption_critique_off"))
            }
        };

        let preview_view = view;
        v_flex()
            .rounded_xl()
            .overflow_hidden()
            .border_1()
            .border_color(colors.border)
            .bg(colors.group_box)
            .shadow_xs()
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_3()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(colors.border)
                    .bg(colors.muted.opacity(0.28))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::Route)
                                    .small()
                                    .text_color(colors.muted_foreground),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t!("routing.fusion_map_title")),
                            )
                            .child(pill(
                                t!("routing.fusion_map_zero_llm"),
                                colors.muted_foreground,
                            )),
                    )
                    .child(
                        Segmented::new("fusion-preview-mode")
                            .segment_width(px(112.0))
                            .items([
                                tr!("routing.fusion_preview_single"),
                                tr!("routing.fusion_preview_cascade"),
                                tr!("routing.fusion_preview_critique"),
                            ])
                            .selected(preview.index())
                            .on_change(move |index, _, cx| {
                                let next = FusionPreview::from_index(*index);
                                preview_view
                                    .update(cx, |page, cx| {
                                        page.fusion_preview = next;
                                        cx.notify();
                                    })
                                    .ok();
                            }),
                    ),
            )
            .child(
                div()
                    .id("fusion-map")
                    .relative()
                    .w_full()
                    .overflow_x_scroll()
                    .bg(colors.muted.opacity(0.16))
                    .child(precision_grid(cx))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(FUSION_MAP_WIDTH))
                            .flex()
                            .justify_center()
                            .child(stage),
                    ),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_2()
                    .items_center()
                    .border_t_1()
                    .border_color(colors.border)
                    .bg(colors.muted.opacity(0.2))
                    .child(status_dot(caption_color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .line_height(relative(1.4))
                            .text_color(colors.muted_foreground)
                            .child(caption_text),
                    ),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_fusion_roles(
        &self,
        max_critics: usize,
        critique_enabled: bool,
        fast_model: Option<String>,
        judge_model: Option<String>,
        final_model: Option<String>,
        critics: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let view = cx.entity().downgrade();
        let role_row = |help_id: &'static str,
                        icon: IconName,
                        title: SharedString,
                        subtitle: SharedString,
                        help: SharedString,
                        control: AnyElement,
                        cx: &App| {
            h_flex()
                .gap_4()
                .px_4()
                .py_3()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_3()
                        .items_center()
                        .child(
                            div()
                                .size_8()
                                .flex_none()
                                .rounded_lg()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(colors.muted)
                                .border_1()
                                .border_color(colors.border)
                                .child(Icon::new(icon).small().text_color(colors.muted_foreground)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .min_w_0()
                                        .child(
                                            div().text_sm().font_medium().truncate().child(title),
                                        )
                                        .child(help_tip(help_id, help, cx)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .line_height(relative(1.35))
                                        .text_color(colors.muted_foreground)
                                        .child(subtitle),
                                ),
                        ),
                )
                .child(div().flex_none().child(control))
        };

        let clear_fast_view = view.clone();
        let fast_control = h_flex()
            .items_center()
            .gap_1p5()
            .child(div().w_56().child(self.model_picker_with_placeholder(
                "fusion-fast",
                fast_model.clone(),
                tr!("routing.fast_auto"),
                window,
                cx,
                |draft, picked| draft.set("fast_model", json!(picked)),
            )))
            .when(fast_model.is_some(), |row| {
                row.child(
                    Button::new("fusion-fast-auto")
                        .ghost()
                        .small()
                        .label(t!("routing.fast_auto"))
                        .on_click(move |_, _, cx| {
                            Self::update_draft(&clear_fast_view, cx, |draft| {
                                draft.remove("fast_model");
                            });
                        }),
                )
            })
            .into_any_element();

        let root_control = div()
            .w_56()
            .child(self.model_picker(
                "fusion-final",
                final_model.clone(),
                window,
                cx,
                |draft, picked| draft.set("final_model", json!(picked)),
            ))
            .into_any_element();

        let judge_control = div()
            .w_56()
            .child(
                self.model_picker("fusion-judge", judge_model, window, cx, |draft, picked| {
                    draft.set("judge_model", json!(picked))
                }),
            )
            .into_any_element();

        let same_fast_root = fast_model.is_some() && fast_model == final_model;
        let critics_all_root = critique_enabled
            && !critics.is_empty()
            && final_model
                .as_deref()
                .is_some_and(|root| critics.iter().all(|model| model == root));

        let members = self.models.iter().map(|model| {
            let checked = critics.contains(&model.id);
            let is_root = final_model.as_deref() == Some(model.id.as_str());
            let id = model.id.clone();
            let view = view.clone();
            h_flex()
                .min_w_0()
                .px_3()
                .py_2()
                .gap_2()
                .justify_between()
                .items_center()
                .rounded_lg()
                .border_1()
                .when(checked, |tile| {
                    tile.border_color(colors.primary.opacity(0.38))
                        .bg(colors.primary.opacity(0.03))
                })
                .when(!checked, |tile| {
                    tile.border_color(colors.border).bg(colors.background)
                })
                .child(
                    div().flex_1().min_w_0().child(
                        Checkbox::new(ElementId::Name(format!("critic-{}", model.id).into()))
                            .label(self.model_label(&model.id))
                            .checked(checked)
                            .on_change(move |checked, _, cx| {
                                let id = id.clone();
                                let checked = *checked;
                                Self::update_draft(&view, cx, move |draft| {
                                    let mut list = if draft.payload.contains_key("critic_models") {
                                        draft.list("critic_models")
                                    } else {
                                        draft.list("panel_models")
                                    };
                                    list.retain(|model| model != &id);
                                    if checked {
                                        list.push(id);
                                    }
                                    draft.set("critic_models", json!(list));
                                    draft.remove("panel_models");
                                });
                            }),
                    ),
                )
                .when(is_root, |tile| {
                    tile.child(pill(
                        t!("routing.fusion_critics_root_tag"),
                        colors.muted_foreground,
                    ))
                })
        });

        let warn_banner = |text: SharedString| {
            h_flex()
                .mx_4()
                .mb_3()
                .px_3()
                .py_2()
                .gap_2()
                .items_center()
                .rounded_lg()
                .bg(colors.warning.opacity(0.1))
                .border_1()
                .border_color(colors.warning.opacity(0.28))
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .xsmall()
                        .text_color(colors.warning),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .line_height(relative(1.4))
                        .text_color(colors.foreground)
                        .child(text),
                )
        };

        let (critics_badge_label, critics_badge_color) = if critics.is_empty() {
            (tr!("routing.none_selected"), colors.warning)
        } else if !critique_enabled {
            (
                tr!("routing.fusion_node_critics_off"),
                colors.muted_foreground,
            )
        } else {
            (
                tr!("routing.fusion_critics_count", count = critics.len()),
                colors.muted_foreground,
            )
        };
        let critics_header_badge = pill(critics_badge_label, critics_badge_color);

        v_flex()
            .child(role_row(
                "fusion-role-fast",
                IconName::Zap,
                tr!("routing.fast_model"),
                tr!("routing.fast_model_detail"),
                tr!("routing.fast_model_help"),
                fast_control,
                cx,
            ))
            .child(row_divider(cx))
            .child(role_row(
                "fusion-role-root",
                IconName::Brain,
                tr!("routing.final"),
                tr!("routing.final_detail"),
                tr!("routing.final_help"),
                root_control,
                cx,
            ))
            .when(same_fast_root, |body| {
                body.child(warn_banner(tr!("routing.fusion_same_fast_root_warn")))
            })
            .child(row_divider(cx))
            .child(role_row(
                "fusion-role-judge",
                IconName::Gauge,
                tr!("routing.judge"),
                tr!("routing.judge_detail"),
                tr!("routing.judge_help"),
                judge_control,
                cx,
            ))
            .child(row_divider(cx))
            .child(
                v_flex()
                    .gap_2p5()
                    .px_4()
                    .py_3()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_3()
                                    .items_center()
                                    .child(
                                        div()
                                            .size_8()
                                            .flex_none()
                                            .rounded_lg()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .bg(colors.muted)
                                            .border_1()
                                            .border_color(colors.border)
                                            .child(
                                                Icon::new(IconName::Layers)
                                                    .small()
                                                    .text_color(colors.muted_foreground),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_medium()
                                                            .truncate()
                                                            .child(t!("routing.critics")),
                                                    )
                                                    .child(help_tip(
                                                        "fusion-role-critics",
                                                        tr!("routing.critics_help"),
                                                        cx,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .line_height(relative(1.35))
                                                    .text_color(colors.muted_foreground)
                                                    .child(if critique_enabled {
                                                        tr!(
                                                            "routing.critics_detail",
                                                            max = max_critics.max(1)
                                                        )
                                                    } else {
                                                        tr!("routing.fusion_caption_critique_off")
                                                    }),
                                            ),
                                    ),
                            )
                            .child(critics_header_badge),
                    )
                    .child(div().grid().grid_cols(2).gap_2().children(members)),
            )
            .when(critics_all_root, |body| {
                body.child(warn_banner(tr!("routing.fusion_critics_need_peer")))
            })
            .into_any_element()
    }

    fn render_fusion_options(
        &self,
        draft: &Draft,
        critics_count: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity().downgrade();
        let minimum = draft
            .payload
            .get("min_successful")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let timeout = draft
            .payload
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(300_000)
            / 1_000;
        let intermediate = draft
            .payload
            .get("show_intermediate_results")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        v_flex()
            .child(setting_row(
                t!("routing.min_successful"),
                Some(tr!("routing.min_successful_detail")),
                self.number_picker(
                    "fusion-minimum",
                    minimum,
                    (1..=critics_count.max(1) as u64)
                        .map(|value| (value, SharedString::from(value.to_string())))
                        .collect(),
                    cx,
                    |draft, value| draft.set("min_successful", json!(value)),
                ),
                cx,
            ))
            .child(row_divider(cx))
            .child(setting_row(
                t!("routing.timeout"),
                None,
                self.number_picker(
                    "fusion-timeout",
                    timeout,
                    TIMEOUTS_SECONDS
                        .iter()
                        .map(|seconds| (*seconds, tr!("time.seconds", count = seconds)))
                        .collect(),
                    cx,
                    |draft, seconds| draft.set("timeout_ms", json!(seconds * 1_000)),
                ),
                cx,
            ))
            .child(row_divider(cx))
            .child(setting_row(
                t!("routing.intermediate"),
                Some(tr!("routing.intermediate_detail")),
                Switch::new("fusion-intermediate")
                    .checked(intermediate)
                    .on_change(move |value, _, cx| {
                        let value = *value;
                        Self::update_draft(&view, cx, move |draft| {
                            draft.set("show_intermediate_results", json!(value))
                        });
                    }),
                cx,
            ))
            .into_any_element()
    }

    fn render_schedule(
        &self,
        draft: &Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        // Restrained cool-slate tonal steps for inactive slots; active slot
        // takes the single primary accent.
        let inactive_slot_tones = [
            colors.muted_foreground.opacity(0.34),
            colors.muted_foreground.opacity(0.22),
            colors.muted_foreground.opacity(0.44),
        ];
        let slots: Vec<Value> = draft
            .payload
            .get("time_routes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let now = Local::now();
        let now_minute = u64::from(now.hour()) * 60 + u64::from(now.minute());
        let parsed_slots: Vec<(u64, u64, Option<String>)> = slots
            .iter()
            .map(|slot| {
                (
                    slot.get("start_minute")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    slot.get("end_minute")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    slot.get("model").and_then(Value::as_str).map(str::to_owned),
                )
            })
            .collect();
        let active_slot = parsed_slots
            .iter()
            .position(|(start, end, _)| schedule_slot_covers(*start, *end, now_minute));
        let has_overlap = schedule_has_overlap(&parsed_slots);
        let default_model = draft.text("final_model");
        let active_model_label = active_slot
            .and_then(|idx| parsed_slots[idx].2.as_deref())
            .or(default_model.as_deref())
            .map(|id| self.model_label(id))
            .unwrap_or_else(|| tr!("routing.none_selected"));

        let times: Vec<(u64, SharedString)> = (0..DAY_MINUTES / SLOT_STEP_MINUTES)
            .map(|step| step * SLOT_STEP_MINUTES)
            .map(|minute| (minute, SharedString::from(format_minute(minute))))
            .collect();
        let view = cx.entity().downgrade();

        let slot_rows: Vec<AnyElement> = parsed_slots
            .iter()
            .enumerate()
            .map(|(index, (start, end, model))| {
                let start = *start;
                let end = *end;
                let is_active = active_slot == Some(index);
                let is_overnight = start > end;
                let swatch = if is_active {
                    colors.primary
                } else {
                    inactive_slot_tones[index % inactive_slot_tones.len()]
                };
                let edit = move |field: &'static str, value: Value| {
                    move |draft: &mut Draft| {
                        let mut slots: Vec<Value> = draft
                            .payload
                            .get("time_routes")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if let Some(slot) = slots.get_mut(index).and_then(Value::as_object_mut) {
                            slot.insert(field.to_owned(), value);
                        }
                        draft.set("time_routes", Value::Array(slots));
                    }
                };
                let remove_view = view.clone();
                let start_picker = self.number_picker(
                    ElementId::Name(format!("slot-start-{index}").into()),
                    start,
                    times.clone(),
                    cx,
                    move |draft, minute| edit("start_minute", json!(minute))(draft),
                );
                let end_picker = self.number_picker(
                    ElementId::Name(format!("slot-end-{index}").into()),
                    end,
                    times.clone(),
                    cx,
                    move |draft, minute| edit("end_minute", json!(minute))(draft),
                );
                let model_picker = self.model_picker(
                    ElementId::Name(format!("slot-model-{index}").into()),
                    model.clone(),
                    window,
                    cx,
                    move |draft, picked| edit("model", json!(picked))(draft),
                );
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_2p5()
                    .flex_wrap()
                    .items_center()
                    .when(is_active, |row| row.bg(colors.primary.opacity(0.04)))
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_2()
                            .items_center()
                            .child(div().size_2p5().flex_none().rounded_full().bg(swatch))
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_1p5()
                                    .items_center()
                                    .child(start_picker)
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_foreground)
                                            .child("\u{2013}"),
                                    )
                                    .child(end_picker),
                            )
                            .child(
                                Icon::new(IconName::ArrowRight)
                                    .xsmall()
                                    .text_color(colors.muted_foreground),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(180.0))
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(model_picker))
                            .when(is_overnight, |row| {
                                row.child(pill(
                                    t!("routing.schedule_overnight"),
                                    colors.muted_foreground,
                                ))
                            })
                            .when(is_active, |row| {
                                row.child(pill(t!("routing.schedule_live_badge"), colors.success))
                            })
                            .child(
                                Button::new(ElementId::Name(format!("slot-remove-{index}").into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Trash)
                                    .on_click(move |_, _, cx| {
                                        Self::update_draft(&remove_view, cx, |draft| {
                                            let mut slots: Vec<Value> = draft
                                                .payload
                                                .get("time_routes")
                                                .and_then(Value::as_array)
                                                .cloned()
                                                .unwrap_or_default();
                                            if index < slots.len() {
                                                slots.remove(index);
                                            }
                                            draft.set("time_routes", Value::Array(slots));
                                        });
                                    }),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        let default_picker = self.model_picker(
            "schedule-final",
            default_model.clone(),
            window,
            cx,
            |draft, picked| {
                draft.set("judge_model", json!(picked.clone()));
                draft.set("final_model", json!(picked));
            },
        );

        let timeline_segments: Vec<(u64, u64, Hsla)> = parsed_slots
            .iter()
            .enumerate()
            .filter(|(_, (start, end, _))| start != end)
            .map(|(index, (start, end, _))| {
                let is_active = active_slot == Some(index);
                (
                    *start,
                    *end,
                    if is_active {
                        colors.primary
                    } else {
                        inactive_slot_tones[index % inactive_slot_tones.len()]
                    },
                )
            })
            .collect();

        let legend_items = parsed_slots
            .iter()
            .enumerate()
            .map(|(index, (start, end, model))| {
                let is_active = active_slot == Some(index);
                let swatch = if is_active {
                    colors.primary
                } else {
                    inactive_slot_tones[index % inactive_slot_tones.len()]
                };
                let label = model
                    .as_deref()
                    .map(|id| self.model_label(id))
                    .unwrap_or_else(|| tr!("routing.none_selected"));
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_active {
                        colors.primary.opacity(0.45)
                    } else {
                        colors.border
                    })
                    .bg(if is_active {
                        colors.primary.opacity(0.05)
                    } else {
                        colors.background
                    })
                    .child(div().size_2().rounded_full().bg(swatch))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(colors.muted_foreground)
                            .child(format!("{}-{}", format_minute(*start), format_minute(*end))),
                    )
                    .child(div().text_xs().font_medium().child(label))
            });

        let timeline_card = v_flex()
            .rounded_xl()
            .overflow_hidden()
            .border_1()
            .border_color(colors.border)
            .bg(colors.group_box)
            .shadow_xs()
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_3()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(colors.border)
                    .bg(colors.muted.opacity(0.28))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::Clock)
                                    .small()
                                    .text_color(colors.muted_foreground),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t!("routing.schedule_timeline_title")),
                            )
                            .child(pill(
                                tr!("routing.schedule_now", time = format_minute(now_minute)),
                                colors.muted_foreground,
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(status_dot(colors.success))
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(colors.foreground)
                                    .child(tr!(
                                        "routing.schedule_active_now",
                                        model = active_model_label
                                    )),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .relative()
                    .px_4()
                    .py_4()
                    .gap_3()
                    .bg(colors.muted.opacity(0.14))
                    .child(schedule_timeline_canvas(timeline_segments, now_minute, cx))
                    .child(
                        h_flex()
                            .justify_between()
                            .text_size(px(10.5))
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(colors.muted_foreground)
                            .children([
                                "00:00", "03:00", "06:00", "09:00", "12:00", "15:00", "18:00",
                                "21:00", "24:00",
                            ]),
                    )
                    .when(!parsed_slots.is_empty(), |box_| {
                        box_.child(h_flex().gap_2().flex_wrap().children(legend_items))
                    }),
            )
            .when(has_overlap, |card| {
                card.child(
                    h_flex()
                        .px_4()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .border_t_1()
                        .border_color(colors.warning.opacity(0.28))
                        .bg(colors.warning.opacity(0.1))
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .text_color(colors.warning),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors.foreground)
                                .child(t!("routing.schedule_overlap_warn")),
                        ),
                )
            });

        let add_view = view.clone();
        let first = self
            .models
            .first()
            .map(|model| model.id.clone())
            .unwrap_or_default();
        let can_add = parsed_slots.len() < MAX_TIME_SLOTS;

        let mut slots_body = v_flex();
        for (index, row) in slot_rows.into_iter().enumerate() {
            if index > 0 {
                slots_body = slots_body.child(row_divider(cx));
            }
            slots_body = slots_body.child(row);
        }
        if !parsed_slots.is_empty() {
            slots_body = slots_body.child(row_divider(cx));
        }
        slots_body = slots_body
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .when(active_slot.is_none(), |row| {
                        row.bg(colors.primary.opacity(0.04))
                    })
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2p5()
                            .items_center()
                            .child(
                                div()
                                    .size_2p5()
                                    .flex_none()
                                    .rounded_full()
                                    .bg(colors.muted_foreground.opacity(0.45)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_medium()
                                                    .child(t!("routing.otherwise")),
                                            )
                                            .when(active_slot.is_none(), |line| {
                                                line.child(pill(
                                                    t!("routing.schedule_live_badge"),
                                                    colors.success,
                                                ))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_foreground)
                                            .child(t!("routing.schedule_default_detail")),
                                    ),
                            ),
                    )
                    .child(div().w_56().flex_none().child(default_picker)),
            )
            .child(row_divider(cx))
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("add-slot")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .label(t!("routing.add_slot"))
                            .disabled(!can_add)
                            .on_click(move |_, _, cx| {
                                let first = first.clone();
                                Self::update_draft(&add_view, cx, move |draft| {
                                    let mut slots: Vec<Value> = draft
                                        .payload
                                        .get("time_routes")
                                        .and_then(Value::as_array)
                                        .cloned()
                                        .unwrap_or_default();
                                    slots.push(
                                        json!({ "start_minute": 0, "end_minute": 6 * 60, "model": first }),
                                    );
                                    draft.set("time_routes", Value::Array(slots));
                                });
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(colors.muted_foreground)
                            .child(tr!("routing.schedule_limit", count = parsed_slots.len())),
                    ),
            );

        v_flex()
            .gap_5()
            .child(timeline_card)
            .child(section(
                t!("routing.slots"),
                Some(tr!("routing.slots_detail")),
                slots_body,
                cx,
            ))
            .into_any_element()
    }

    fn render_editor(
        &self,
        draft: &Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors;
        let kind = draft.kind;
        let title = draft.replace_model.as_deref().map_or_else(
            || tr!("routing.new_kind", kind = kind.title()),
            |model| self.model_label(model),
        );
        let body = match kind {
            Kind::Failover => self.render_failover(draft, window, cx),
            Kind::Fusion => self.render_fusion(draft, window, cx),
            Kind::Schedule => self.render_schedule(draft, window, cx),
        };
        let header_badge = match kind {
            Kind::Fusion => match draft.text("effort").as_deref().unwrap_or("high") {
                "standard" => tr!("routing.effort_standard"),
                "max" => tr!("routing.effort_max"),
                _ => tr!("routing.effort_high"),
            },
            Kind::Schedule | Kind::Failover => kind.title(),
        };
        v_flex()
            .w_full()
            .max_w(gpui_kit::rems(52.0))
            .gap_5()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .size_10()
                            .rounded_lg()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(colors.muted)
                            .border_1()
                            .border_color(colors.border)
                            .child(Icon::new(kind.icon()).text_color(colors.foreground)),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(div().text_lg().font_semibold().truncate().child(title))
                            .child(pill(header_badge, colors.muted_foreground)),
                    ),
            )
            .when(
                kind != Kind::Failover || draft.payload.contains_key("id"),
                |editor| {
                    editor.child(
                        h_flex()
                            .gap_3()
                            .child(div().text_sm().w_24().child(t!("routing.name")))
                            .child(div().w_72().child(Input::new(&self.name).small())),
                    )
                },
            )
            .child(body)
    }
}

impl Render for RoutingPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let Some(routes) = self.routes.clone() else {
            return match self.error.clone() {
                Some(error) => placeholder(
                    IconName::TriangleAlert,
                    t!("routing.load_failed"),
                    Some(error),
                    None,
                    cx,
                )
                .into_any_element(),
                None => placeholder(
                    IconName::LoaderCircle,
                    t!("routing.loading"),
                    None,
                    None,
                    cx,
                )
                .into_any_element(),
            };
        };
        let editor = match &self.draft {
            Some(draft) => self.render_editor(draft, window, cx).into_any_element(),
            None if self.models.is_empty() => placeholder(
                IconName::Route,
                t!("routing.no_models"),
                Some(tr!("routing.no_models_detail")),
                None,
                cx,
            )
            .into_any_element(),
            None => {
                // The start page: one card per route type, each showing how
                // the route sends a request and creating a draft on click.
                let cards = [
                    (
                        Kind::Fusion,
                        tr!("routing.kind.fusion_detail"),
                        [
                            tr!("routing.flow.single"),
                            tr!("routing.flow.cascade"),
                            tr!("routing.flow.critique"),
                        ],
                    ),
                    (
                        Kind::Schedule,
                        tr!("routing.kind.schedule_detail"),
                        [
                            tr!("routing.flow.clock"),
                            tr!("routing.flow.slot_model"),
                            tr!("routing.flow.default_model"),
                        ],
                    ),
                    (
                        Kind::Failover,
                        tr!("routing.kind.failover_detail"),
                        [
                            tr!("routing.flow.source"),
                            tr!("routing.flow.backup_1"),
                            tr!("routing.flow.backup_2"),
                        ],
                    ),
                ]
                .into_iter()
                .map(|(kind, detail, steps)| {
                    let chain = steps.into_iter().enumerate().fold(
                        h_flex().gap_1().flex_wrap().items_center(),
                        |chain, (index, step)| {
                            chain
                                .when(index > 0, |chain| {
                                    chain.child(
                                        Icon::new(IconName::ChevronRight)
                                            .xsmall()
                                            .text_color(colors.muted_foreground.opacity(0.55)),
                                    )
                                })
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_md()
                                        .bg(colors.muted)
                                        .text_size(px(11.0))
                                        .font_medium()
                                        .text_color(colors.muted_foreground)
                                        .child(step),
                                )
                        },
                    );
                    v_flex()
                        .id(ElementId::Name(format!("route-kind-{}", kind.id()).into()))
                        .justify_between()
                        .gap_4()
                        .p_5()
                        .rounded_xl()
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.group_box)
                        .shadow_xs()
                        .cursor_pointer()
                        .hover(|style| style.border_color(colors.primary.opacity(0.45)).shadow_sm())
                        .on_click(
                            cx.listener(move |page, _, window, cx| page.create(kind, window, cx)),
                        )
                        .child(
                            v_flex()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size_10()
                                        .rounded_lg()
                                        .bg(colors.muted)
                                        .border_1()
                                        .border_color(colors.border)
                                        .child(
                                            Icon::new(kind.icon()).text_color(colors.foreground),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(div().text_sm().font_semibold().child(kind.title()))
                                        .child(
                                            div()
                                                .text_xs()
                                                .line_height(relative(1.45))
                                                .text_color(colors.muted_foreground)
                                                .child(detail),
                                        ),
                                )
                                .child(chain),
                        )
                        .child(
                            h_flex()
                                .pt_2()
                                .border_t_1()
                                .border_color(colors.border)
                                .justify_between()
                                .items_center()
                                .text_xs()
                                .font_medium()
                                .text_color(colors.foreground)
                                .child(t!("routing.gallery.create"))
                                .child(
                                    Icon::new(IconName::ArrowRight)
                                        .xsmall()
                                        .text_color(colors.muted_foreground),
                                ),
                        )
                });
                v_flex()
                    .w_full()
                    .max_w(gpui_kit::rems(56.0))
                    .gap_5()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_semibold()
                                    .child(t!("routing.gallery.title")),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(colors.muted_foreground)
                                    .child(t!("routing.gallery.subtitle")),
                            ),
                    )
                    .child(div().grid().grid_cols(3).gap_4().children(cards))
                    .into_any_element()
            }
        };
        let dirty = self.draft.as_ref().is_some_and(|draft| draft.dirty);
        h_flex()
            .size_full()
            .child(self.render_list(&routes, cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div()
                            .id("route-editor")
                            .size_full()
                            .overflow_y_scroll()
                            .px_6()
                            .pt_5()
                            .pb_24()
                            .child(editor),
                    )
                    .when(dirty, |pane| {
                        pane.child(
                            h_flex()
                                .absolute()
                                .bottom_6()
                                .left_0()
                                .right_0()
                                .justify_center()
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .pl_4()
                                        .pr_2()
                                        .py_2()
                                        .rounded_xl()
                                        .bg(colors.popover)
                                        .border_1()
                                        .border_color(colors.border)
                                        .shadow_lg()
                                        .child(div().text_sm().child(t!("routing.unsaved")))
                                        .child(
                                            Button::new("discard-route")
                                                .ghost()
                                                .small()
                                                .label(t!("common.discard"))
                                                .on_click(cx.listener(|page, _, _, cx| {
                                                    page.draft = None;
                                                    page.selected = None;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("save-route")
                                                .primary()
                                                .small()
                                                .label(t!("routing.save"))
                                                .loading(is_busy(cx))
                                                .disabled(is_busy(cx))
                                                .on_click(
                                                    cx.listener(|page, _, _, cx| page.save(cx)),
                                                ),
                                        ),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}

// Failover topology geometry: entry model card on the left; branches fan out
// to the success leaf, each fallback in order, and the optional add leaf.
const MAP_PAD: f32 = 16.0;
const ROOT_WIDTH: f32 = 228.0;
const ROOT_HEIGHT: f32 = 72.0;
const BRANCH_GAP: f32 = 84.0;
const CHILD_LEFT: f32 = MAP_PAD + ROOT_WIDTH + BRANCH_GAP;
const CHILD_WIDTH: f32 = 344.0;
const NODE_HEIGHT: f32 = 44.0;
const CHILD_GAP: f32 = 14.0;
const MAP_TOP: f32 = 20.0;
const MAP_MIN_WIDTH: f32 = CHILD_LEFT + CHILD_WIDTH + MAP_PAD;
/// One request travels a single-hop branch per cycle.
const FLOW_CYCLE: Duration = Duration::from_millis(1900);
/// Multi-hop Fusion cascade / critique cycle.
const FUSION_MULTI_CYCLE: Duration = Duration::from_millis(2400);
/// Closely-spaced tapered comet beads drawn behind the travelling packet.
const WAKE_BEADS: usize = 10;

#[derive(Clone, Copy, PartialEq)]
enum PathCacheKey {
    Failover {
        children: usize,
        can_add: bool,
        simulating: bool,
        active: Hsla,
        idle: Hsla,
    },
    Fusion {
        preview: FusionPreview,
        critique_enabled: bool,
        primary: Hsla,
        idle: Hsla,
    },
}

/// Pre-tessellated vector strokes cached across animation frames so the GPU
/// never re-runs CPU Bezier tessellation while a signal comet animates.
struct CachedPathLayer {
    bounds: Bounds<Pixels>,
    key: PathCacheKey,
    paths: Vec<(Path, Hsla)>,
}

type PathCache = Rc<RefCell<Option<CachedPathLayer>>>;

fn child_top(index: usize) -> f32 {
    MAP_TOP + index as f32 * (NODE_HEIGHT + CHILD_GAP)
}

fn map_height(children: usize) -> f32 {
    (child_top(children) - CHILD_GAP + MAP_TOP).max(ROOT_HEIGHT + MAP_TOP * 2.0)
}

/// The root sits level with the middle of its children.
fn root_top(children: usize) -> f32 {
    (child_top(0) + child_top(children.saturating_sub(1))) / 2.0
}

/// A cubic Bezier branch between two node edges.
#[derive(Clone, Copy)]
struct Curve {
    from: Point<Pixels>,
    control_a: Point<Pixels>,
    control_b: Point<Pixels>,
    to: Point<Pixels>,
}

impl Curve {
    /// A horizontal S-curve, leaving and entering its nodes level.
    fn level(from: Point<Pixels>, to: Point<Pixels>) -> Self {
        let pull = (to.x - from.x) * 0.55;
        Self {
            from,
            control_a: point(from.x + pull, from.y),
            control_b: point(to.x - pull, to.y),
            to,
        }
    }

    fn at(&self, t: f32) -> Point<Pixels> {
        let inverse = 1.0 - t;
        let weights = [
            inverse * inverse * inverse,
            3.0 * inverse * inverse * t,
            3.0 * inverse * t * t,
            t * t * t,
        ];
        let points = [self.from, self.control_a, self.control_b, self.to];
        let mix = |axis: fn(&Point<Pixels>) -> f32| {
            px(points
                .iter()
                .zip(weights)
                .map(|(point, weight)| axis(point) * weight)
                .sum())
        };
        point(
            mix(|point| f32::from(point.x)),
            mix(|point| f32::from(point.y)),
        )
    }

    fn build_stroke(&self, width: f32, dashed: bool) -> Option<Path> {
        let mut path = PathBuilder::stroke(px(width));
        if dashed {
            path = path.dash_array(&[px(3.5), px(4.0)]);
        }
        path.move_to(self.from);
        path.cubic_bezier_to(self.to, self.control_a, self.control_b);
        path.build().ok()
    }
}

fn build_arrow(tip: Point<Pixels>, dir_x: f32, dir_y: f32) -> Option<Path> {
    let len = 5.5;
    let wing = 3.5;
    let bx = f32::from(tip.x) - dir_x * len;
    let by = f32::from(tip.y) - dir_y * len;
    let nx = -dir_y * wing;
    let ny = dir_x * wing;
    let mut path = PathBuilder::stroke(px(1.5));
    path.move_to(point(px(bx + nx), px(by + ny)));
    path.line_to(tip);
    path.line_to(point(px(bx - nx), px(by - ny)));
    path.build().ok()
}

/// Gentle continuous easing for multi-hop comets so motion glides cleanly
/// through every handoff instead of stalling at sub-pixel speed.
fn smooth_hop(t: f32) -> f32 {
    let smooth = t * t * (3.0 - 2.0 * t);
    0.45 * t + 0.55 * smooth
}

/// Paints a silky luminous comet pulse along a curve using pure GPU quads.
#[allow(clippy::too_many_arguments)]
fn paint_comet(
    curve: Curve,
    cycle: f32,
    start: f32,
    end: f32,
    multi_hop: bool,
    accent: Hsla,
    head_core: Hsla,
    window: &mut Window,
) {
    let span = (end - start).max(0.01);
    let step = if multi_hop { 0.009 } else { 0.011 };
    let ease_single = theme::curve((0.35, 0.0, 0.25, 1.0));
    for bead in (0..WAKE_BEADS).rev() {
        let local = (cycle - start - bead as f32 * step) / span;
        if !(0.0..1.0).contains(&local) {
            continue;
        }
        let eased = if multi_hop {
            smooth_hop(local)
        } else {
            ease_single(local)
        };
        let center = curve.at(eased);
        let fade = 1.0 - bead as f32 / WAKE_BEADS as f32;
        if bead == 0 {
            let halo = 6.5;
            window.paint_quad(
                fill(
                    Bounds::centered_at(center, size(px(halo * 2.0), px(halo * 2.0))),
                    accent.opacity(0.24),
                )
                .corner_radii(px(halo)),
            );
            let core = 3.2;
            window.paint_quad(
                fill(
                    Bounds::centered_at(center, size(px(core * 2.0), px(core * 2.0))),
                    head_core,
                )
                .corner_radii(px(core)),
            );
        } else {
            let radius = 2.4 * fade + 0.6;
            window.paint_quad(
                fill(
                    Bounds::centered_at(center, size(px(radius * 2.0), px(radius * 2.0))),
                    accent.opacity(0.55 * fade * fade),
                )
                .corner_radii(px(radius)),
            );
        }
    }
}

/// Lightweight 32 px precision hairline grid (~25 GPU quads total vs 800+ dots).
fn precision_grid(cx: &App) -> impl IntoElement {
    let line_color = cx.theme().colors.border.opacity(0.42);
    div().absolute().inset_0().child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let step = 32.0_f32;
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);
                let mut x = step;
                while x < width {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.origin.x + px(x), bounds.origin.y),
                            size(px(1.0), bounds.size.height),
                        ),
                        line_color,
                    ));
                    x += step;
                }
                let mut y = step;
                while y < height {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.origin.x, bounds.origin.y + px(y)),
                            size(bounds.size.width, px(1.0)),
                        ),
                        line_color,
                    ));
                    y += step;
                }
            },
        )
        .size_full(),
    )
}

/// Failover branches with cached vector strokes and a silky travelling comet.
fn map_branches(
    children: usize,
    can_add: bool,
    simulating: bool,
    cache: PathCache,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors;
    let idle = colors.muted_foreground.opacity(0.3);
    let active = colors.primary;
    let key = PathCacheKey::Failover {
        children,
        can_add,
        simulating,
        active,
        idle,
    };
    let render_branches = move |layer: gpui_kit::Div, cycle: f32| {
        let cache = cache.clone();
        let breath = 0.5 - 0.5 * (cycle * std::f32::consts::TAU).cos();
        layer.child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let at =
                        |x: f32, y: f32| point(bounds.origin.x + px(x), bounds.origin.y + px(y));
                    let root = at(MAP_PAD + ROOT_WIDTH, root_top(children) + NODE_HEIGHT / 2.0);
                    let lit = usize::from(simulating && children > 1 + usize::from(can_add));
                    let lit_branch =
                        Curve::level(root, at(CHILD_LEFT, child_top(lit) + NODE_HEIGHT / 2.0));

                    {
                        let mut slot = cache.borrow_mut();
                        let stale = slot
                            .as_ref()
                            .is_none_or(|cached| cached.bounds != bounds || cached.key != key);
                        if stale {
                            let mut paths = Vec::with_capacity(children * 2 + 2);
                            for index in 0..children {
                                let branch = Curve::level(
                                    root,
                                    at(CHILD_LEFT, child_top(index) + NODE_HEIGHT / 2.0),
                                );
                                if index == lit {
                                    continue;
                                }
                                let dashed = can_add && index == children - 1;
                                if let Some(path) = branch.build_stroke(1.25, dashed) {
                                    paths.push((path, idle));
                                }
                                if !dashed && let Some(arrow) = build_arrow(branch.to, 1.0, 0.0) {
                                    paths.push((arrow, idle));
                                }
                            }
                            if let Some(glow) = lit_branch.build_stroke(6.0, false) {
                                paths.push((glow, active.opacity(0.12)));
                            }
                            if let Some(stroke) = lit_branch.build_stroke(1.75, false) {
                                paths.push((stroke, active.opacity(0.82)));
                            }
                            if let Some(arrow) = build_arrow(lit_branch.to, 1.0, 0.0) {
                                paths.push((arrow, active.opacity(0.95)));
                            }
                            *slot = Some(CachedPathLayer { bounds, key, paths });
                        }
                        if let Some(cached) = slot.as_ref() {
                            for (path, color) in &cached.paths {
                                window.paint_path(path.clone(), *color);
                            }
                        }
                    }

                    paint_comet(
                        lit_branch,
                        cycle,
                        0.0,
                        0.76,
                        false,
                        active,
                        colors.popover_foreground,
                        window,
                    );

                    // Breathing root port dot (2 GPU quads, zero tessellation).
                    let halo = 5.5 + 1.5 * breath;
                    window.paint_quad(
                        fill(
                            Bounds::centered_at(root, size(px(halo * 2.0), px(halo * 2.0))),
                            active.opacity(0.18 + 0.14 * breath),
                        )
                        .corner_radii(px(halo)),
                    );
                    window.paint_quad(
                        fill(Bounds::centered_at(root, size(px(6.0), px(6.0))), active)
                            .corner_radii(px(3.0)),
                    );
                },
            )
            .size_full(),
        )
    };
    let layer = div().absolute().inset_0();
    if cx.reduce_motion() {
        render_branches(layer, 1.0).into_any_element()
    } else {
        layer
            .with_animation(
                ElementId::Name(format!("failover-map-{simulating}-{children}").into()),
                Animation::new(FLOW_CYCLE).repeat(),
                render_branches,
            )
            .into_any_element()
    }
}

// Adaptive Fusion topology geometry: central zero-LLM router on the left,
// Fast/Root primary tracks in the middle, and Judge/Critics read-only sidecars
// on the right with a clean gutter for Cascade escalation.
const FUSION_MAP_WIDTH: f32 = 696.0;
const FUSION_MAP_HEIGHT: f32 = 272.0;
const FUSION_ROUTER_LEFT: f32 = 16.0;
const FUSION_ROUTER_TOP: f32 = 78.0;
const FUSION_ROUTER_W: f32 = 154.0;
const FUSION_ROUTER_H: f32 = 116.0;
const FUSION_COL2_LEFT: f32 = 238.0;
const FUSION_COL2_W: f32 = 198.0;
const FUSION_COL3_LEFT: f32 = 500.0;
const FUSION_COL3_W: f32 = 180.0;
const FUSION_TOP_ROW: f32 = 20.0;
const FUSION_BOT_ROW: f32 = 160.0;
const FUSION_NODE_H: f32 = 92.0;
const FUSION_GUTTER_Y: f32 = 136.0;
const FUSION_CRITIQUE_OUT_Y: f32 = 192.0;
const FUSION_CRITIQUE_IN_Y: f32 = 220.0;

fn fusion_map_curves(
    preview: FusionPreview,
    critique_enabled: bool,
    cache: PathCache,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors;
    let idle = colors.muted_foreground.opacity(0.28);
    let multi_hop = matches!(preview, FusionPreview::Cascade)
        || (preview == FusionPreview::Critique && critique_enabled);
    let cycle_duration = if multi_hop {
        FUSION_MULTI_CYCLE
    } else {
        FLOW_CYCLE
    };
    let key = PathCacheKey::Fusion {
        preview,
        critique_enabled,
        primary: colors.primary,
        idle,
    };
    let render_layer = move |layer: gpui_kit::Div, cycle: f32| {
        let cache = cache.clone();
        let breath = 0.5 - 0.5 * (cycle * std::f32::consts::TAU).cos();
        layer.child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let at =
                        |x: f32, y: f32| point(bounds.origin.x + px(x), bounds.origin.y + px(y));

                    let router_right = FUSION_ROUTER_LEFT + FUSION_ROUTER_W;
                    let col2_right = FUSION_COL2_LEFT + FUSION_COL2_W;
                    let top_mid_y = FUSION_TOP_ROW + FUSION_NODE_H / 2.0;
                    let bot_mid_y = FUSION_BOT_ROW + FUSION_NODE_H / 2.0;

                    let c_router_fast = Curve::level(
                        at(router_right, FUSION_ROUTER_TOP + 36.0),
                        at(FUSION_COL2_LEFT, top_mid_y),
                    );
                    let c_router_root = Curve::level(
                        at(router_right, FUSION_ROUTER_TOP + FUSION_ROUTER_H - 36.0),
                        at(FUSION_COL2_LEFT, bot_mid_y),
                    );
                    let c_fast_judge =
                        Curve::level(at(col2_right, top_mid_y), at(FUSION_COL3_LEFT, top_mid_y));
                    let c_judge_root = Curve {
                        from: at(FUSION_COL3_LEFT + 54.0, FUSION_TOP_ROW + FUSION_NODE_H),
                        control_a: at(FUSION_COL3_LEFT + 54.0, FUSION_GUTTER_Y),
                        control_b: at(FUSION_COL2_LEFT + FUSION_COL2_W - 52.0, FUSION_GUTTER_Y),
                        to: at(FUSION_COL2_LEFT + FUSION_COL2_W - 52.0, FUSION_BOT_ROW),
                    };
                    let c_root_critics = Curve {
                        from: at(col2_right, FUSION_CRITIQUE_OUT_Y),
                        control_a: at(col2_right + 20.0, FUSION_CRITIQUE_OUT_Y - 10.0),
                        control_b: at(FUSION_COL3_LEFT - 20.0, FUSION_CRITIQUE_OUT_Y - 10.0),
                        to: at(FUSION_COL3_LEFT, FUSION_CRITIQUE_OUT_Y),
                    };
                    let c_critics_root = Curve {
                        from: at(FUSION_COL3_LEFT, FUSION_CRITIQUE_IN_Y),
                        control_a: at(FUSION_COL3_LEFT - 20.0, FUSION_CRITIQUE_IN_Y + 10.0),
                        control_b: at(col2_right + 20.0, FUSION_CRITIQUE_IN_Y + 10.0),
                        to: at(col2_right, FUSION_CRITIQUE_IN_Y),
                    };

                    #[derive(Clone, Copy)]
                    struct ActiveHop {
                        curve: Curve,
                        dir: (f32, f32),
                        accent: Hsla,
                        start: f32,
                        end: f32,
                    }

                    let hop_slots: [Option<ActiveHop>; 3] = match preview {
                        FusionPreview::Single => [
                            Some(ActiveHop {
                                curve: c_router_fast,
                                dir: (1.0, 0.0),
                                accent: colors.primary,
                                start: 0.0,
                                end: 0.76,
                            }),
                            None,
                            None,
                        ],
                        FusionPreview::Cascade => [
                            Some(ActiveHop {
                                curve: c_router_fast,
                                dir: (1.0, 0.0),
                                accent: colors.primary,
                                start: 0.0,
                                end: 0.30,
                            }),
                            Some(ActiveHop {
                                curve: c_fast_judge,
                                dir: (1.0, 0.0),
                                accent: colors.primary,
                                start: 0.31,
                                end: 0.61,
                            }),
                            Some(ActiveHop {
                                curve: c_judge_root,
                                dir: (0.0, 1.0),
                                accent: colors.primary,
                                start: 0.62,
                                end: 0.96,
                            }),
                        ],
                        FusionPreview::Critique if critique_enabled => [
                            Some(ActiveHop {
                                curve: c_router_root,
                                dir: (1.0, 0.0),
                                accent: colors.primary,
                                start: 0.0,
                                end: 0.30,
                            }),
                            Some(ActiveHop {
                                curve: c_root_critics,
                                dir: (1.0, 0.0),
                                accent: colors.primary,
                                start: 0.31,
                                end: 0.61,
                            }),
                            Some(ActiveHop {
                                curve: c_critics_root,
                                dir: (-1.0, 0.0),
                                accent: colors.primary,
                                start: 0.62,
                                end: 0.96,
                            }),
                        ],
                        FusionPreview::Critique => [
                            Some(ActiveHop {
                                curve: c_router_root,
                                dir: (1.0, 0.0),
                                accent: colors.primary,
                                start: 0.0,
                                end: 0.76,
                            }),
                            None,
                            None,
                        ],
                    };
                    let active_hops = hop_slots.into_iter().flatten();

                    // Build & cache all vector paths ONCE per layout/state so
                    // animation frames do zero CPU Bezier tessellation.
                    {
                        let mut slot = cache.borrow_mut();
                        let stale = slot
                            .as_ref()
                            .is_none_or(|cached| cached.bounds != bounds || cached.key != key);
                        if stale {
                            let mut paths = Vec::with_capacity(24);
                            let all_edges: [(Curve, (f32, f32), bool); 6] = [
                                (c_router_fast, (1.0, 0.0), false),
                                (c_router_root, (1.0, 0.0), false),
                                (c_fast_judge, (1.0, 0.0), false),
                                (c_judge_root, (0.0, 1.0), true),
                                (c_root_critics, (1.0, 0.0), !critique_enabled),
                                (c_critics_root, (-1.0, 0.0), !critique_enabled),
                            ];
                            for (curve, (dx, dy), dashed) in all_edges {
                                if let Some(path) = curve.build_stroke(1.25, dashed) {
                                    paths.push((path, idle));
                                }
                                if let Some(arrow) = build_arrow(curve.to, dx, dy) {
                                    paths.push((arrow, idle));
                                }
                            }
                            for hop in active_hops.clone() {
                                if let Some(glow) = hop.curve.build_stroke(6.0, false) {
                                    paths.push((glow, hop.accent.opacity(0.11)));
                                }
                                if let Some(stroke) = hop.curve.build_stroke(1.75, false) {
                                    paths.push((stroke, hop.accent.opacity(0.82)));
                                }
                                if let Some(arrow) = build_arrow(hop.curve.to, hop.dir.0, hop.dir.1)
                                {
                                    paths.push((arrow, hop.accent.opacity(0.95)));
                                }
                            }
                            *slot = Some(CachedPathLayer { bounds, key, paths });
                        }
                        if let Some(cached) = slot.as_ref() {
                            for (path, color) in &cached.paths {
                                window.paint_path(path.clone(), *color);
                            }
                        }
                    }

                    // Dynamic GPU-only overlay: anchor dots + silky comets.
                    for (index, hop) in active_hops.enumerate() {
                        if index == 0 {
                            let halo = 5.0 + 1.4 * breath;
                            window.paint_quad(
                                fill(
                                    Bounds::centered_at(
                                        hop.curve.from,
                                        size(px(halo * 2.0), px(halo * 2.0)),
                                    ),
                                    hop.accent.opacity(0.18 + 0.14 * breath),
                                )
                                .corner_radii(px(halo)),
                            );
                        }
                        window.paint_quad(
                            fill(
                                Bounds::centered_at(hop.curve.from, size(px(5.5), px(5.5))),
                                hop.accent,
                            )
                            .corner_radii(px(2.75)),
                        );
                        paint_comet(
                            hop.curve,
                            cycle,
                            hop.start,
                            hop.end,
                            multi_hop,
                            hop.accent,
                            colors.popover_foreground,
                            window,
                        );
                    }
                },
            )
            .size_full(),
        )
    };
    let layer = div().absolute().inset_0();
    if cx.reduce_motion() {
        render_layer(layer, 1.0).into_any_element()
    } else {
        layer
            .with_animation(
                ElementId::Name(format!("fusion-map-{}-{critique_enabled}", preview.key()).into()),
                Animation::new(cycle_duration).repeat(),
                render_layer,
            )
            .into_any_element()
    }
}

fn schedule_slot_covers(start: u64, end: u64, minute: u64) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        minute >= start && minute < end
    } else {
        minute >= start || minute < end
    }
}

fn schedule_has_overlap(slots: &[(u64, u64, Option<String>)]) -> bool {
    let mut covered = [false; DAY_MINUTES as usize];
    for &(start, end, _) in slots {
        if start == end {
            continue;
        }
        let s = (start as usize).min(DAY_MINUTES as usize);
        let e = (end as usize).min(DAY_MINUTES as usize);
        let ranges = if s < e {
            [(s, e), (0, 0)]
        } else {
            [(s, DAY_MINUTES as usize), (0, e)]
        };
        for (from, to) in ranges {
            for slot in &mut covered[from..to] {
                if *slot {
                    return true;
                }
                *slot = true;
            }
        }
    }
    false
}

/// 24-hour Schedule timeline bar with distinct slot segments and live local-time needle.
fn schedule_timeline_canvas(
    segments: Vec<(u64, u64, Hsla)>,
    now_minute: u64,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors;
    let track_bg = colors.muted;
    let tick_color = colors.border;
    let needle_color = colors.foreground;
    div().w_full().h(px(34.0)).child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let width = f32::from(bounds.size.width).max(1.0);
                let bar_y = bounds.origin.y + px(8.0);
                let bar_h = px(18.0);

                // Base 24h track representing the default fallback model.
                window.paint_quad(
                    fill(
                        Bounds::new(
                            point(bounds.origin.x, bar_y),
                            size(bounds.size.width, bar_h),
                        ),
                        track_bg,
                    )
                    .corner_radii(px(6.0)),
                );

                // Subtle 3-hour reference ticks across the track.
                for hour in (3..24).step_by(3) {
                    let tx = bounds.origin.x + px((hour as f32 / 24.0) * width);
                    window.paint_quad(fill(
                        Bounds::new(point(tx, bar_y), size(px(1.0), bar_h)),
                        tick_color,
                    ));
                }

                // Slot tonal segments (splitting cross-midnight slots cleanly).
                for (start, end, color) in &segments {
                    let pieces = if start < end {
                        [(*start, *end), (0, 0)]
                    } else {
                        [(*start, DAY_MINUTES), (0, *end)]
                    };
                    for (from, to) in pieces {
                        if from >= to {
                            continue;
                        }
                        let x0 = (from as f32 / DAY_MINUTES as f32) * width;
                        let seg_w = ((to - from) as f32 / DAY_MINUTES as f32) * width;
                        let fill_color = *color;
                        window.paint_quad(
                            fill(
                                Bounds::new(
                                    point(bounds.origin.x + px(x0 + 1.0), bar_y + px(2.0)),
                                    size(px((seg_w - 2.0).max(2.0)), bar_h - px(4.0)),
                                ),
                                fill_color,
                            )
                            .corner_radii(px(4.0)),
                        );
                    }
                }

                // Live local-time needle + beacon dot.
                let now_x = bounds.origin.x + px((now_minute as f32 / DAY_MINUTES as f32) * width);
                window.paint_quad(
                    fill(
                        Bounds::new(
                            point(now_x - px(1.0), bounds.origin.y + px(4.0)),
                            size(px(2.0), px(26.0)),
                        ),
                        needle_color,
                    )
                    .corner_radii(px(1.0)),
                );
                window.paint_quad(
                    fill(
                        Bounds::centered_at(
                            point(now_x, bounds.origin.y + px(4.0)),
                            size(px(7.0), px(7.0)),
                        ),
                        colors.success,
                    )
                    .corner_radii(px(3.5)),
                );
            },
        )
        .size_full(),
    )
}
