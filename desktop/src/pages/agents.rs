//! Agents page: detected coding agents and whether Mixin manages them.

use std::collections::HashMap;
use std::sync::OnceLock;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, prelude::FluentBuilder as _,
};
use rust_i18n::t;
use serde::Deserialize;

use super::connection::choice_button;
use super::{is_busy, placeholder, run_change};
use crate::store::{Change, Store, query};
use crate::tr;
use crate::widgets::{help_tip, logo_tile, page_header, row_divider, setting_row, status_dot};

#[derive(Clone, Debug, Default, Deserialize)]
struct AgentList {
    agents: Vec<Agent>,
}

#[derive(Deserialize)]
struct AgentVersions {
    agents: Vec<AgentVersionEntry>,
}

#[derive(Deserialize)]
struct AgentVersionEntry {
    id: String,
    cli: AgentVersion,
}

enum AgentRead {
    List(AgentList),
    Versions(AgentVersions),
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Agent {
    id: String,
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    icon: Option<String>,
    detected: bool,
    #[serde(default)]
    cli: AgentVersion,
    integration: Integration,
}

impl Agent {
    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.name.to_lowercase().contains(query)
            || self.id.to_lowercase().contains(query)
            || self
                .aliases
                .iter()
                .any(|alias| alias.to_lowercase().contains(query))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AgentVersion {
    #[serde(default)]
    version: Option<String>,
    path: Option<String>,
    command: Option<String>,
    #[serde(default)]
    app_version: Option<String>,
    #[serde(default)]
    latest: Option<String>,
    #[serde(default)]
    update: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Integration {
    state: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

impl Integration {
    fn connected(&self) -> bool {
        matches!(
            self.state.as_str(),
            "managed" | "drift" | "pending" | "pending_removal"
        )
    }

    fn label(&self, agent_id: &str) -> SharedString {
        let state = match self.state.as_str() {
            "managed" if self.mode.as_deref() == Some("native_models") => {
                t!("agents.state.native_managed")
            }
            "managed" if agent_id == "codex" => t!("agents.codex_configured"),
            "managed" => t!("agents.state.managed"),
            "unmanaged" => t!("agents.state.unmanaged"),
            "drift" => t!("agents.state.drift"),
            "error" => t!("agents.state.error"),
            "unsupported" => t!("agents.state.unsupported"),
            "pending" => t!("agents.state.pending"),
            "pending_removal" => t!("agents.state.pending_removal"),
            other => t!("agents.state.unknown", state = other),
        };
        // Drift can carry the previous Codex mode from a recovery record.
        let active_codex = agent_id == "codex" && self.state == "managed";
        let mode = match self.mode.as_deref() {
            Some("codex_oauth_proxy") if active_codex => Some(t!("agents.codex_mode_official")),
            Some("custom_only") if active_codex => Some(t!("agents.codex_mode_custom")),
            Some("native_credentials") => Some(t!("agents.mode.native_credentials")),
            Some("native_runtime") => Some(t!("agents.mode.native_runtime")),
            Some("native_app") => Some(t!("agents.mode.native_app")),
            Some("orchestrator") => Some(t!("agents.mode.orchestrator")),
            Some("confirmed_import") => Some(t!("agents.mode.confirmed_import")),
            _ => None,
        };
        match mode {
            Some(mode) => format!("{state} · {mode}").into(),
            None => state.into(),
        }
    }
}

#[derive(Deserialize)]
struct AgentArtwork {
    file: String,
    template: bool,
}

fn artwork() -> &'static HashMap<String, AgentArtwork> {
    static ARTWORK: OnceLock<HashMap<String, AgentArtwork>> = OnceLock::new();
    ARTWORK.get_or_init(|| {
        serde_json::from_str(include_str!("../../assets/agents/manifest.json"))
            .inspect_err(|error| eprintln!("cannot load the agent artwork manifest: {error}"))
            .unwrap_or_default()
    })
}

fn agent_logo(id: &str, cx: &App) -> AnyElement {
    match artwork().get(id) {
        Some(art) => logo_tile(
            format!("agents/{}", art.file).into(),
            art.template,
            true,
            cx,
        ),
        None => logo_tile("providers/custom.svg".into(), true, true, cx),
    }
}

pub(super) fn agent_icon(id: &str, cx: &App) -> AnyElement {
    let Some(art) = artwork().get(id) else {
        return Icon::new(IconName::Terminal)
            .size_4()
            .text_color(cx.theme().colors.muted_foreground)
            .into_any_element();
    };
    let path = format!("agents/{}", art.file);
    if art.template {
        gpui_kit::svg()
            .path(path)
            .size_4()
            .text_color(cx.theme().colors.foreground)
            .into_any_element()
    } else {
        gpui_kit::img(SharedString::from(path))
            .size_4()
            .into_any_element()
    }
}

pub struct AgentsPage {
    search: Entity<InputState>,
    agents: Option<Vec<Agent>>,
    error: Option<SharedString>,
    loading: bool,
    reload_pending: bool,
    show_available: bool,
    show_undetected: bool,
    codex_overrides_open: bool,
    revision: u64,
    _subscriptions: Vec<Subscription>,
}

impl AgentsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("agents.search")));
        let search_subscription = cx.subscribe(&search, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let store = Store::global(cx);
        // Reload after every change so connect/disconnect results show.
        let subscription = cx.observe(&store, |page, store: Entity<Store>, cx| {
            let revision = store.read(cx).revision;
            if revision != page.revision {
                page.revision = revision;
                page.reload(cx);
            } else {
                cx.notify();
            }
        });
        let mut page = Self {
            search,
            agents: None,
            error: None,
            loading: false,
            reload_pending: false,
            show_available: false,
            show_undetected: false,
            codex_overrides_open: false,
            revision: Store::global(cx).read(cx).revision,
            _subscriptions: vec![subscription, search_subscription],
        };
        page.reload(cx);
        page
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load(false, cx);
    }

