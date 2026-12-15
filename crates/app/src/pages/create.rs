//! The "New server" dialog: name, Minecraft version, loader, loader version,
//! memory and the EULA. It can also start from a modpack file instead (Modrinth `.mrpack` or
//! CurseForge `.zip`).

use crate::pages::{MEMORY_CHOICES_MB, memory_index, memory_labels};
use crate::state::AppState;
use crate::system::runtime;
use crate::ui::widgets;
use baleya_core::content::modpack::{ModpackInstall, ModpackSource};
use baleya_core::server::mojang::GameVersion;
use baleya_core::{Loader, LoaderVersion, NewServer, server::loader, server::mojang};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, Sizable as _, WindowExt as _};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// One line on what each loader is for, shown under the loader tabs.
fn loader_hint(loader: Loader) -> &'static str {
    match loader {
        Loader::Vanilla => "Plain Minecraft with no mods. Players join with the normal game.",
        Loader::Fabric => {
            "Light and quick to update; most performance and utility mods. \
             Players need Fabric and the same mods."
        }
        Loader::Quilt => {
            "A fork of Fabric that runs most Fabric mods. \
             Players need Quilt and the same mods."
        }
        Loader::Forge => {
            "The classic loader, with the big content mods, especially for 1.12 \
             and older. Players need Forge and the same mods."
        }
        Loader::NeoForge => {
            "Forge's successor for Minecraft 1.20.2 and newer; most new big mods. \
             Players need NeoForge and the same mods."
        }
    }
}

