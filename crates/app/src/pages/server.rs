//! One server: a header with start and stop, and Console, Mods and Settings tabs.

use crate::pages::{MEMORY_CHOICES_MB, memory_index, memory_labels};
use crate::state::{AppState, Page, RunStatus, TunnelState};
use crate::{format, runtime, widgets};
use baleya_core::eula::{self, EULA_URL};
use baleya_core::mods::{self, ModEntry};
use baleya_core::properties::{COMMON_KEYS, ServerProperties};
use baleya_core::stats::{Sampler, Usage};
use baleya_core::{handoff, mojang, network};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IndexPath, Sizable as _, StyledExt as _, VirtualListScrollHandle,
    WindowExt as _, v_virtual_list,
};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::net::IpAddr;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const LINE_HEIGHT: f32 = 20.;

/// Java versions offered in Settings. Baleya downloads the one picked.
const JAVA_CHOICES: [u32; 5] = [8, 11, 17, 21, 25];

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabKind {
    Console,
    Mods,
    Settings,
}

pub struct ServerPage {
    state: Entity<AppState>,
    id: String,
    tab: TabKind,
    // Console
    command: Entity<InputState>,
    line_sizes: Rc<Vec<Size<Pixels>>>,
    console_scroll: VirtualListScrollHandle,
    // Mods
    mods: Vec<ModEntry>,
    mods_known: usize,
    // Settings
    name: Entity<InputState>,
    memory: Entity<SelectState<Vec<SharedString>>>,
    jvm_args: Entity<InputState>,
    properties: Vec<(&'static str, &'static str, Entity<InputState>)>,
    java: Entity<SelectState<Vec<SharedString>>>,
    java_choices: Vec<u32>,
    /// The Java version Mojang lists for this Minecraft version.
    java_recommended: Option<u32>,
    // Address and stats
    port: u16,
    max_players: u32,
    lan: Option<IpAddr>,
    usage: Option<Usage>,
    _subscriptions: Vec<Subscription>,
    /// Measures CPU and memory, and refreshes the uptime, while the page is open.
    _watch_usage: Task<()>,
    /// Moves hand downloads from the Downloads folder while the page is open.
    _watch_downloads: Task<()>,
}

