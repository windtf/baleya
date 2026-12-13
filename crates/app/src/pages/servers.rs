//! The home page: every server as a card.

use crate::pages::create::CreateServerForm;
use crate::state::{AppState, Page, RunStatus};
use crate::widgets;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::*;

pub fn render(state: &Entity<AppState>, _window: &mut Window, cx: &mut App) -> impl IntoElement {
    let launcher = state.read(cx).launcher().clone();
    let servers = state.read(cx).servers.clone();

    let new_button = |id: &'static str| {
        let state = state.clone();
        Button::new(id)
            .primary()
            .icon(Icon::new(Lucide::Plus))
            .label("New server")
            .on_click(move |_, window, cx| open_create_dialog(&state, window, cx))
    };

    let body: AnyElement = if servers.is_empty() {
        let state = state.clone();
        widgets::empty_state(
            gpui_kit::component::IconName::Inbox,
            "No servers yet",
            "Create a server from a Minecraft version and mod loader, or start from a modpack.",
            Some(
                h_flex()
                    .gap_2()
                    .child(new_button("new-server-empty"))
                    .child(
                        Button::new("browse-modpacks")
                            .outline()
                            .icon(Icon::new(Lucide::Compass))
                            .label("Browse modpacks")
                            .on_click(move |_, _, cx| {
                                state.update(cx, |s, cx| s.navigate(Page::DiscoverModpacks, cx))
                            }),
                    )
                    .into_any_element(),
            ),
            cx,
        )
        .into_any_element()
    } else {
        let mut cards = Vec::new();
        for server in &servers {
            let status = state.read(cx).status(&server.id);
            cards.push(card(state, &launcher, server, status, cx));
        }
        h_flex()
            .flex_wrap()
            .gap_3()
            .children(cards)
            .into_any_element()
    };

    v_flex()
        .id("servers-page")
        .size_full()
        .p_6()
        .gap_5()
        .overflow_y_scrollbar()
        .child(widgets::page_header(
            "Servers",
            Some(format!("{} servers", servers.len()).into()),
            new_button("new-server"),
            cx,
        ))
        .child(body)
}

fn card(
    state: &Entity<AppState>,
    launcher: &baleya_core::Launcher,
    server: &baleya_core::ServerConfig,
    status: RunStatus,
    cx: &mut App,
) -> AnyElement {
    let id = server.id.clone();
    let icon = widgets::project_icon(
        launcher,
        server.icon_url.as_deref(),
        &server.name,
        px(48.),
        cx,
    );
    let theme = cx.theme();
    let action = {
        let state = state.clone();
        let id = id.clone();
        if status.is_live() {
            Button::new(SharedString::from(format!("stop-{id}")))
                .small()
                .outline()
                .icon(Icon::new(Lucide::Square))
                .label("Stop")
                .disabled(status == RunStatus::Stopping)
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.stop_server(&id, cx)))
        } else {
            Button::new(SharedString::from(format!("start-{id}")))
                .small()
                .primary()
                .icon(Icon::new(Lucide::Play))
                .label("Start")
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.start_server(&id, cx)))
        }
    };
    let open = {
        let state = state.clone();
        let id = id.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            state.update(cx, |s, cx| s.navigate(Page::Server(id.clone()), cx))
        }
    };
    v_flex()
        .id(SharedString::from(format!("card-{id}")))
        .w(px(272.))
        .p_4()
        .gap_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.4))
        .hover(|this| this.bg(theme.secondary))
        .cursor_pointer()
        .on_click(open)
        .child(
            h_flex().gap_3().items_center().child(icon).child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().font_semibold().truncate().child(server.name.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(format!("{} {}", server.loader, server.game_version)),
                    ),
            ),
        )
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .child(widgets::status_badge(status, cx))
                // Stop the click from also opening the server page.
                .child(
                    div()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(action),
                ),
        )
        .into_any_element()
}

pub fn open_create_dialog(state: &Entity<AppState>, window: &mut Window, cx: &mut App) {
    let state = state.clone();
    let form = cx.new(|cx| CreateServerForm::new(state, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title("New server").w(px(520.)).child(form.clone())
    });
}
