//! The home page: your realms, realms shared with you, and servers still
//! only on this computer.

use crate::pages::servers;
use crate::state::{AppState, Page, RealmStatus, RealmView, RunStatus};
use crate::ui::widgets;
use baleya_core::net::tunnel::Standing;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub fn render(state: &Entity<AppState>, window: &mut Window, cx: &mut App) -> impl IntoElement {
    let theme = cx.theme().clone();
    let s = state.read(cx);
    let mine: Vec<RealmView> = s.realms.iter().filter(|r| r.realm.mine).cloned().collect();
    let shared: Vec<RealmView> = s.realms.iter().filter(|r| !r.realm.mine).cloned().collect();
    let backups: Vec<baleya_core::ServerConfig> = s
        .servers
        .iter()
        .filter(|c| s.is_backup(&c.id))
        .cloned()
        .collect();
    let loaded = s.realms_loaded;
    let error = s.realms_error.clone();
    let launcher = s.launcher().clone();
    let reach = s.launcher_tunnel.as_ref().map(|t| t.standing_now());

    let new_button = {
        let state = state.clone();
        Button::new("new-realm")
            .primary()
            .icon(Icon::new(Lucide::Plus))
            .label("New realm")
            .on_click(move |_, window, cx| servers::open_create_dialog(&state, window, cx))
    };
    let join_button = {
        let state = state.clone();
        Button::new("join-realm")
            .outline()
            .icon(Icon::new(Lucide::Users))
            .label("Join a realm")
            .on_click(move |_, window, cx| crate::pages::join::open(&state, window, cx))
    };
    let section = |title: &'static str, cards: Vec<AnyElement>, empty: &'static str| {
        v_flex()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(title),
            )
            .child(if cards.is_empty() {
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(empty)
                    .into_any_element()
            } else {
                h_flex()
                    .flex_wrap()
                    .gap_3()
                    .children(cards)
                    .into_any_element()
            })
    };

    let mine_cards = mine
        .iter()
        .map(|r| realm_card(state, &launcher, r, window, cx))
        .collect();
    let shared_cards = shared
        .iter()
        .map(|r| realm_card(state, &launcher, r, window, cx))
        .collect();
    let backup_cards: Vec<AnyElement> = backups
        .iter()
        .map(|c| backup_card(state, &launcher, c, cx))
        .collect();

    v_flex()
        .id("realms-page")
        .size_full()
        .p_6()
        .gap_6()
        .overflow_y_scrollbar()
        .child(widgets::page_header(
            "Realms",
            Some(
                format!(
                    "Play them at localhost:{}",
                    baleya_core::net::join::PROXY_PORT
                )
                .into(),
            ),
            h_flex().gap_2().child(join_button).child(new_button),
            cx,
        ))
        .when_some(reach, |this, standing| {
            this.child(reach_line(&standing, &theme))
        })
        .when_some(error, |this, error| {
            this.child(
                div()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(format!("Could not load realms: {error}")),
            )
        })
        .when(!loaded, |this| {
            this.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Loading your realms…"),
            )
        })
        .when(loaded, |this| {
            this.child(section(
                "My realms",
                mine_cards,
                "Make a realm with New realm, or from a modpack in Discover modpacks.",
            ))
            .child(section(
                "Shared with me",
                shared_cards,
                "When a friend invites you, paste the code they send you into Join a realm.",
            ))
        })
        .when(!backup_cards.is_empty(), |this| {
            this.child(section("Backups", backup_cards, "")).child(
                div().text_sm().text_color(theme.muted_foreground).child(
                    "Worlds kept on this computer from realms you deleted or left, \
                         or that were never uploaded. Make one a realm to play it again.",
                ),
            )
        })
}

/// Whether friends can reach this computer, from the launcher's tunnel.
fn reach_line(standing: &Standing, theme: &gpui_kit::component::Theme) -> AnyElement {
    let (color, text) = match standing {
        Standing::Ready { .. } => (theme.success, "Friends can reach this computer".to_string()),
        Standing::Opening | Standing::Checking { .. } => (
            theme.muted_foreground,
            "Checking that friends can reach this computer…".to_string(),
        ),
        Standing::Down { why, retry_in } => (
            theme.warning,
            format!(
                "Friends can't reach this computer right now: {}. Trying again in {}.",
                why.trim_end_matches('.'),
                crate::ui::format::duration(*retry_in)
            ),
        ),
    };
    div()
        .text_sm()
        .text_color(color)
        .child(text)
        .into_any_element()
}