impl ServerPage {
    pub fn new(
        state: Entity<AppState>,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = state.read(cx).server(&id).cloned();
        let command =
            cx.new(|cx| InputState::new(window, cx).placeholder("Type a command, like: say hello"));
        let on_command = cx.subscribe_in(
            &command,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let text = input.read(cx).value().trim().to_string();
                    if text.is_empty() {
                        return;
                    }
                    let id = this.id.clone();
                    this.state.update(cx, |s, cx| s.send_command(&id, text, cx));
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                }
            },
        );
        let on_state = cx.observe(&state, |this: &mut Self, _, cx| this.on_state_changed(cx));

        let name_value = config.as_ref().map(|c| c.name.clone()).unwrap_or_default();
        let name = cx.new(|cx| InputState::new(window, cx).default_value(name_value));
        let memory_mb = config.as_ref().map_or(4096, |c| c.memory_mb);
        let memory = cx.new(|cx| {
            SelectState::new(
                memory_labels(),
                Some(IndexPath::default().row(memory_index(memory_mb))),
                window,
                cx,
            )
        });
        let args_value = config
            .as_ref()
            .map(|c| c.jvm_args.join(" "))
            .unwrap_or_default();
        let jvm_args = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("For example: -XX:+UseG1GC")
                .default_value(args_value)
        });

        let dir = config.as_ref().map(|c| c.dir(state.read(cx).launcher()));
        let props = dir
            .as_deref()
            .and_then(|d| ServerProperties::load(d).ok())
            .unwrap_or_default();
        let (port, max_players) = dir.as_deref().map_or((network::DEFAULT_PORT, 20), |d| {
            (network::port(d), max_players(&props))
        });

        let current_java = config.as_ref().map_or(21, |c| c.java_major);
        let mut java_choices = JAVA_CHOICES.to_vec();
        if !java_choices.contains(&current_java) {
            java_choices.push(current_java);
            java_choices.sort_unstable();
        }
        let java = cx.new(|cx| {
            SelectState::new(
                java_labels(&java_choices, None),
                java_choices
                    .iter()
                    .position(|j| *j == current_java)
                    .map(|i| IndexPath::default().row(i)),
                window,
                cx,
            )
        });

        let properties = COMMON_KEYS
            .iter()
            .map(|(key, label)| {
                let value = props.get(key).unwrap_or("").to_string();
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Default")
                        .default_value(value)
                });
                (*key, *label, input)
            })
            .collect();

        // A new modded server opens on its (empty) Mods tab.
        let open_mods = state.update(cx, |s, _| {
            if s.open_mods_for.as_deref() == Some(id.as_str()) {
                s.open_mods_for.take().is_some()
            } else {
                false
            }
        });
        let game_version = config.as_ref().map(|c| c.game_version.clone());

        let mut this = Self {
            state,
            id,
            tab: if open_mods {
                TabKind::Mods
            } else {
                TabKind::Console
            },
            command,
            line_sizes: Rc::new(Vec::new()),
            console_scroll: VirtualListScrollHandle::new(),
            mods: Vec::new(),
            mods_known: 0,
            name,
            memory,
            jvm_args,
            properties,
            java,
            java_choices,
            java_recommended: None,
            port,
            max_players,
            lan: network::lan_address(),
            usage: None,
            _subscriptions: vec![on_command, on_state],
            _watch_downloads: Self::watch_downloads(cx),
            _watch_usage: Self::watch_usage(cx),
        };
        if let Some(game_version) = game_version {
            this.load_java_recommendation(game_version, window, cx);
        }
        this.refresh_mods(cx);
        this.on_state_changed(cx);
        this
    }

    /// Every two seconds, while this server has hand downloads left, moves
    /// any that appear in the Downloads folder into the server.
    fn watch_downloads(cx: &mut Context<Self>) -> Task<()> {
        let Some(downloads) = handoff::downloads_dir() else {
            return Task::ready(());
        };
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let Ok(pending) = this.update(cx, |this, cx| {
                    let state = this.state.read(cx);
                    let config = state.server(&this.id)?;
                    let dir = config.dir(state.launcher());
                    let items = config.manual_downloads.clone();
                    items
                        .iter()
                        .any(|m| !m.is_done(&dir))
                        .then_some((dir, items))
                }) else {
                    // The page is gone.
                    return;
                };
                let Some((dir, items)) = pending else {
                    continue;
                };
                let downloads = downloads.clone();
                let moved = runtime::run(async move {
                    tokio::task::spawn_blocking(move || handoff::collect(&dir, &items, &downloads))
                        .await?
                })
                .await;
                let _ = this.update(cx, |this, cx| match moved {
                    Ok(moved) if !moved.is_empty() => {
                        this.refresh_mods(cx);
                        let message = match moved.as_slice() {
                            [one] => format!("Moved {one} from Downloads into the server"),
                            many => {
                                format!("Moved {} files from Downloads into the server", many.len())
                            }
                        };
                        this.state.update(cx, |s, cx| {
                            s.notify_info(message);
                            cx.notify();
                        });
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!("could not pick up hand downloads: {error:#}"),
                });
            }
        })
    }

    /// Every two seconds, measures the server process while it runs.
    fn watch_usage(cx: &mut Context<Self>) -> Task<()> {
        let sampler = Arc::new(Mutex::new(Sampler::new()));
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let Ok(pid) = this.update(cx, |this, cx| {
                    let pid = this.state.read(cx).sessions.get(&this.id)?.pid();
                    if pid.is_none() {
                        this.usage = None;
                    }
                    // Redraw for the uptime even without a new measurement.
                    cx.notify();
                    pid
                }) else {
                    return;
                };
                let Some(pid) = pid else {
                    continue;
                };
                let sampler = sampler.clone();
                let usage = runtime::run(async move {
                    tokio::task::spawn_blocking(move || {
                        sampler.lock().ok().and_then(|mut s| s.sample(pid))
                    })
                    .await
                    .map_err(anyhow::Error::from)
                })
                .await
                .ok()
                .flatten();
                let _ = this.update(cx, |this, cx| {
                    this.usage = usage;
                    cx.notify();
                });
            }
        })
    }

    fn load_java_recommendation(
        &mut self,
        game_version: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let launcher = self.state.read(cx).launcher().clone();
        let detail =
            runtime::run(async move { mojang::version_detail(&launcher, &game_version).await });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(detail) = detail.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let recommended = detail.java_major();
                this.java_recommended = Some(recommended);
                if !this.java_choices.contains(&recommended) {
                    this.java_choices.push(recommended);
                    this.java_choices.sort_unstable();
                }
                let labels = java_labels(&this.java_choices, Some(recommended));
                let current = this.state.read(cx).server(&this.id).map(|c| c.java_major);
                let selected = current
                    .and_then(|c| this.java_choices.iter().position(|j| *j == c))
                    .map(|i| IndexPath::default().row(i));
                this.java.update(cx, |select, cx| {
                    select.set_items(labels, window, cx);
                    select.set_selected_index(selected, window, cx);
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn copy(&self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.state.update(cx, |s, cx| {
            s.notify_info(format!("Copied {text}"));
            cx.notify();
        });
    }

    pub fn server_id(&self) -> &str {
        &self.id
    }

    fn on_state_changed(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let lines = state.sessions.get(&self.id).map_or(0, |s| s.lines.len());
        if lines != self.line_sizes.len() {
            self.line_sizes = Rc::new(vec![size(px(1.), px(LINE_HEIGHT)); lines]);
            self.console_scroll.scroll_to_bottom();
        }
        // Mods installed in the background show up without a manual refresh.
        let known = state.server(&self.id).map_or(0, |c| c.mods.len());
        if known != self.mods_known {
            self.refresh_mods(cx);
        }
        cx.notify();
    }

    fn refresh_mods(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let Some(config) = state.server(&self.id) else {
            return;
        };
        self.mods_known = config.mods.len();
        self.mods = mods::list(state.launcher(), config).unwrap_or_default();
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Header
    // -----------------------------------------------------------------------

    fn header(
        &self,
        config: &baleya_core::ServerConfig,
        status: RunStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let launcher = self.state.read(cx).launcher().clone();
        let icon = widgets::server_icon(&launcher, Some(config), px(56.), cx);
        let theme = cx.theme().clone();
        let state = self.state.clone();
        let id = self.id.clone();
        let dir = config.dir(&launcher);

        let is_realm = state.read(cx).is_realm_server(&id);
        let primary = if is_realm && matches!(status, RunStatus::Stopping | RunStatus::Saving) {
            Button::new("stop")
                .outline()
                .icon(Icon::new(Lucide::CloudUpload))
                .label(if status == RunStatus::Saving {
                    "Saving to OneDrive…"
                } else {
                    "Stopping…"
                })
                .disabled(true)
        } else if status.is_live() {
            let state = state.clone();
            let id = id.clone();
            let stopping = status == RunStatus::Stopping;
            Button::new("stop")
                .outline()
                .icon(Icon::new(if stopping {
                    Lucide::Skull
                } else {
                    Lucide::Square
                }))
                .label(if stopping { "Force stop" } else { "Stop" })
                .tooltip(if stopping {
                    "End the process now. Unsaved changes are lost."
                } else {
                    "Save the world and stop"
                })
                .on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| {
                        if stopping {
                            s.kill_server(&id, cx)
                        } else {
                            s.stop_server(&id, cx)
                        }
                    })
                })
        } else {
            let state = state.clone();
            let id = id.clone();
            Button::new("start")
                .primary()
                .icon(Icon::new(Lucide::Play))
                .label(if is_realm { "Host" } else { "Start" })
                .when(is_realm, |b| {
                    b.tooltip("Host this realm: you run its server, and members join you")
                })
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.start_server(&id, cx)))
        };

        h_flex()
            .gap_4()
            .items_center()
            .child(icon)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_xl()
                            .font_semibold()
                            .truncate()
                            .child(config.name.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(widgets::status_badge(status, cx))
                            .child(format::server_summary(config))
                            .when_some(config.modpack.as_ref(), |this, pack| {
                                this.child(format!("{} {}", pack.title, pack.version_number))
                            }),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("open-folder")
                            .ghost()
                            .icon(Icon::new(Lucide::FolderOpen))
                            .tooltip("Open the server folder")
                            .on_click(move |_, _, cx| cx.open_with_system(&dir)),
                    )
                    .child(primary),
            )
    }

    // -----------------------------------------------------------------------
    // Console
    // -----------------------------------------------------------------------

    fn console(&self, accepted: bool, status: RunStatus, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if !accepted {
            let state = self.state.clone();
            let id = self.id.clone();
            return widgets::empty_state(
                gpui_kit::component::IconName::Info,
                "Accept the Minecraft EULA to start",
                "Minecraft servers refuse to start until you agree to Mojang's End User License Agreement.",
                Some(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("read-eula")
                                .outline()
                                .icon(Icon::new(Lucide::ExternalLink))
                                .label("Read the EULA")
                                .on_click(|_, _, cx| cx.open_url(EULA_URL)),
                        )
                        .child(
                            Button::new("accept-eula")
                                .primary()
                                .label("I agree")
                                .on_click(move |_, _, cx| {
                                    let Some(dir) = state.read(cx).server(&id).map(|c| c.dir(state.read(cx).launcher())) else { return };
                                    if let Err(error) = eula::accept(&dir) {
                                        state.update(cx, |s, _| s.notify_error(format!("Could not save eula.txt: {error}")));
                                    }
                                    state.update(cx, |s, _| s.agree_to_eula());
                                    state.update(cx, |_, cx| cx.notify());
                                }),
                        )
                        .into_any_element(),
                ),
                cx,
            )
            .into_any_element();
        }

        let mono = theme.mono_font_family.clone();
        let list = v_virtual_list(
            cx.entity().clone(),
            "console-lines",
            self.line_sizes.clone(),
            {
                let mono = mono.clone();
                move |this: &mut Self, range, _, cx| {
                    let state = this.state.read(cx);
                    let Some(session) = state.sessions.get(&this.id) else {
                        return Vec::new();
                    };
                    let warn = cx.theme().warning;
                    let error = cx.theme().danger;
                    range
                        .filter_map(|ix| session.lines.get(ix).cloned())
                        .map(|line| {
                            let color = if line.contains("/ERROR]") || line.contains("Exception") {
                                Some(error)
                            } else if line.contains("/WARN]") {
                                Some(warn)
                            } else {
                                None
                            };
                            div()
                                .h(px(LINE_HEIGHT))
                                .w_full()
                                .px_3()
                                .font_family(mono.clone())
                                .text_xs()
                                .whitespace_nowrap()
                                .truncate()
                                .when_some(color, |this, color| this.text_color(color))
                                .child(line)
                        })
                        .collect()
                }
            },
        )
        .track_scroll(&self.console_scroll);

        let empty = self.line_sizes.is_empty();
        v_flex()
            .flex_1()
            .min_h_0()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .py_2()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .map(|this| {
                        if empty {
                            this.child(
                                div()
                                    .size_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("Start the server to see its console here."),
                            )
                        } else {
                            this.child(list)
                        }
                    }),
            )
            .child(
                Input::new(&self.command)
                    .disabled(!status.is_live())
                    .prefix(Icon::new(Lucide::Terminal)),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Mods
    // -----------------------------------------------------------------------

    fn mods_tab(&self, config: &baleya_core::ServerConfig, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.clone();
        let id = self.id.clone();
        let add = Button::new("add-mods")
            .primary()
            .icon(Icon::new(Lucide::Plus))
            .label("Add mods")
            .on_click(move |_, _, cx| {
                state.update(cx, |s, cx| s.navigate(Page::DiscoverMods(id.clone()), cx))
            });

        if self.mods.is_empty() && config.manual_downloads.is_empty() {
            return widgets::empty_state(
                gpui_kit::component::IconName::Inbox,
                "No mods yet",
                format!(
                    "Browse Modrinth or CurseForge for server mods that run on {} {}.",
                    config.loader, config.game_version
                ),
                Some(add.into_any_element()),
                cx,
            )
            .into_any_element();
        }

        let launcher = self.state.read(cx).launcher().clone();
        let mods_dir = config.mods_dir(&launcher);
        let theme = cx.theme().clone();
        let rows: Vec<AnyElement> = self
            .mods
            .clone()
            .into_iter()
            .map(|entry| self.mod_row(&launcher, entry, cx))
            .collect();
        let enabled = self.mods.iter().filter(|m| m.enabled).count();
        let manual = self.manual_downloads(config, &launcher, cx);

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_3()
            .children(manual)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} mods, {} enabled", self.mods.len(), enabled)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("open-mods")
                                    .ghost()
                                    .icon(Icon::new(Lucide::FolderOpen))
                                    .label("Open folder")
                                    .on_click(move |_, _, cx| cx.open_with_system(&mods_dir)),
                            )
                            .child(add),
                    ),
            )
            .child(
                v_flex()
                    .id("mods-list")
                    .flex_1()
                    .min_h_0()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scrollbar()
                    .children(rows),
            )
            .into_any_element()
    }

    /// Files the modpack's authors do not let other apps download. Shows each
    /// with a link to its page until the file is in place.
    fn manual_downloads(
        &self,
        config: &baleya_core::ServerConfig,
        launcher: &baleya_core::Launcher,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dir = config.dir(launcher);
        let pending: Vec<_> = config
            .manual_downloads
            .iter()
            .filter(|m| !m.is_done(&dir))
            .cloned()
            .collect();
        if pending.is_empty() {
            return None;
        }
        let pending_count = pending.len();
        let theme = cx.theme().clone();
        let mods_dir = config.mods_dir(launcher);
        let rows = pending.into_iter().enumerate().map(|(i, item)| {
            let url = item.page_url.clone();
            h_flex()
                .gap_3()
                .items_center()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().font_medium().truncate().child(item.title))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(format!("Save as {}", item.path)),
                        ),
                )
                .child(
                    Button::new(SharedString::from(format!("manual-{i}")))
                        .outline()
                        .small()
                        .icon(Icon::new(Lucide::ExternalLink))
                        .label("Download")
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
        });
        Some(
            v_flex()
                .gap_2()
                .p_4()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.warning)
                .bg(theme.warning.opacity(0.08))
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_3()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().font_semibold().child(match pending_count {
                                    1 => "1 file needs downloading by hand".to_string(),
                                    n => format!("{n} files need downloading by hand"),
                                }))
                                .child(div().text_xs().text_color(theme.muted_foreground).child(
                                    if handoff::downloads_dir().is_some() {
                                        "Their authors do not allow other apps to download \
                                         them. Download each one: Baleya moves it from your \
                                         Downloads folder into the server by itself."
                                    } else {
                                        "Their authors do not allow other apps to download \
                                         them. Download each one and put it in the mods folder."
                                    },
                                )),
                        )
                        .child(
                            h_flex()
                                .flex_none()
                                .gap_2()
                                .child(
                                    Button::new("manual-open-mods")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(Lucide::FolderOpen))
                                        .label("Open mods folder")
                                        .on_click(move |_, _, cx| {
                                            let _ = std::fs::create_dir_all(&mods_dir);
                                            cx.open_with_system(&mods_dir)
                                        }),
                                )
                                .child(
                                    Button::new("manual-check")
                                        .ghost()
                                        .small()
                                        .label("Check again")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh_mods(cx);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .children(rows)
                .into_any_element(),
        )
    }

    fn mod_row(
        &self,
        launcher: &baleya_core::Launcher,
        entry: ModEntry,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let icon_url = entry.meta.as_ref().and_then(|m| m.icon_url.clone());
        let title = entry.title().to_string();
        let icon = widgets::project_icon(launcher, icon_url.as_deref(), &title, px(36.), cx);
        let theme = cx.theme().clone();
        // CurseForge often uses the file name as the version label.
        let detail = match entry.meta.as_ref().and_then(|m| m.version_number.clone()) {
            Some(version) if version != entry.file_name => {
                format!("{version} · {}", entry.file_name)
            }
            _ => entry.file_name.clone(),
        };
        let file = entry.file_name.clone();
        let file_for_delete = entry.file_name.clone();
        h_flex()
            .id(SharedString::from(format!("mod-{}", entry.file_name)))
            .px_4()
            .py_2p5()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .when(!entry.enabled, |this| this.opacity(0.55))
            .child(icon)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().font_medium().truncate().child(title.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(detail),
                    ),
            )
            .child(
                Switch::new(SharedString::from(format!("toggle-{}", entry.file_name)))
                    .checked(entry.enabled)
                    .tooltip(if entry.enabled { "Disable" } else { "Enable" })
                    .on_change(cx.listener(move |this, value: &bool, _, cx| {
                        let state = this.state.read(cx);
                        if let Some(config) = state.server(&this.id)
                            && let Err(error) =
                                mods::set_enabled(state.launcher(), config, &file, *value)
                        {
                            this.state.update(cx, |s, cx| {
                                s.notify_error(format!("Could not change the mod: {error}"));
                                cx.notify();
                            });
                        }
                        this.refresh_mods(cx);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("remove-{}", entry.file_name)))
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::Trash))
                    .tooltip("Remove")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_remove(file_for_delete.clone(), title.clone(), window, cx)
                    })),
            )
            .into_any_element()
    }

    fn confirm_remove(
        &mut self,
        file: String,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let page = page.clone();
            let file = file.clone();
            alert
                .title(format!("Remove {title}?"))
                .description("The mod's file is deleted from the server's mods folder.")
                .show_cancel(true)
                .ok_text("Remove")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let _ = page.update(cx, |this, cx| {
                        let launcher = this.state.read(cx).launcher().clone();
                        let Some(mut config) = this.state.read(cx).server(&this.id).cloned() else {
                            return;
                        };
                        match mods::remove(&launcher, &mut config, &file) {
                            Ok(()) => this.state.update(cx, |s, cx| s.update_server(config, cx)),
                            Err(error) => this.state.update(cx, |s, cx| {
                                s.notify_error(format!("Could not remove the mod: {error}"));
                                cx.notify();
                            }),
                        }
                        this.refresh_mods(cx);
                    });
                    true
                })
        });
    }

    // -----------------------------------------------------------------------
    // Settings
    // -----------------------------------------------------------------------

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let launcher = self.state.read(cx).launcher().clone();
        let Some(mut config) = self.state.read(cx).server(&self.id).cloned() else {
            return;
        };
        let name = self.name.read(cx).value().trim().to_string();
        if !name.is_empty() {
            config.name = name;
        }
        let memory_index = self.memory.read(cx).selected_index(cx).map_or(2, |i| i.row);
        config.memory_mb = MEMORY_CHOICES_MB
            .get(memory_index)
            .copied()
            .unwrap_or(config.memory_mb);
        if let Some(java) = self
            .java
            .read(cx)
            .selected_index(cx)
            .and_then(|i| self.java_choices.get(i.row))
        {
            config.java_major = *java;
        }
        config.jvm_args = self
            .jvm_args
            .read(cx)
            .value()
            .split_whitespace()
            .map(str::to_string)
            .collect();

        let dir = config.dir(&launcher);
        let mut props = ServerProperties::load(&dir).unwrap_or_default();
        for (key, _, input) in &self.properties {
            let value = input.read(cx).value().trim().to_string();
            // Leave keys the user did not fill in to the server's defaults.
            if !value.is_empty() || props.get(key).is_some() {
                props.set(key, &value);
            }
        }
        let result = config.save(&launcher).and_then(|_| props.save(&dir));
        self.port = network::port(&dir);
        self.max_players = max_players(&props);
        self.state.update(cx, |s, cx| {
            match result {
                Ok(()) => {
                    s.notify_info("Settings saved. Restart the server to apply them.");
                    s.update_server(config, cx);
                }
                Err(error) => s.notify_error(format!("Could not save settings: {error:#}")),
            }
            cx.notify();
        });
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.clone();
        let id = self.id.clone();
        let name = state
            .read(cx)
            .server(&id)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let id = id.clone();
            alert
                .title(format!("Delete {name}?"))
                .description("The server folder is deleted, including its worlds, mods and configs. This cannot be undone.")
                .show_cancel(true)
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    state.update(cx, |s, cx| s.delete_server(&id, cx));
                    true
                })
        });
    }

    fn settings_tab(&self, status: RunStatus, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut props_form = Form::new().columns(2);
        for (_, label, input) in &self.properties {
            props_form = props_form.child(Field::new().label(*label).child(Input::new(input)));
        }
        v_flex()
            .id("settings")
            .flex_1()
            .min_h_0()
            .gap_6()
            .pb_6()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .gap_3()
                    .child(div().font_semibold().child("Server"))
                    .child(
                        Form::new()
                            .columns(2)
                            .child(Field::new().label("Name").child(Input::new(&self.name)))
                            .child(
                                Field::new()
                                    .label("Memory")
                                    .child(Select::new(&self.memory)),
                            )
                            .child(
                                Field::new()
                                    .label("Java")
                                    .description(match self.java_recommended {
                                        Some(j) => format!(
                                            "Minecraft {} asks for Java {j}. Baleya downloads \
                                             the version you pick.",
                                            self.state
                                                .read(cx)
                                                .server(&self.id)
                                                .map_or("", |c| c.game_version.as_str())
                                        ),
                                        None => "Baleya downloads the version you pick.".into(),
                                    })
                                    .child(Select::new(&self.java)),
                            )
                            .child(
                                Field::new()
                                    .label("Extra Java arguments")
                                    .col_span(2)
                                    .child(Input::new(&self.jvm_args)),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_3()
                    .child(div().font_semibold().child("server.properties"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Empty fields keep the server's default."),
                    )
                    .child(props_form),
            )
            .child(
                h_flex().child(
                    Button::new("save-settings")
                        .primary()
                        .label("Save")
                        .on_click(cx.listener(|this, _, _, cx| this.save_settings(cx))),
                ),
            )
            .child(
                v_flex()
                    .gap_3()
                    .pt_4()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(div().font_semibold().child("Delete server"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Deletes the server folder, including its worlds."),
                    )
                    .child(
                        h_flex().child(
                            Button::new("delete-server")
                                .danger()
                                .icon(Icon::new(Lucide::Trash))
                                .label("Delete server")
                                .disabled(status.is_live())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_delete(window, cx)
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ServerPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let Some(config) = state.server(&self.id).cloned() else {
            return div()
                .p_6()
                .child("This server no longer exists.")
                .into_any_element();
        };
        let status = state.status(&self.id);
        // Agreed once in Baleya: eula.txt is written when the server starts.
        let accepted = config.eula_accepted(state.launcher()) || state.prefs.eula_agreed;

        let mut tabs = vec![TabKind::Console];
        if config.loader.supports_mods() {
            tabs.push(TabKind::Mods);
        }
        tabs.push(TabKind::Settings);
        let selected = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);

        let body = match self.tab {
            TabKind::Console => self.console(accepted, status, cx),
            TabKind::Mods => self.mods_tab(&config, cx),
            TabKind::Settings => self.settings_tab(status, cx),
        };

        v_flex()
            .size_full()
            .p_6()
            .gap_5()
            .child(self.header(&config, status, cx))
            .child(self.info_strip(status, cx))
            .child(
                TabBar::new("server-tabs")
                    .underline()
                    .selected_index(selected)
                    .on_click(cx.listener(move |this, index: &usize, _, cx| {
                        this.tab = tabs[*index];
                        if this.tab == TabKind::Mods {
                            this.refresh_mods(cx);
                        }
                        cx.notify();
                    }))
                    .child(Tab::new().icon(Lucide::Terminal).label("Console"))
                    .when(config.loader.supports_mods(), |bar| {
                        bar.child(
                            Tab::new()
                                .icon(Lucide::Blocks)
                                .label(format!("Mods ({})", self.mods.len())),
                        )
                    })
                    .child(Tab::new().icon(Lucide::Settings).label("Settings")),
            )
            .child(body)
            .into_any_element()
    }
}

impl ServerPage {
    // -----------------------------------------------------------------------
    // Address and stats
    // -----------------------------------------------------------------------

    /// How to join, and while the server runs: players, uptime, CPU, memory.
    fn info_strip(&self, status: RunStatus, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let state = self.state.read(cx);
        let session = state.sessions.get(&self.id);
        // A server may move to another port when it starts.
        let port = session.and_then(|s| s.port()).unwrap_or(self.port);
        let memory_mb = state.server(&self.id).map_or(0, |c| c.memory_mb);
        let players = session.map_or(0, |s| s.players.len());
        let names = session
            .map(|s| s.players.iter().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        let uptime = session
            .and_then(|s| s.started_at)
            .map_or("—".to_string(), |t| format::duration(t.elapsed()));
        let tunnel = session.map_or(TunnelState::Off, |s| s.tunnel.clone());
        let is_realm = state.is_realm_server(&self.id);

        // Players on the same network.
        let local = format!("localhost:{port}");
        let lan = self.lan.map(|ip| network::join_address(ip, port));
        let lan_tile = {
            let copy_text = lan.clone().unwrap_or_else(|| local.clone());
            tile(
                "On your network",
                Lucide::Wifi,
                &theme,
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(div().font_medium().truncate().child(copy_text.clone()))
                    .child(copy_button("copy-lan", copy_text, cx)),
                Some(format!("On this computer: {local}").into()),
            )
        };

        // Friends elsewhere: a share code for a Cloudflare tunnel.
        let how = format!(
            "Friends paste it into Join a friend in Baleya, then join localhost:{}.",
            baleya_core::join::PROXY_PORT
        );
        let muted = |text: &str| {
            div()
                .text_color(theme.muted_foreground)
                .truncate()
                .child(text.to_string())
                .into_any_element()
        };
        let realm_note: SharedString = format!(
            "Members click Play on this realm in Baleya, then join localhost:{}.",
            baleya_core::join::PROXY_PORT
        )
        .into();
        let (internet_value, internet_note): (AnyElement, SharedString) = match tunnel.clone() {
            TunnelState::Ready(_) if is_realm => (
                div()
                    .font_medium()
                    .child("Members can join")
                    .into_any_element(),
                realm_note,
            ),
            TunnelState::Failed(error) if is_realm => (
                div()
                    .text_color(theme.danger)
                    .truncate()
                    .child("Members cannot join over the internet")
                    .into_any_element(),
                error,
            ),
            TunnelState::Off | TunnelState::Opening | TunnelState::Registering(_) if is_realm => (
                muted(if status.is_live() {
                    "Connecting to Cloudflare…"
                } else {
                    "Host the realm to play"
                }),
                realm_note,
            ),
            TunnelState::Off if status.is_live() => (
                muted("Not shared"),
                "Sharing starts with the server.".into(),
            ),
            TunnelState::Off => (
                muted("Start the server to share it"),
                "No port forwarding needed: Baleya uses a Cloudflare tunnel.".into(),
            ),
            TunnelState::Opening => (muted("Connecting to Cloudflare…"), how.into()),
            TunnelState::Registering(code) | TunnelState::Ready(code) => {
                let ready = matches!(tunnel, TunnelState::Ready(_));
                (
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(div().font_medium().truncate().child(code.clone()))
                        .child(copy_button("copy-code", code.to_string(), cx))
                        .when(!ready, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("connecting…"),
                            )
                        })
                        .into_any_element(),
                    how.into(),
                )
            }
            TunnelState::Failed(error) => (
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_color(theme.danger)
                            .truncate()
                            .child("Could not share"),
                    )
                    .child(
                        Button::new("retry-tunnel")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(Lucide::RefreshCw))
                            .label("Retry")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let id = this.id.clone();
                                this.state.update(cx, |s, cx| s.open_tunnel(&id, cx));
                            })),
                    )
                    .into_any_element(),
                error,
            ),
        };
        let internet_tile = tile(
            "Over the internet",
            Lucide::Globe,
            &theme,
            internet_value,
            Some(internet_note),
        );

        let live = status.is_live();
        let stats = live.then(|| {
            let (cpu, memory) = match self.usage {
                Some(u) => (
                    format!("{:.0}%", u.cpu_percent),
                    format::bytes(u.memory_bytes),
                ),
                None => ("—".to_string(), "—".to_string()),
            };
            let cell = |id: &'static str| div().id(id).flex_1().flex_basis(relative(0.)).min_w_0();
            h_flex()
                .w_full()
                .gap_2()
                .child(
                    cell("players-tile")
                        .when(!names.is_empty(), |this| {
                            let names: SharedString = names.into();
                            this.tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(names.clone())
                                    .build(window, cx)
                            })
                        })
                        .child(tile(
                            "Players",
                            Lucide::Users,
                            &theme,
                            div()
                                .font_medium()
                                .child(format!("{players} of {}", self.max_players)),
                            None,
                        )),
                )
                .child(cell("uptime-tile").child(tile(
                    "Running for",
                    Lucide::Clock,
                    &theme,
                    div().font_medium().child(uptime),
                    None,
                )))
                .child(cell("cpu-tile").child(tile(
                    "CPU",
                    Lucide::Cpu,
                    &theme,
                    div().font_medium().child(cpu),
                    None,
                )))
                .child(
                    cell("memory-tile").child(tile(
                        "Memory",
                        Lucide::MemoryStick,
                        &theme,
                        div()
                            .font_medium()
                            .child(format!("{memory} of {}", format::memory(memory_mb))),
                        None,
                    )),
                )
        });

        v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .flex_basis(relative(0.))
                            .min_w_0()
                            .child(lan_tile),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex_basis(relative(0.))
                            .min_w_0()
                            .child(internet_tile),
                    ),
            )
            .children(stats)
    }
}