    fn check_versions(&mut self, cx: &mut Context<Self>) {
        self.load(true, cx);
    }

    fn load(&mut self, refresh_versions: bool, cx: &mut Context<Self>) {
        if self.loading {
            // A reload asked for mid-flight runs once the current read lands.
            self.reload_pending = true;
            return;
        }
        self.loading = true;
        cx.notify();
        let task = if refresh_versions {
            let versions = query::<AgentVersions>(
                ["agent", "versions", "--json", "--refresh"]
                    .map(str::to_owned)
                    .to_vec(),
                cx,
            );
            cx.spawn(async move |_, _| versions.await.map(AgentRead::Versions))
        } else {
            let list =
                query::<AgentList>(["agent", "list", "--json"].map(str::to_owned).to_vec(), cx);
            cx.spawn(async move |_, _| list.await.map(AgentRead::List))
        };
        cx.spawn(async move |page, cx| {
            let result = task.await;
            page.update(cx, |page, cx| {
                page.loading = false;
                match result {
                    Ok(AgentRead::List(list)) => page.refresh_list(list.agents),
                    Ok(AgentRead::Versions(versions)) => page.merge_versions(versions.agents),
                    Err(error) => page.error = Some(error.message.into()),
                }
                if std::mem::take(&mut page.reload_pending) {
                    page.reload(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn refresh_list(&mut self, mut agents: Vec<Agent>) {
        if let Some(previous) = &self.agents {
            let previous: HashMap<_, _> = previous
                .iter()
                .map(|agent| (agent.id.as_str(), &agent.cli))
                .collect();
            for agent in &mut agents {
                let local = &mut agent.cli;
                if let Some(checked) = previous.get(agent.id.as_str())
                    && local.path.is_some()
                    && local.path == checked.path
                    && local.command == checked.command
                    && local.version == checked.version
                    && local.error.is_none()
                {
                    // A local inventory refresh has no release information.
                    local.latest.clone_from(&checked.latest);
                    local.update = checked.update;
                    local.error.clone_from(&checked.error);
                }
            }
        }
        self.agents = Some(agents);
        self.error = None;
    }

    fn merge_versions(&mut self, versions: impl IntoIterator<Item = AgentVersionEntry>) {
        self.error = None;
        let Some(current) = &mut self.agents else {
            return;
        };
        for version in versions {
            if let Some(agent) = current.iter_mut().find(|agent| agent.id == version.id) {
                agent.cli = version.cli;
            }
        }
    }

    fn upgrade(id: &str, cx: &mut Context<Self>) {
        let change = Change::new(
            t!("agents.upgrade_label"),
            ["agent", "upgrade", id, "--json"],
        );
        let task = Store::global(cx).update(cx, |store, cx| store.run(change, cx));
        cx.spawn(async move |page, cx| {
            if let Ok(output) = task.await
                && let Ok(version) = serde_json::from_str::<AgentVersionEntry>(&output)
            {
                page.update(cx, |page, cx| {
                    page.merge_versions([version]);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn toggle(id: String, name: String, connect: bool, window: &mut Window, cx: &mut App) {
        if !connect {
            window.open_alert_dialog(cx, move |dialog, _, _| {
                let id = id.clone();
                let dialog = if id == "codex" {
                    dialog
                        .description(tr!("agents.codex_disconnect_detail"))
                        .ok_text(t!("agents.codex_disconnect"))
                        .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                } else {
                    dialog
                        .description(tr!("agents.disconnect_detail"))
                        .ok_text(t!("agents.disconnect"))
                };
                dialog
                    .title(tr!("agents.disconnect_title", name = name))
                    .confirm()
                    .cancel_text(t!("common.cancel"))
                    .on_ok(move |_, _, cx| {
                        run_change(
                            Change::new(
                                t!("agents.disconnect_label"),
                                ["agent", "disconnect", id.as_str()],
                            ),
                            cx,
                        );
                        true
                    })
            });
            return;
        }
        if id != "codex" {
            run_change(
                Change::new(
                    t!("agents.connect_label"),
                    ["agent", "connect", id.as_str()],
                ),
                cx,
            );
            return;
        }
        // Codex can keep the official account beside custom models. Each
        // mode is its own button, so dismissing the dialog connects nothing.
        window.open_dialog(cx, move |dialog, _, _| {
            let connect = |mode: &'static str| {
                move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                    let args = ["agent", "connect", "codex", "--mode", mode];
                    run_change(Change::new(t!("agents.codex_update_label"), args), cx);
                    window.close_dialog(cx);
                }
            };
            dialog
                .title(tr!("agents.codex_mode_title"))
                .w(gpui_kit::px(540.0))
                .child(div().text_sm().child(t!("agents.codex_mode_detail")))
                .footer(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("codex-mode-cancel")
                                .ghost()
                                .label(t!("common.cancel"))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("codex-mode-custom")
                                .secondary()
                                .label(t!("agents.codex_mode_custom"))
                                .on_click(connect("custom-only")),
                        )
                        .child(
                            Button::new("codex-mode-official")
                                .primary()
                                .label(t!("agents.codex_mode_official"))
                                .on_click(connect("official-account")),
                        ),
                )
        });
    }

    fn codex_override_count(cx: &App) -> usize {
        let store = Store::global(cx);
        let providers = store
            .read(cx)
            .providers
            .value
            .as_ref()
            .map_or(&[][..], |list| list.providers.as_slice());
        let has_review = providers.iter().any(|p| p.auto_review_model.is_some());
        let has_title = providers
            .iter()
            .any(|p| p.codex_thread_title_model.is_some());
        usize::from(has_review) + usize::from(has_title)
    }

    fn render_codex_overrides(&self, cx: &App) -> impl IntoElement {
        let colors = cx.theme().colors;
        let store = Store::global(cx);
        let providers = store
            .read(cx)
            .providers
            .value
            .as_ref()
            .map_or(&[][..], |list| list.providers.as_slice());
        let mut rows = v_flex();
        for (id, label, detail, flag, clear_flag, model_of) in [
            (
                "codex-review-model",
                t!("connection.review_model"),
                tr!("agents.codex_review_help"),
                "--auto-review-model",
                "--clear-auto-review-model",
                (|provider: &crate::model::Provider| provider.auto_review_model.as_ref())
                    as fn(&crate::model::Provider) -> Option<&String>,
            ),
            (
                "codex-title-model",
                t!("connection.title_model"),
                tr!("agents.codex_title_help"),
                "--codex-thread-title-model",
                "--clear-codex-thread-title-model",
                |provider| provider.codex_thread_title_model.as_ref(),
            ),
        ] {
            let mut choices = Vec::new();
            let mut options = Vec::new();
            let mut current = None;
            let mut owner = None;
            for provider in providers {
                if let Some(model) = model_of(provider) {
                    owner = Some(provider.id.clone());
                    current = Some(choices.len().to_string());
                    options.push((
                        choices.len().to_string(),
                        SharedString::from(format!("{} / {model}", provider.display_name)),
                    ));
                    choices.push((provider.id.clone(), model.clone()));
                }
                if !provider.enabled || provider.is_official() {
                    continue;
                }
                for model in &provider.selected_models {
                    if model_of(provider) == Some(model) {
                        continue;
                    }
                    options.push((
                        choices.len().to_string(),
                        SharedString::from(format!("{} / {model}", provider.display_name)),
                    ));
                    choices.push((provider.id.clone(), model.clone()));
                }
            }
            let label = SharedString::from(label);
            let change_label = label.clone();
            let picker = choice_button(
                id,
                current,
                Some(t!("agents.codex_override_off").into()),
                options,
                move |selection, cx| {
                    if is_busy(cx) {
                        return;
                    }
                    let args = match selection {
                        Some(index) => {
                            let Some((provider, model)) = index
                                .parse::<usize>()
                                .ok()
                                .and_then(|index| choices.get(index))
                            else {
                                return;
                            };
                            vec![
                                "providers".to_owned(),
                                "update".into(),
                                provider.clone(),
                                flag.into(),
                                model.clone(),
                            ]
                        }
                        None => {
                            let Some(provider) = &owner else {
                                return;
                            };
                            vec![
                                "providers".to_owned(),
                                "update".into(),
                                provider.clone(),
                                clear_flag.into(),
                            ]
                        }
                    };
                    run_change(Change::new(change_label.clone(), args).applied(), cx);
                },
            );
            if id == "codex-title-model" {
                rows = rows.child(row_divider(cx));
            }
            rows = rows.child(setting_row(label, Some(detail), picker, cx));
        }
        div()
            .mx_4()
            .mb_3()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.muted.opacity(0.35))
            .child(rows)
    }

    fn render_agent(&self, agent: &Agent, first: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let connected = agent.integration.connected();
        let versions: Vec<String> = [
            agent.cli.version.as_ref().map(|version| {
                if agent.cli.app_version.is_some() {
                    format!("CLI {version}")
                } else {
                    version.clone()
                }
            }),
            agent
                .cli
                .app_version
                .as_ref()
                .map(|version| format!("App {version}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let problem = agent.integration.error.clone().or_else(|| {
            agent.cli.error.clone().and_then(|error| {
                if error
                    == format!(
                        "{} upgrade unavailable: no verified updater for this install",
                        agent.id
                    )
                {
                    None
                } else {
                    Some(t!("agents.version_failed", error = error).into_owned())
                }
            })
        });
        // Drift diagnostics can contain absolute paths. Keep the warning visible
        // and let the user inspect the full recovery instructions on demand.
        let drift_detail = agent.integration.state == "drift" && agent.integration.error.is_some();
        let dot = if matches!(agent.integration.state.as_str(), "drift" | "error") {
            colors.warning
        } else if connected {
            colors.success
        } else {
            colors.muted_foreground
        };
        // The group already says whether the agent is connected; the row
        // only spells out states that need attention or name a mode.
        let plain = matches!(agent.integration.state.as_str(), "managed" | "unmanaged");
        let show_state = agent.integration.state != "unsupported" && !plain;
        let missing_installer = connected && !agent.detected;
        let id = agent.id.clone();
        let name = agent.name.clone();
        let upgrade_id = agent.id.clone();
        let codex_override_count = if agent.id == "codex" {
            Self::codex_override_count(cx)
        } else {
            0
        };
        let show_codex_overrides = agent.id == "codex" && (connected || codex_override_count > 0);
        let override_label = if codex_override_count > 0 {
            t!(
                "agents.codex_overrides_active",
                count = codex_override_count
            )
            .into_owned()
        } else {
            t!("agents.codex_overrides").into_owned()
        };
        let row_line = h_flex()
            .id(SharedString::from(format!("agent-row-{}", agent.id)))
            .gap_3()
            .px_4()
            .py_2p5()
            .hover(|style| style.bg(colors.list_hover))
            .child(agent_logo(agent.icon.as_deref().unwrap_or(&agent.id), cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().text_sm().font_semibold().child(agent.name.clone()))
                            .children(versions.into_iter().map(|version| {
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(colors.muted_foreground)
                                    .child(version)
                            })),
                    )
                    .when(show_state || missing_installer, |text| {
                        text.child(
                            h_flex()
                                .gap_1p5()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .when(show_state, |line| {
                                    line.child(status_dot(dot)).child(
                                        div().truncate().child(agent.integration.label(&agent.id)),
                                    )
                                })
                                .when(
                                    agent.id == "codex" && agent.integration.state == "managed",
                                    |line| {
                                        line.child(help_tip(
                                            "agent-codex-mode",
                                            tr!("agents.codex_mode_help"),
                                            cx,
                                        ))
                                    },
                                )
                                .when_some(
                                    problem.as_ref().filter(|_| drift_detail),
                                    |line, detail| {
                                        line.child(help_tip(
                                            format!("agent-drift-{}", agent.id),
                                            detail.clone().into(),
                                            cx,
                                        ))
                                    },
                                )
                                .when(missing_installer, |line| {
                                    line.child(t!("agents.not_detected"))
                                }),
                        )
                    })
                    .when_some(problem.filter(|_| !drift_detail), |text, detail| {
                        text.child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .line_clamp(2)
                                .child(detail),
                        )
                    }),
            )
            .when(agent.cli.update, |row| {
                row.child(
                    Button::new(SharedString::from(format!("upgrade-{}", agent.id)))
                        .secondary()
                        .small()
                        .icon(IconName::Download)
                        .label(t!(
                            "agents.upgrade_to",
                            version = agent.cli.latest.clone().unwrap_or_default()
                        ))
                        .disabled(self.loading || is_busy(cx))
                        .on_click(cx.listener(move |_, _, _, cx| Self::upgrade(&upgrade_id, cx))),
                )
            })
            .when(show_codex_overrides, |row| {
                row.child(
                    Button::new("codex-overrides-toggle")
                        .ghost()
                        .small()
                        .icon(if self.codex_overrides_open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .label(override_label)
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.codex_overrides_open = !page.codex_overrides_open;
                            cx.notify();
                        })),
                )
            })
            .child(
                Switch::new(SharedString::from(format!("connect-{}", agent.id)))
                    .checked(connected)
                    .disabled(agent.integration.state == "unsupported" || is_busy(cx))
                    .on_change(move |connect, window, cx| {
                        Self::toggle(id.clone(), name.clone(), *connect, window, cx)
                    }),
            );
        v_flex()
            .when(!first, |row| row.border_t_1().border_color(colors.border))
            .child(row_line)
            .when(show_codex_overrides && self.codex_overrides_open, |row| {
                row.child(self.render_codex_overrides(cx))
            })
    }
}

impl Render for AgentsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let retry = || {
            Button::new("retry-agents")
                .label(t!("providers.retry"))
                .loading(self.loading)
                .disabled(self.loading)
                .on_click(cx.listener(|page, _, _, cx| page.reload(cx)))
        };
        let Some(agents) = self.agents.as_deref().filter(|agents| !agents.is_empty()) else {
            return match self.error.clone() {
                Some(error) => placeholder(
                    IconName::TriangleAlert,
                    t!("agents.load_failed"),
                    Some(error),
                    Some(retry()),
                    cx,
                )
                .into_any_element(),
                None if self.agents.is_some() => {
                    placeholder(IconName::Bot, t!("agents.empty"), None, Some(retry()), cx)
                        .into_any_element()
                }
                None => placeholder(IconName::LoaderCircle, t!("agents.loading"), None, None, cx)
                    .into_any_element(),
            };
        };
        let query = self.search.read(cx).value().trim().to_lowercase();
        let (connected, other): (Vec<_>, Vec<_>) = agents
            .iter()
            .filter(|agent| agent.matches(&query))
            .partition(|agent| agent.integration.connected());
        let (available, missing): (Vec<_>, Vec<_>) =
            other.into_iter().partition(|agent| agent.detected);
        let count = connected.len() + available.len() + missing.len();
        let summary =
            (!query.is_empty()).then(|| tr!("agents.results", shown = count, total = agents.len()));
        let group_title = |label: SharedString, count: usize| {
            h_flex()
                .gap_1p5()
                .px_1()
                .text_xs()
                .font_semibold()
                .text_color(colors.muted_foreground)
                .child(label)
                .child(div().font_normal().child(count.to_string()))
        };
        let mut groups = Vec::new();
        // Search reveals undetected matches without changing the disclosure
        // the user chose while browsing the full inventory.
        let has_connected = !connected.is_empty();
        for (group_id, label, members, collapsible, expanded) in [
            (
                "connected",
                tr!("agents.group.connected"),
                connected,
                false,
                true,
            ),
            (
                "available",
                tr!("agents.group.available"),
                available,
                query.is_empty() && has_connected,
                self.show_available,
            ),
            (
                "missing",
                tr!("agents.group.missing"),
                missing,
                query.is_empty(),
                self.show_undetected,
            ),
        ] {
            if members.is_empty() {
                continue;
            }
            let title = group_title(label, members.len());
            let header = if collapsible {
                h_flex()
                    .id(SharedString::from(format!("toggle-{group_id}")))
                    .gap_1()
                    .cursor_pointer()
                    .child(title)
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall()
                        .text_color(colors.muted_foreground),
                    )
                    .on_click(cx.listener(move |page, _, _, cx| {
                        if group_id == "available" {
                            page.show_available = !page.show_available;
                        } else {
                            page.show_undetected = !page.show_undetected;
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            } else {
                title.into_any_element()
            };
            groups.push(
                v_flex()
                    .gap_1p5()
                    .child(header)
                    .when(!collapsible || expanded, |group| {
                        group.child(
                            v_flex()
                                .rounded_xl()
                                .overflow_hidden()
                                .border_1()
                                .border_color(colors.border)
                                .bg(colors.group_box)
                                .shadow_xs()
                                .children(members.into_iter().enumerate().map(|(index, agent)| {
                                    self.render_agent(agent, index == 0, cx).into_any_element()
                                })),
                        )
                    }),
            );
        }
        div()
            .id("agents-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .mx_auto()
                    .w_full()
                    .max_w(gpui_kit::rems(56.0))
                    .px_6()
                    .pt_3()
                    .pb_6()
                    .gap_4()
                    .child(page_header(
                        IconName::Bot,
                        t!("console.page.agents"),
                        summary,
                        Button::new("check-agent-versions")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label(t!("agents.check_versions"))
                            .disabled(self.loading || is_busy(cx))
                            .loading(self.loading)
                            .on_click(cx.listener(|page, _, _, cx| page.check_versions(cx))),
                        cx,
                    ))
                    .when_some(self.error.clone(), |body, error| {
                        body.child(div().text_xs().text_color(colors.danger).child(error))
                    })
                    .child(
                        Input::new(&self.search)
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small()),
                    )
                    .children(groups)
                    .when(count == 0, |body| {
                        body.child(div().h(gpui_kit::rems(12.0)).child(placeholder(
                            IconName::Search,
                            t!("agents.no_results"),
                            None,
                            None,
                            cx,
                        )))
                    }),
            )
            .into_any_element()
    }
}