pub struct CreateServerForm {
    state: Entity<AppState>,
    name: Entity<InputState>,
    /// Every version Mojang lists, snapshots included.
    all_versions: Vec<GameVersion>,
    /// The versions in the select, in the same order.
    shown_versions: Vec<String>,
    show_snapshots: bool,
    game_version: Entity<SelectState<Vec<SharedString>>>,
    loader: Loader,
    loader_version: Entity<SelectState<Vec<SharedString>>>,
    loader_versions: Vec<LoaderVersion>,
    memory: Entity<SelectState<Vec<SharedString>>>,
    eula: bool,
    loading_versions: bool,
    /// Ignores loader-version results that arrive after a newer request.
    request: u64,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl CreateServerForm {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("My server"));
        let game_version =
            cx.new(|cx| SelectState::new(Vec::new(), None, window, cx).searchable(true));
        let loader_version = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let memory = cx.new(|cx| {
            SelectState::new(
                memory_labels(),
                Some(IndexPath::default().row(memory_index(
                    baleya_core::server::instance::DEFAULT_MEMORY_MB,
                ))),
                window,
                cx,
            )
        });
        let on_version = cx.subscribe_in(
            &game_version,
            window,
            |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(_) = event;
                this.load_loader_versions(window, cx);
            },
        );
        let eula = state.read(cx).prefs.eula_agreed;

        let mut this = Self {
            state,
            name,
            all_versions: Vec::new(),
            shown_versions: Vec::new(),
            show_snapshots: false,
            game_version,
            loader: Loader::Vanilla,
            loader_version,
            loader_versions: Vec::new(),
            memory,
            eula,
            loading_versions: true,
            request: 0,
            error: None,
            _subscriptions: vec![on_version],
        };
        this.load_game_versions(window, cx);
        this
    }

    fn launcher(&self, cx: &App) -> baleya_core::Launcher {
        self.state.read(cx).launcher().clone()
    }

    fn load_game_versions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let launcher = self.launcher(cx);
        let versions = runtime::run(async move { mojang::game_versions(&launcher).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = versions.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(versions) => {
                        this.all_versions = versions;
                        this.fill_game_versions(window, cx);
                    }
                    Err(error) => {
                        this.loading_versions = false;
                        this.error =
                            Some(format!("Could not load Minecraft versions: {error:#}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Puts the versions in the select, with or without snapshots, keeping the
    /// selected version when it is still listed.
    fn fill_game_versions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let previous = self.selected_game_version(cx);
        let shown: Vec<&GameVersion> = self
            .all_versions
            .iter()
            .filter(|v| v.release || self.show_snapshots)
            .collect();
        let labels: Vec<SharedString> = shown
            .iter()
            .map(|v| {
                if v.release {
                    v.id.clone().into()
                } else {
                    format!("{} (snapshot)", v.id).into()
                }
            })
            .collect();
        self.shown_versions = shown.iter().map(|v| v.id.clone()).collect();
        let index = previous
            .and_then(|p| self.shown_versions.iter().position(|v| *v == p))
            .unwrap_or(0);
        let selected = (!labels.is_empty()).then(|| IndexPath::default().row(index));
        self.game_version.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(selected, window, cx);
        });
        self.load_loader_versions(window, cx);
    }

    fn selected_game_version(&self, cx: &App) -> Option<String> {
        let index = self.game_version.read(cx).selected_index(cx)?;
        self.shown_versions.get(index.row).cloned()
    }

    fn load_loader_versions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loader_versions.clear();
        self.loader_version
            .update(cx, |select, cx| select.set_items(Vec::new(), window, cx));
        self.error = None;
        let Some(game_version) = self.selected_game_version(cx) else {
            return;
        };
        if self.loader == Loader::Vanilla {
            self.loading_versions = false;
            cx.notify();
            return;
        }
        self.loading_versions = true;
        self.request += 1;
        let request = self.request;
        let launcher = self.launcher(cx);
        let target = self.loader;
        let fetch =
            runtime::run(async move { loader::versions(&launcher, target, &game_version).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = fetch.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.request != request {
                    return;
                }
                this.loading_versions = false;
                match result {
                    Ok(versions) => {
                        let default = loader::default_version(&versions).map(|v| v.id.clone());
                        let labels: Vec<SharedString> = versions
                            .iter()
                            .map(|v| {
                                let mut label = v.id.clone();
                                if v.recommended {
                                    label.push_str(" (recommended)");
                                } else if !v.stable {
                                    label.push_str(" (beta)");
                                }
                                label.into()
                            })
                            .collect();
                        let selected = default
                            .and_then(|d| versions.iter().position(|v| v.id == d))
                            .map(|i| IndexPath::default().row(i));
                        this.loader_versions = versions;
                        this.loader_version.update(cx, |select, cx| {
                            select.set_items(labels, window, cx);
                            select.set_selected_index(selected, window, cx);
                        });
                    }
                    Err(error) => {
                        this.error =
                            Some(format!("Could not load {target} versions: {error:#}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn selected_loader_version(&self, cx: &App) -> Option<String> {
        let index = self.loader_version.read(cx).selected_index(cx)?;
        self.loader_versions.get(index.row).map(|v| v.id.clone())
    }

    fn memory_mb(&self, cx: &App) -> u32 {
        let index = self.memory.read(cx).selected_index(cx).map_or(2, |i| i.row);
        MEMORY_CHOICES_MB.get(index).copied().unwrap_or(4096)
    }

    fn can_create(&self, cx: &App) -> bool {
        self.eula
            && self.selected_game_version(cx).is_some()
            && (self.loader == Loader::Vanilla || self.selected_loader_version(cx).is_some())
    }

    /// Remembers the agreement, so the next dialog does not ask again.
    fn remember_eula(&self, cx: &mut Context<Self>) {
        if self.eula {
            self.state.update(cx, |s, _| s.agree_to_eula());
        }
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(game_version) = self.selected_game_version(cx) else {
            return;
        };
        let typed = self.name.read(cx).value().trim().to_string();
        let name = if typed.is_empty() {
            format!("{} {}", self.loader, game_version)
        } else {
            typed
        };
        let new = NewServer {
            name,
            game_version,
            loader: self.loader,
            loader_version: self.selected_loader_version(cx),
            memory_mb: self.memory_mb(cx),
            accept_eula: self.eula,
        };
        self.remember_eula(cx);
        self.state.update(cx, |s, cx| s.create_server(new, cx));
        window.close_dialog(cx);
    }

    fn import_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a modpack (.mrpack or CurseForge .zip)".into()),
        });
        let memory_mb = self.memory_mb(cx);
        // Without the agreement the server is made anyway; its page asks for
        // the agreement before the first start.
        let accept_eula = self.eula;
        self.remember_eula(cx);
        let state = self.state.clone();
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let title = path
                .file_stem()
                .map_or("modpack".into(), |s| s.to_string_lossy().to_string());
            let _ = cx.update(|window, cx| {
                state.update(cx, |s, cx| {
                    s.install_modpack(
                        ModpackInstall {
                            source: ModpackSource::File(path),
                            name: None,
                            memory_mb,
                            accept_eula,
                        },
                        title,
                        cx,
                    )
                });
                window.close_dialog(cx);
            });
        })
        .detach();
    }
}

impl Render for CreateServerForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let loader_index = Loader::ALL
            .iter()
            .position(|l| *l == self.loader)
            .unwrap_or(0);
        let no_loader_versions = self.loader != Loader::Vanilla
            && !self.loading_versions
            && self.loader_versions.is_empty();
        let snapshot = self
            .selected_game_version(cx)
            .and_then(|id| self.all_versions.iter().find(|v| v.id == id))
            .is_some_and(|v| !v.release);
        let agreed_before = self.state.read(cx).prefs.eula_agreed;

        v_flex()
            .gap_4()
            .child(
                Form::new()
                    .child(Field::new().label("Name").child(Input::new(&self.name)))
                    .child(
                        Field::new().label("Minecraft version").child(
                            v_flex()
                                .w_full()
                                .gap_2()
                                .child(
                                    Select::new(&self.game_version)
                                        .placeholder("Loading versions…"),
                                )
                                .child(
                                    Checkbox::new("snapshots")
                                        .small()
                                        .label("Show snapshots (test versions of the next update)")
                                        .checked(self.show_snapshots)
                                        .on_change(cx.listener(
                                            |this, value: &bool, window, cx| {
                                                this.show_snapshots = *value;
                                                this.fill_game_versions(window, cx);
                                                cx.notify();
                                            },
                                        )),
                                ),
                        ),
                    )
                    .child(
                        Field::new()
                            .label("Mod loader")
                            .description(loader_hint(self.loader))
                            .child(
                                TabBar::new("loader")
                                    .segmented()
                                    .selected_index(loader_index)
                                    .on_click(cx.listener(|this, index: &usize, window, cx| {
                                        this.loader = Loader::ALL[*index];
                                        this.load_loader_versions(window, cx);
                                    }))
                                    .children(
                                        Loader::ALL
                                            .iter()
                                            .map(|l| Tab::new().label(l.display_name())),
                                    ),
                            ),
                    )
                    .when(self.loader != Loader::Vanilla, |form| {
                        form.child(
                            Field::new()
                                .label(format!("{} version", self.loader))
                                .child(Select::new(&self.loader_version).placeholder(
                                    if self.loading_versions {
                                        "Loading…"
                                    } else {
                                        "No versions"
                                    },
                                ))
                                .when(no_loader_versions, |field| {
                                    field.description(if snapshot {
                                        format!(
                                            "{} has no builds for this snapshot. \
                                             Fabric and Quilt support most snapshots.",
                                            self.loader
                                        )
                                    } else {
                                        format!(
                                            "{} has no builds for this Minecraft version.",
                                            self.loader
                                        )
                                    })
                                }),
                        )
                    })
                    .child(
                        Field::new()
                            .label("Memory")
                            .child(Select::new(&self.memory)),
                    ),
            )
            .child(widgets::eula_row(
                "eula",
                agreed_before,
                self.eula,
                cx.listener(|this, value: &bool, _, cx| {
                    this.eula = *value;
                    cx.notify();
                }),
                cx,
            ))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(
                h_flex()
                    .justify_between()
                    .pt_2()
                    .child(
                        Button::new("import-mrpack")
                            .ghost()
                            .icon(Icon::new(Lucide::FileUp))
                            .label("Import modpack file…")
                            .tooltip("Create the server from a .mrpack or CurseForge .zip")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.import_file(window, cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("cancel")
                                    .label("Cancel")
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                            .child(
                                Button::new("create")
                                    .primary()
                                    .label("Create")
                                    .disabled(!self.can_create(cx))
                                    .when(!self.eula, |b| b.tooltip("Agree to the EULA first"))
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.create(window, cx)),
                                    ),
                            ),
                    ),
            )
    }
}
