//! Browsing Modrinth, CurseForge and FTB: modpacks to create a server from,
//! or mods to add to one.

use crate::pages::{MEMORY_CHOICES_MB, memory_index, memory_labels};
use crate::state::{AppState, Page};
use crate::{format, runtime, widgets};
use baleya_core::curseforge::NO_KEY;
use baleya_core::eula::EULA_URL;
use baleya_core::modpack::{ModpackInstall, ModpackSource};
use baleya_core::source::{
    self, PackVersion, ProjectHit, ProjectKind, SearchQuery, SortBy, Source,
};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IndexPath, Sizable as _, StyledExt as _, WindowExt as _,
};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::time::Duration;

const PAGE_SIZE: usize = 20;
const SORTS: [(SortBy, &str); 3] = [
    (SortBy::Relevance, "Relevance"),
    (SortBy::Downloads, "Downloads"),
    (SortBy::Updated, "Updated"),
];

pub struct DiscoverPage {
    state: Entity<AppState>,
    /// The server mods are added to; `None` browses modpacks.
    target: Option<String>,
    query: Entity<InputState>,
    source: Source,
    sort: SortBy,
    hits: Vec<ProjectHit>,
    total: usize,
    loading: bool,
    error: Option<SharedString>,
    request: u64,
    _debounce: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl DiscoverPage {
    pub fn new(
        state: Entity<AppState>,
        target: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = if target.is_some() {
            "Search mods"
        } else {
            "Search modpacks"
        };
        let query = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let on_query = cx.subscribe_in(
            &query,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    // Wait for a pause in typing before searching.
                    this._debounce = Some(cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(300))
                            .await;
                        let _ = this.update(cx, |this, cx| this.search(false, cx));
                    }));
                }
                InputEvent::PressEnter { .. } => this.search(false, cx),
                _ => {}
            },
        );
        let mut this = Self {
            state,
            target,
            query,
            source: Source::Modrinth,
            sort: SortBy::Relevance,
            hits: Vec::new(),
            total: 0,
            loading: false,
            error: None,
            request: 0,
            _debounce: None,
            _subscriptions: vec![on_query],
        };
        this.search(false, cx);
        this
    }

    pub fn target(&self) -> Option<&String> {
        self.target.as_ref()
    }

    fn kind(&self) -> ProjectKind {
        if self.target.is_some() {
            ProjectKind::Mod
        } else {
            ProjectKind::Modpack
        }
    }

    /// Runs the search. With `more`, appends the next page instead.
    fn search(&mut self, more: bool, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let launcher = state.launcher().clone();
        let server = self
            .target
            .as_ref()
            .and_then(|id| state.server(id))
            .cloned();
        let query = SearchQuery {
            text: self.query.read(cx).value().to_string(),
            kind: self.kind(),
            game_version: server.as_ref().map(|s| s.game_version.clone()),
            loader: server.as_ref().map(|s| s.loader),
            sort: self.sort,
            offset: if more { self.hits.len() } else { 0 },
            limit: PAGE_SIZE,
        };
        self.request += 1;
        let request = self.request;
        self.loading = true;
        self.error = None;
        cx.notify();
        let source = self.source;
        let fetch = runtime::run(async move { source::search(&launcher, source, &query).await });
        cx.spawn(async move |this, cx| {
            let result = fetch.await;
            let _ = this.update(cx, |this, cx| {
                if this.request != request {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(page) => {
                        if !more {
                            this.hits.clear();
                        }
                        this.hits.extend(page.hits);
                        this.total = page.total;
                    }
                    Err(error) => {
                        this.hits.clear();
                        this.total = 0;
                        this.error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install(&mut self, hit: &ProjectHit, window: &mut Window, cx: &mut Context<Self>) {
        match &self.target {
            Some(server_id) => {
                let server_id = server_id.clone();
                let (source, id, title) = (hit.source, hit.project_id.clone(), hit.title.clone());
                self.state
                    .update(cx, |s, cx| s.install_mod(&server_id, source, id, title, cx));
            }
            None => {
                let state = self.state.clone();
                let hit = hit.clone();
                let form = cx.new(|cx| ModpackForm::new(state, hit.clone(), window, cx));
                window.open_dialog(cx, move |dialog, _, _| {
                    dialog
                        .title(format!("Install {}", hit.title))
                        .w(px(480.))
                        .child(form.clone())
                });
            }
        }
    }

    fn row(
        &self,
        hit: &ProjectHit,
        installed: bool,
        installing: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let launcher = self.state.read(cx).launcher().clone();
        let icon =
            widgets::project_icon(&launcher, hit.icon_url.as_deref(), &hit.title, px(64.), cx);
        let theme = cx.theme().clone();
        let hit_for_click = hit.clone();
        let button =
            if installed {
                Button::new(SharedString::from(format!("install-{}", hit.project_id)))
                    .outline()
                    .icon(Icon::new(Lucide::Check))
                    .label("Installed")
                    .disabled(true)
            } else {
                Button::new(SharedString::from(format!("install-{}", hit.project_id)))
                    .primary()
                    .icon(Icon::new(Lucide::Download))
                    .label(if self.target.is_some() {
                        "Install"
                    } else {
                        "Create server"
                    })
                    .loading(installing)
                    .disabled(installing)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.install(&hit_for_click, window, cx)
                    }))
            };
        h_flex()
            .id(SharedString::from(format!("hit-{}", hit.project_id)))
            .gap_4()
            .p_4()
            .items_start()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .child(icon)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_baseline()
                            .child(div().font_semibold().truncate().child(hit.title.clone()))
                            .when(!hit.author.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .flex_none()
                                        .child(format!("by {}", hit.author)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .line_clamp(2)
                            .child(hit.description.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .pt_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            // ATLauncher has no download counts.
                            .when(hit.downloads > 0, |this| {
                                this.child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(Icon::new(Lucide::Download).xsmall())
                                        .child(format::downloads(hit.downloads)),
                                )
                            })
                            .when(!hit.categories.is_empty(), |this| {
                                this.child(hit.categories.join(", "))
                            }),
                    ),
            )
            .child(div().flex_none().child(button))
            .into_any_element()
    }
}

impl Render for DiscoverPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let server = self
            .target
            .as_ref()
            .and_then(|id| state.server(id))
            .cloned();
        let installed: std::collections::HashSet<(Source, String)> = server
            .as_ref()
            .map(|s| {
                s.mods
                    .values()
                    .filter_map(|m| Some((m.source, m.project_id.clone()?)))
                    .collect()
            })
            .unwrap_or_default();
        let theme = cx.theme().clone();

        let (title, subtitle) = match &server {
            Some(server) => (
                format!("Add mods to {}", server.name),
                format!(
                    "{} mods for {} {}",
                    self.source, server.loader, server.game_version
                ),
            ),
            None => (
                "Discover modpacks".to_string(),
                format!("Modpacks that run on a server, from {}", self.source),
            ),
        };
        let back: AnyElement = match &server {
            Some(server) => {
                let state = self.state.clone();
                let id = server.id.clone();
                Button::new("back")
                    .outline()
                    .icon(Icon::new(Lucide::ArrowLeft))
                    .label("Back to server")
                    .on_click(move |_, _, cx| {
                        state.update(cx, |s, cx| s.navigate(Page::Server(id.clone()), cx))
                    })
                    .into_any_element()
            }
            None => div().into_any_element(),
        };

        let rows: Vec<AnyElement> = self
            .hits
            .clone()
            .iter()
            .map(|hit| {
                let busy = self
                    .state
                    .read(cx)
                    .is_installing(hit.source, &hit.project_id);
                let done = installed.contains(&(hit.source, hit.project_id.clone()));
                self.row(hit, done, busy, cx)
            })
            .collect();
        let sort_index = SORTS.iter().position(|(s, _)| *s == self.sort).unwrap_or(0);
        let sources = Source::hosting(self.kind());
        let source_index = sources.iter().position(|s| *s == self.source).unwrap_or(0);
        let more = self.hits.len() < self.total;
        let missing_key = self.error.as_ref().is_some_and(|e| e.contains(NO_KEY));

        v_flex()
            .size_full()
            .p_6()
            .gap_4()
            .child(widgets::page_header(title, Some(subtitle.into()), back, cx))
            .child(
                h_flex().child(
                    TabBar::new("source")
                        .segmented()
                        .selected_index(source_index)
                        .on_click(cx.listener(move |this, index: &usize, _, cx| {
                            this.source = Source::hosting(this.kind())[*index];
                            this.search(false, cx);
                        }))
                        .children(sources.iter().map(|s| Tab::new().label(s.name()))),
                ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div().flex_1().child(
                            Input::new(&self.query)
                                .prefix(Icon::new(Lucide::Search))
                                .cleanable(true),
                        ),
                    )
                    .child(
                        TabBar::new("sort")
                            .segmented()
                            .selected_index(sort_index)
                            .on_click(cx.listener(|this, index: &usize, _, cx| {
                                this.sort = SORTS[*index].0;
                                this.search(false, cx);
                            }))
                            .children(SORTS.iter().map(|(_, label)| Tab::new().label(*label))),
                    ),
            )
            .child(
                v_flex()
                    .id("results")
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .overflow_y_scrollbar()
                    .when(missing_key, |this| {
                        this.child(widgets::empty_state(
                            gpui_kit::component::IconName::Info,
                            "CurseForge is not available in this build",
                            "CurseForge only answers apps that send an API key, and this build \
                             was compiled without one. Release builds include it.",
                            None,
                            cx,
                        ))
                    })
                    .when_some(
                        self.error.clone().filter(|_| !missing_key),
                        |this, error| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(theme.danger)
                                    .child(format!("Search failed: {error}")),
                            )
                        },
                    )
                    .when(
                        rows.is_empty() && !self.loading && self.error.is_none(),
                        |this| {
                            this.child(widgets::empty_state(
                                gpui_kit::component::IconName::Search,
                                "Nothing found",
                                "Try different words.",
                                None,
                                cx,
                            ))
                        },
                    )
                    .children(rows)
                    .child(
                        h_flex()
                            .justify_center()
                            .py_2()
                            .when(self.loading, |this| this.child(Spinner::new()))
                            .when(!self.loading && more, |this| {
                                this.child(
                                    Button::new("more").outline().label("Show more").on_click(
                                        cx.listener(|this, _, _, cx| this.search(true, cx)),
                                    ),
                                )
                            }),
                    ),
            )
    }
}

