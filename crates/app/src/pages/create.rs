//! The "New server" dialog: name, Minecraft version, loader, loader version,
//! memory and the EULA. It can also start from a modpack file instead (Modrinth `.mrpack` or
//! CurseForge `.zip`).

use crate::pages::{MEMORY_CHOICES_MB, memory_index, memory_labels};
use crate::runtime;
use crate::state::AppState;
use baleya_core::eula::EULA_URL;
use baleya_core::modpack::{ModpackInstall, ModpackSource};
use baleya_core::{Loader, LoaderVersion, NewServer, loader, mojang};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, WindowExt as _};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub struct CreateServerForm {
    state: Entity<AppState>,
    name: Entity<InputState>,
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
                Some(
                    IndexPath::default()
                        .row(memory_index(baleya_core::instance::DEFAULT_MEMORY_MB)),
                ),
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

        let mut this = Self {
            state,
            name,
            game_version,
            loader: Loader::Fabric,
            loader_version,
            loader_versions: Vec::new(),
            memory,
            eula: false,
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
        let versions = runtime::run(async move { mojang::release_versions(&launcher).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = versions.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(versions) => {
                        let items: Vec<SharedString> =
                            versions.into_iter().map(Into::into).collect();
                        this.game_version.update(cx, |select, cx| {
                            select.set_items(items, window, cx);
                            select.set_selected_index(Some(IndexPath::default()), window, cx);
                        });
                        this.load_loader_versions(window, cx);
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

    fn selected_game_version(&self, cx: &App) -> Option<String> {
        self.game_version
            .read(cx)
            .selected_value()
            .map(|v| v.to_string())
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
        let accept_eula = self.eula;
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

        v_flex()
            .gap_4()
            .child(
                Form::new()
                    .child(Field::new().label("Name").child(Input::new(&self.name)))
                    .child(
                        Field::new().label("Minecraft version").child(
                            Select::new(&self.game_version).placeholder("Loading versions…"),
                        ),
                    )
                    .child(
                        Field::new().label("Mod loader").child(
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
                                    field.description(format!(
                                        "{} has no builds for this Minecraft version.",
                                        self.loader
                                    ))
                                }),
                        )
                    })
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
                        Checkbox::new("eula")
                            .label("I agree to the Minecraft EULA")
                            .checked(self.eula)
                            .on_change(cx.listener(|this, value: &bool, _, cx| {
                                this.eula = *value;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("eula-link")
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
                    .justify_between()
                    .pt_2()
                    .child(
                        Button::new("import-mrpack")
                            .ghost()
                            .icon(Icon::new(Lucide::FileUp))
                            .label("Import modpack file…")
                            .disabled(!self.eula)
                            .tooltip("Create the server from a modpack file")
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
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.create(window, cx)),
                                    ),
                            ),
                    ),
            )
    }
}