fn realm_card(
    state: &Entity<AppState>,
    launcher: &baleya_core::Launcher,
    view: &RealmView,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let s = state.read(cx);
    let status = s.realm_status(view);
    let playing = s.playing.as_deref() == Some(view.key());
    // A computer hosts one realm at a time.
    let hosting_other = s.hosting.as_deref().is_some_and(|k| k != view.key());
    let config = view.local.as_ref().and_then(|id| s.server(id)).cloned();
    let progress = view
        .local
        .as_ref()
        .and_then(|id| s.sessions.get(id))
        .and_then(|session| session.live()?.progress.clone());
    // What a screen reader, or a test, reads for the card: its name, then
    // who hosts it, and while you host, how many players are on.
    let players = view
        .local
        .as_ref()
        .and_then(|id| s.sessions.get(id))
        .and_then(|session| Some(session.live()?.players.len()));
    let spoken_status = match (&status, players) {
        (RealmStatus::You, Some(1)) => format!("{}, 1 player online", status.label()),
        (RealmStatus::You, Some(n)) => format!("{}, {n} players online", status.label()),
        _ => status.label(),
    };
    let run_status = view
        .local
        .as_ref()
        .map_or(RunStatus::Stopped, |id| s.status(id));
    let theme = cx.theme().clone();
    let key = view.key().to_string();
    let name = view.realm.name.clone();

    let icon = widgets::server_icon(launcher, config.as_ref(), px(48.), cx);
    let subtitle = match (&view.realm.owner, &config) {
        (Some(owner), _) => format!("From {owner}"),
        (None, Some(c)) => format!("{} {}", c.loader, c.game_version),
        (None, None) => "Yours".to_string(),
    };
    let color = match &status {
        RealmStatus::You | RealmStatus::Hosted(_) => theme.success,
        RealmStatus::YouStarting | RealmStatus::Starting(_) | RealmStatus::Saving(_) => {
            theme.warning
        }
        _ => theme.muted_foreground,
    };

    let button_id = |what: &str| SharedString::from(format!("{what}-{key}"));
    let action: AnyElement = match &status {
        RealmStatus::Nobody => {
            let (state, key) = (state.clone(), key.clone());
            Button::new(button_id("host"))
                .small()
                .primary()
                .icon(Icon::new(Lucide::Play))
                .label("Host")
                .disabled(hosting_other)
                .when(hosting_other, |b| {
                    b.tooltip("You're hosting another realm. Stop it before hosting this one.")
                })
                .on_click(move |_, window, cx| host(&state, &key, window, cx))
                .into_any_element()
        }
        RealmStatus::You | RealmStatus::YouStarting => {
            let (state, id) = (state.clone(), view.local.clone());
            Button::new(button_id("stop"))
                .small()
                .outline()
                .icon(Icon::new(Lucide::Square))
                .label(if run_status == RunStatus::Saving {
                    "Saving…"
                } else {
                    "Stop"
                })
                .disabled(matches!(
                    run_status,
                    RunStatus::Stopping | RunStatus::Saving
                ))
                .on_click(move |_, _, cx| {
                    if let Some(id) = &id {
                        state.update(cx, |s, cx| s.stop_server(id, cx));
                    }
                })
                .into_any_element()
        }
        RealmStatus::Hosted(_) | RealmStatus::Starting(_) => {
            let (state, key) = (state.clone(), key.clone());
            Button::new(button_id("play"))
                .small()
                .primary()
                .icon(Icon::new(Lucide::Gamepad2))
                .label(if playing { "Playing" } else { "Play" })
                .tooltip("Join localhost:35565 in Minecraft")
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.play_realm(&key, cx)))
                .into_any_element()
        }
        RealmStatus::Saving(_) | RealmStatus::Unknown => div().into_any_element(),
    };
    let members = view.realm.mine.then(|| {
        let (state, key) = (state.clone(), key.clone());
        Button::new(button_id("members"))
            .small()
            .ghost()
            .icon(Icon::new(Lucide::Users))
            .tooltip("Members")
            .on_click(move |_, window, cx| crate::pages::members::open(&state, &key, window, cx))
    });
    let open = view.local.clone().map(|id| {
        let state = state.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            state.update(cx, |s, cx| s.navigate(Page::Server(id.clone()), cx))
        }
    });
    let has_page = open.is_some();

    v_flex()
        .id(SharedString::from(format!("realm-{key}")))
        .role(Role::Group)
        .aria_label(name.clone())
        .accessibility_id(format!("realm-{key}"))
        .w(px(300.))
        .p_4()
        .gap_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(if playing { theme.primary } else { theme.border })
        .bg(theme.secondary.opacity(0.4))
        .when(has_page, |this| {
            this.hover(|this| this.bg(theme.secondary)).cursor_pointer()
        })
        .when_some(open, |this, open| this.on_click(open))
        .child(
            h_flex().gap_3().items_center().child(icon).child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().font_semibold().truncate().child(name))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(subtitle),
                    ),
            ),
        )
        .when_some(progress, |this, (message, fraction)| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{message} {:.0}%", fraction * 100.0)),
            )
        })
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1p5()
                        .items_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(div().flex_none().size_2().rounded_full().bg(color))
                        .child(
                            div()
                                .id(SharedString::from(format!("realm-status-{key}")))
                                .role(Role::Label)
                                // Screen readers read a label's text from
                                // its value.
                                .aria_value(spoken_status)
                                .accessibility_id(format!("realm-status-{key}"))
                                .truncate()
                                .child(status.label()),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .children(members)
                        .child(action),
                ),
        )
        .into_any_element()
}