/// The dialog shown before creating a server from a modpack.
pub struct ModpackForm {
    state: Entity<AppState>,
    hit: ProjectHit,
    versions: Vec<PackVersion>,
    version: Entity<SelectState<Vec<SharedString>>>,
    name: Entity<InputState>,
    memory: Entity<SelectState<Vec<SharedString>>>,
    eula: bool,
    loading: bool,
    error: Option<SharedString>,
}

impl ModpackForm {
    fn new(
        state: Entity<AppState>,
        hit: ProjectHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let version = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let name = cx.new(|cx| InputState::new(window, cx).default_value(hit.title.clone()));
        let memory = cx.new(|cx| {
            // Modpacks usually need more memory than a plain server.
            SelectState::new(
                memory_labels(),
                Some(IndexPath::default().row(memory_index(6144))),
                window,
                cx,
            )
        });
        let launcher = state.read(cx).launcher().clone();
        let (source, project) = (hit.source, hit.project_id.clone());
        let fetch =
            runtime::run(
                async move { source::modpack_versions(&launcher, source, &project).await },
            );
        cx.spawn_in(window, async move |this, cx| {
            let result = fetch.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(versions) => {
                        let labels: Vec<SharedString> = versions
                            .iter()
                            .map(|v| {
                                let target = [v.loaders.join(", "), v.game_versions.join(", ")]
                                    .into_iter()
                                    .filter(|s| !s.is_empty())
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                if target.is_empty() {
                                    v.version_number.clone().into()
                                } else {
                                    format!("{} · {target}", v.version_number).into()
                                }
                            })
                            .collect();
                        let selected = (!versions.is_empty()).then(IndexPath::default);
                        this.versions = versions;
                        this.version.update(cx, |select, cx| {
                            select.set_items(labels, window, cx);
                            select.set_selected_index(selected, window, cx);
                        });
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not load versions: {error:#}").into())
                    }
                }
                cx.notify();
            });
        })
        .detach();
        Self {
            state,
            hit,
            versions: Vec::new(),
            version,
            name,
            memory,
            eula: false,
            loading: true,
            error: None,
        }
    }

    fn selected_version(&self, cx: &App) -> Option<&PackVersion> {
        let index = self.version.read(cx).selected_index(cx)?;
        self.versions.get(index.row)
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(version) = self.selected_version(cx).cloned() else {
            return;
        };
        let name = self.name.read(cx).value().trim().to_string();
        let memory_index = self.memory.read(cx).selected_index(cx).map_or(3, |i| i.row);
        let request = ModpackInstall {
            source: ModpackSource::Remote {
                source: self.hit.source,
                project_id: self.hit.project_id.clone(),
                version_id: version.id,
            },
            name: (!name.is_empty()).then_some(name),
            memory_mb: MEMORY_CHOICES_MB.get(memory_index).copied().unwrap_or(6144),
            accept_eula: self.eula,
        };
        let title = self.hit.title.clone();
        self.state
            .update(cx, |s, cx| s.install_modpack(request, title, cx));
        window.close_dialog(cx);
    }
}

impl Render for ModpackForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let can_create = self.eula && self.selected_version(cx).is_some();
        v_flex()
            .gap_4()
            .child(
                Form::new()
                    .child(Field::new().label("Version").child(
                        Select::new(&self.version).placeholder(if self.loading {
                            "Loading…"
                        } else {
                            "No versions"
                        }),
                    ))
                    .child(
                        Field::new()
                            .label("Server name")
                            .child(Input::new(&self.name)),
                    )
                    .child(
                        Field::new()
                            .label("Memory")
                            .child(Select::new(&self.memory)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Checkbox::new("pack-eula")
                            .label("I agree to the Minecraft EULA")
                            .checked(self.eula)
                            .on_change(cx.listener(|this, value: &bool, _, cx| {
                                this.eula = *value;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pack-eula-link")
                            .link()
                            .label("Read it")
                            .on_click(|_, _, cx| cx.open_url(EULA_URL)),
                    ),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .pt_2()
                    .child(
                        Button::new("pack-cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("pack-create")
                            .primary()
                            .label("Create server")
                            .disabled(!can_create)
                            .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                    ),
            )
    }
}