/// A small labeled box in the info strip.
fn tile(
    label: &'static str,
    icon: Lucide,
    theme: &gpui_kit::component::Theme,
    value: impl IntoElement,
    note: Option<SharedString>,
) -> AnyElement {
    v_flex()
        .w_full()
        .h_full()
        .min_w_0()
        .gap_0p5()
        .px_3()
        .py_2()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .text_sm()
        .child(
            h_flex()
                .gap_1p5()
                .items_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(Icon::new(icon).xsmall())
                .child(label),
        )
        .child(h_flex().h_6().min_w_0().items_center().child(value))
        .when_some(note, |this, note| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(note),
            )
        })
        .into_any_element()
}

fn copy_button(id: &'static str, text: String, cx: &mut Context<ServerPage>) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .icon(Icon::new(Lucide::Copy))
        .tooltip("Copy")
        .on_click(cx.listener(move |this, _, _, cx| this.copy(text.clone(), cx)))
}

fn max_players(props: &ServerProperties) -> u32 {
    props
        .get("max-players")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(20)
}

fn java_labels(choices: &[u32], recommended: Option<u32>) -> Vec<SharedString> {
    choices
        .iter()
        .map(|j| {
            if Some(*j) == recommended {
                format!("Java {j} (recommended)").into()
            } else {
                format!("Java {j}").into()
            }
        })
        .collect()
}
