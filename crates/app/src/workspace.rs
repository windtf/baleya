//! The window's root view: navigation sidebar on the left, the current page on
//! the right.

use crate::appearance::Appearance;
use crate::pages::{discover::DiscoverPage, server::ServerPage, servers};
use crate::state::{AppState, Page, RunStatus};
use crate::widgets;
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
            cx.notify();
        });
        window.on_window_should_close(cx, {
            let state = state.clone();
            move |_, cx| {
                state.update(cx, |s, _| s.stop_all_and_wait());
                true
            }
        });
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
            Page::Servers => {}
        }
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
        let theme = cx.theme();
        Sidebar::new("sidebar")
            .w(px(232.))
            .header(
                SidebarHeader::new().child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .size_7()
                                .rounded(theme.radius)
                                .bg(theme.primary)
                                .text_color(theme.primary_foreground)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(Lucide::Blocks).small()),
                        )
                        .child(div().flex_1().font_semibold().child("Baleya"))
                        .child(theme_button),
                ),
            )
            .child(
                SidebarGroup::new("Library").child(SidebarMenu::new().children([
                    nav("Servers", Lucide::Server, Page::Servers, &self.state),
                    nav(
                        "Discover modpacks",
                        Lucide::Compass,
                        Page::DiscoverModpacks,
                        &self.state,
                    ),
                ])),
            )
            .when(live > 0, |this| {
                this.child(SidebarGroup::new("Running").child(servers))
            })
            .footer(SidebarFooter::new().child(self.jobs_panel(jobs, cx)))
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
                            .when(job.error.is_some(), |this| {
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
                    .map(|this| match &job.error {
                        Some(error) => this.child(
                            div()
                                .text_xs()
                                .text_color(theme.danger)
                                .line_clamp(3)
                                .child(error.clone()),
                        ),
                        None => this
                            .child(
                                Progress::new(SharedString::from(format!("job-{id}")))
                                    .value(job.progress.fraction.map_or(0.0, |f| f * 100.0)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(job.progress.message.clone()),
                            ),
                    })
            }))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.state.read(cx).page.clone();
        let content: AnyElement = match page {
            Page::Servers => servers::render(&self.state, window, cx).into_any_element(),
            Page::Server(_) => match &self.server_page {
                Some(page) => page.clone().into_any_element(),
                None => div().into_any_element(),
            },
            Page::DiscoverModpacks | Page::DiscoverMods(_) => match &self.discover {
                Some(page) => page.clone().into_any_element(),
                None => div().into_any_element(),
            },
        };
        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.sidebar(cx))
            .child(v_flex().flex_1().min_w_0().h_full().child(content))
    }
}
