//! The window's root view: navigation sidebar on the left, the current page on
//! the right.

use crate::pages::{discover::DiscoverPage, server::ServerPage};
use crate::state::{AppState, JobState, Page, RunStatus, UpdateState};
use crate::ui::appearance::Appearance;
use crate::ui::widgets;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::sidebar::{
    Sidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

actions!(baleya, [Quit]);

pub struct Workspace {
    state: Entity<AppState>,
    appearance: Appearance,
    server_page: Option<Entity<ServerPage>>,
    discover: Option<Entity<DiscoverPage>>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe_in(&state, window, |this, state, window, cx| {
            if let Some((message, is_error)) = state.update(cx, |s, _| s.take_notice()) {
                let kind = if is_error {
                    NotificationType::Error
                } else {
                    NotificationType::Success
                };
                window.push_notification((kind, message), cx);
            }
            this.sync_page(window, cx);
            // Quitting, and the last server has exited: close, which quits
            // (after installing an update, if one is waiting).
            let done = {
                let state = state.read(cx);
                state.quitting && state.live_servers().is_empty()
            };
            if done && state.update(cx, |s, cx| s.finish_quit(cx)) {
                window.remove_window();
            }
            cx.notify();
        });
        // Closing the window stops the servers first; the window stays open,
        // showing their progress, until all have exited.
        window.on_window_should_close(cx, {
            let state = state.clone();
            move |_, cx| state.update(cx, |s, cx| s.begin_quit(cx))
        });
        // Quitting some other way (the macOS Dock, logging out) cannot wait
        // for the window, so it blocks until the servers have stopped.
        cx.on_app_quit({
            let state = state.clone();
            move |_, cx| {
                state.update(cx, |s, _| s.stop_all_and_wait());
                async {}
            }
        })
        .detach();
        let appearance = state.read(cx).prefs.appearance;
        appearance.apply(window, cx);
        // Follow the system when it switches between light and dark.
        let follow = cx.observe_window_appearance(window, |this, window, cx| {
            if this.appearance == Appearance::System {
                this.appearance.apply(window, cx);
            }
        });
        let mut this = Self {
            state,
            appearance,
            server_page: None,
            discover: None,
            _subscriptions: vec![observe, follow],
        };
        this.sync_page(window, cx);
        this
    }

    /// Creates or replaces the page entity when navigation changed.
    fn sync_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.state.read(cx).page.clone();
        match &page {
            Page::Server(id) => {
                let current = self
                    .server_page
                    .as_ref()
                    .map(|p| p.read(cx).server_id().to_string());
                if current.as_deref() != Some(id.as_str()) {
                    let state = self.state.clone();
                    let id = id.clone();
                    self.server_page = Some(cx.new(|cx| ServerPage::new(state, id, window, cx)));
                }
            }
            Page::DiscoverModpacks | Page::DiscoverMods(_) => {
                let target = match &page {
                    Page::DiscoverMods(id) => Some(id.clone()),
                    _ => None,
                };
                let current = self.discover.as_ref().map(|d| d.read(cx).target().cloned());
                if current != Some(target.clone()) {
                    let state = self.state.clone();
                    self.discover = Some(cx.new(|cx| DiscoverPage::new(state, target, window, cx)));
                }
            }
            Page::Servers | Page::Guide => {}
        }
    }

    /// The Quit action (Cmd+Q): the same as closing the window.
    fn quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.update(cx, |s, cx| s.begin_quit(cx)) {
            window.remove_window();
        }
    }

    /// Covers the window while servers stop before Baleya quits.
    fn quit_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let live = self.state.read(cx).live_servers();
        let updating = matches!(self.state.read(cx).update, UpdateState::Ready(..));
        let state = self.state.clone();
        let cancel_state = self.state.clone();
        div()
            .id("quit-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .bg(theme.background.opacity(0.85))
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .w(px(420.))
                    .gap_3()
                    .p_6()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .shadow_lg()
                    .child(div().text_lg().font_semibold().child("Stopping servers…"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(if updating {
                                "Each server saves its world and stops. Then Baleya \
                                 updates and restarts."
                            } else {
                                "Each server saves its world and stops. Baleya quits \
                                 when they are done."
                            }),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .children(live.into_iter().map(|(name, status)| {
                                h_flex()
                                    .justify_between()
                                    .gap_2()
                                    .text_sm()
                                    .child(div().truncate().child(name))
                                    .child(widgets::status_badge(status, cx))
                            })),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(
                                Button::new("cancel-quit")
                                    .label("Keep Baleya open")
                                    .on_click(move |_, _, cx| {
                                        cancel_state.update(cx, |s, cx| s.cancel_quit(cx))
                                    }),
                            )
                            .child(
                                Button::new("force-quit")
                                    .danger()
                                    .label("Quit now")
                                    .tooltip(
                                        "End the servers now. Play since the last save is lost.",
                                    )
                                    .on_click(move |_, _, cx| {
                                        state.update(cx, |s, cx| s.force_stop_all(cx))
                                    }),
                            ),
                    ),
            )
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_button = self.theme_button(cx);
        let state = self.state.read(cx);
        let page = state.page.clone();
        let nav = |label: &'static str, icon: Lucide, target: Page, state: &Entity<AppState>| {
            let state = state.clone();
            let active = page == target
                || (target == Page::Servers
                    && matches!(page, Page::Server(_) | Page::DiscoverMods(_)));
            SidebarMenuItem::new(label)
                .icon(Icon::new(icon))
                .active(active)
                .on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| s.navigate(target.clone(), cx));
                })
        };

        // Every server is on the Servers page; the sidebar lists only the ones
        // running (or that crashed), to get back to their consoles quickly.
        let mut servers = SidebarMenu::new();
        let mut live = 0;
        for server in &state.servers {
            let id = server.id.clone();
            let status = state.status(&id);
            if !(status.is_live() || status == RunStatus::Crashed) {
                continue;
            }
            live += 1;
            let target = Page::Server(id.clone());
            let active = page == target || page == Page::DiscoverMods(id.clone());
            let handle = self.state.clone();
            servers = servers.child(
                SidebarMenuItem::new(server.name.clone())
                    .id(SharedString::from(format!("nav-{id}")))
                    .active(active)
                    .on_click(move |_, _, cx| {
                        handle.update(cx, |s, cx| s.navigate(target.clone(), cx));
                    })
                    .when(status.is_live() || status == RunStatus::Crashed, |item| {
                        item.suffix(move |_, cx| widgets::status_badge(status, cx))
                    }),
            );
        }

        let jobs = state.jobs.clone();
        Sidebar::new("sidebar")
            .w(px(232.))
            .header(
                SidebarHeader::new().child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .child(widgets::logo(px(30.), cx))
                        .child(div().flex_1().font_semibold().child("Baleya"))
                        .child(theme_button),
                ),
            )
            .child(
                SidebarGroup::new("Library").child(SidebarMenu::new().children([
                    nav("Realms", Lucide::Server, Page::Servers, &self.state),
                    nav(
                        "Discover modpacks",
                        Lucide::Compass,
                        Page::DiscoverModpacks,
                        &self.state,
                    ),
                    nav("Guide", Lucide::BookOpen, Page::Guide, &self.state),
                ])),
            )
            .when(live > 0, |this| {
                this.child(SidebarGroup::new("Running").child(servers))
            })
            .footer(
                SidebarFooter::new().child(
                    v_flex()
                        .w_full()
                        .gap_3()
                        .children(self.update_card(cx))
                        .child(self.jobs_panel(jobs, cx))
                        .children(self.account_row(cx)),
                ),
            )
    }

    /// A newer Baleya: what it is, and a button to install it.
    fn update_card(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let update = self.state.read(cx).update.clone();
        let version = update.version()?.to_string();
        let theme = cx.theme().clone();
        let state = self.state.clone();
        let button = |label: &'static str| {
            Button::new("update")
                .small()
                .primary()
                .icon(Icon::new(Lucide::Download))
                .label(label)
                .tooltip("Running servers save and stop first.")
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.install_update(cx)))
        };
        let body: AnyElement = match &update {
            UpdateState::None => return None,
            UpdateState::Available(_) => button("Update and restart").into_any_element(),
            UpdateState::Downloading(_, share) => Progress::new("update-progress")
                .value(share.map_or(0.0, |f| f * 100.0))
                .into_any_element(),
            UpdateState::Ready(..) => div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Restarting…")
                .into_any_element(),
            UpdateState::Failed(_, error) => v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.danger)
                        .line_clamp(3)
                        .child(error.clone()),
                )
                .child(button("Try again"))
                .into_any_element(),
        };
        let title = match &update {
            UpdateState::Downloading(..) => format!("Downloading Baleya {version}"),
            _ => format!("Baleya {version} is out"),
        };
        Some(
            v_flex()
                .w_full()
                .gap_2()
                .p_3()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(div().text_xs().font_medium().child(title))
                .child(body),
        )
    }

    /// Who is signed in, with Sign out.
    fn account_row(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let profile = self.state.read(cx).profile()?.clone();
        let theme = cx.theme().clone();
        let state = self.state.clone();
        Some(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .truncate()
                        .child(profile.name.clone()),
                )
                .child(
                    Button::new("sign-out")
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(Lucide::LogOut))
                        .label("Sign out")
                        .on_click(move |_, _, cx| state.update(cx, |s, cx| s.sign_out(cx))),
                ),
        )
    }

    /// Cycles the theme: same as system, light, dark.
    fn theme_button(&self, cx: &mut Context<Self>) -> Button {
        let icon = match self.appearance {
            Appearance::System => Lucide::SunMoon,
            Appearance::Light => Lucide::Sun,
            Appearance::Dark => Lucide::Moon,
        };
        Button::new("theme")
            .ghost()
            .small()
            .icon(Icon::new(icon))
            .tooltip(self.appearance.label())
            .on_click(cx.listener(|this, _, window, cx| {
                this.appearance = this.appearance.next();
                this.appearance.apply(window, cx);
                let appearance = this.appearance;
                this.state.update(cx, |s, _| {
                    s.prefs.appearance = appearance;
                    s.save_prefs();
                });
                cx.notify();
            }))
    }

    fn jobs_panel(&self, jobs: Vec<crate::state::Job>, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .w_full()
            .gap_3()
            .children(jobs.into_iter().map(|job| {
                let state = self.state.clone();
                let id = job.id;
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .truncate()
                                    .child(job.title.clone()),
                            )
                            .when(matches!(job.state, JobState::Failed(_)), |this| {
                                this.child(
                                    Button::new(SharedString::from(format!("dismiss-{id}")))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(Lucide::X))
                                        .on_click(move |_, _, cx| {
                                            state.update(cx, |s, cx| s.dismiss_job(id, cx))
                                        }),
                                )
                            }),
                    )
                    .map(|this| match &job.state {
                        JobState::Failed(error) => this.child(
                            div()
                                .text_xs()
                                .text_color(theme.danger)
                                .line_clamp(3)
                                .child(error.clone()),
                        ),
                        JobState::Running(progress) => this
                            .child(
                                Progress::new(SharedString::from(format!("job-{id}")))
                                    .value(progress.fraction.map_or(0.0, |f| f * 100.0)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(progress.message.clone()),
                            ),
                    })
            }))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.state.read(cx).page.clone();
        let content: AnyElement = match page {
            Page::Servers => {
                crate::pages::realms::render(&self.state, window, cx).into_any_element()
            }
            Page::Server(_) => match &self.server_page {
                Some(page) => page.clone().into_any_element(),
                None => div().into_any_element(),
            },
            Page::DiscoverModpacks | Page::DiscoverMods(_) => match &self.discover {
                Some(page) => page.clone().into_any_element(),
                None => div().into_any_element(),
            },
            Page::Guide => crate::pages::guide::render(&self.state, false, cx).into_any_element(),
        };
        let quitting = self.state.read(cx).quitting;
        let signed_out = self.state.read(cx).profile().is_none();
        if signed_out {
            let screen = if page == Page::Guide {
                crate::pages::guide::render(&self.state, true, cx).into_any_element()
            } else {
                crate::pages::signin::render(&self.state, cx).into_any_element()
            };
            // No sidebar here, so the update card floats in a corner.
            let update = self.update_card(cx).map(|card| {
                div()
                    .absolute()
                    .bottom_4()
                    .right_4()
                    .w(px(260.))
                    .child(card)
            });
            return div()
                .relative()
                .size_full()
                .text_color(cx.theme().foreground)
                .on_action(cx.listener(Self::quit))
                .child(screen)
                .children(update)
                .into_any_element();
        }
        h_flex()
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::quit))
            .child(self.sidebar(cx))
            .child(v_flex().flex_1().min_w_0().h_full().child(content))
            .when(quitting, |this| this.child(self.quit_overlay(cx)))
            .into_any_element()
    }
}