/// A backup: a world kept here whose realm is gone. It does not run; it
/// can become a realm again, or be deleted.
fn backup_card(
    state: &Entity<AppState>,
    launcher: &baleya_core::Launcher,
    config: &baleya_core::ServerConfig,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let id = config.id.clone();
    let uploading = state.read(cx).uploading.contains(&id);
    let icon = widgets::server_icon(launcher, Some(config), px(40.), cx);
    let open = {
        let (state, id) = (state.clone(), id.clone());
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            state.update(cx, |s, cx| s.navigate(Page::Server(id.clone()), cx))
        }
    };
    let upload = {
        let (state, id) = (state.clone(), id.clone());
        Button::new(SharedString::from(format!("upload-{id}")))
            .small()
            .outline()
            .icon(Icon::new(Lucide::CloudUpload))
            .label(if uploading {
                "Uploading…"
            } else {
                "Make it a realm"
            })
            .disabled(uploading)
            .tooltip("Upload it to your OneDrive as a new realm, so you and friends can play it")
            .on_click(move |_, _, cx| state.update(cx, |s, cx| s.upload_as_realm(&id, cx)))
    };
    let delete = {
        let (state, id, name) = (state.clone(), id.clone(), config.name.clone());
        Button::new(SharedString::from(format!("delete-{id}")))
            .small()
            .ghost()
            .icon(Icon::new(Lucide::Trash))
            .label("Delete")
            .disabled(uploading)
            .on_click(move |_, window, cx| {
                crate::pages::server::confirm_delete(&state, &id, &name, window, cx)
            })
    };
    v_flex()
        .id(SharedString::from(format!("backup-{id}")))
        .w(px(300.))
        .p_4()
        .gap_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .hover(|this| this.bg(theme.secondary))
        .cursor_pointer()
        .on_click(open)
        .child(
            h_flex().gap_3().items_center().child(icon).child(
                v_flex()
                    .min_w_0()
                    .child(div().font_semibold().truncate().child(config.name.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} {}", config.loader, config.game_version)),
                    ),
            ),
        )
        .child(
            h_flex()
                .justify_end()
                .gap_2()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(delete)
                .child(upload),
        )
        .into_any_element()
}

/// Hosts a realm, asking for the Minecraft EULA first if needed.
pub fn host(state: &Entity<AppState>, key: &str, window: &mut Window, cx: &mut App) {
    if state.read(cx).prefs.eula_agreed {
        state.update(cx, |s, cx| s.host_realm(key, cx));
        return;
    }
    let (state, key) = (state.clone(), key.to_string());
    window.open_dialog(cx, move |dialog, _, cx| {
        let (state, key) = (state.clone(), key.clone());
        let theme = cx.theme().clone();
        dialog.title("The Minecraft EULA").w(px(440.)).child(
            v_flex()
                .gap_4()
                .child(div().text_sm().text_color(theme.muted_foreground).child(
                    "Hosting runs a Minecraft server on this computer. To run one you must \
                         agree to Mojang's End User License Agreement. Baleya asks once.",
                ))
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            Button::new("read-eula")
                                .link()
                                .label("Read the EULA")
                                .on_click(|_, _, cx| {
                                    cx.open_url(baleya_core::server::eula::EULA_URL)
                                }),
                        )
                        .child(
                            Button::new("agree-host")
                                .primary()
                                .label("I agree, host")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    state.update(cx, |s, cx| {
                                        s.agree_to_eula();
                                        s.host_realm(&key, cx);
                                    });
                                }),
                        ),
                ),
        )
    });
}
