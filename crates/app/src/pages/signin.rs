//! The sign-in screen, shown until a Microsoft account is signed in.

use crate::state::{AppState, Auth, Page};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;

pub fn render(state: &Entity<AppState>, cx: &mut App) -> impl IntoElement {
    let auth = state.read(cx).auth.clone();
    let theme = cx.theme().clone();
    let point = |text: &'static str| {
        h_flex()
            .gap_2()
            .items_start()
            .text_sm()
            .child(Icon::new(Lucide::Check).small().text_color(theme.success))
            .child(div().flex_1().min_w_0().child(text))
    };
    let body: AnyElement = match auth {
        Auth::Waiting { code: Some((code, url)) } => {
            let open = url.clone();
            v_flex()
                .gap_3()
                .child(div().text_sm().text_color(theme.muted_foreground).child(format!(
                    "On any device, open {} and enter this code:",
                    url.trim_start_matches("https://").trim_start_matches("www.").trim_end_matches('/')
                )))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().text_2xl().font_semibold().child(code.clone()))
                        .child({
                            let code = code.to_string();
                            Button::new("copy-code")
                                .ghost()
                                .small()
                                .icon(Icon::new(Lucide::Copy))
                                .tooltip("Copy")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(code.clone()))
                                })
                        }),
                )
                .child(
                    Button::new("open-link")
                        .outline()
                        .label("Open the page")
                        .on_click(move |_, _, cx| cx.open_url(&open)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Baleya carries on by itself once you have signed in."),
                )
                .into_any_element()
        }
        Auth::Waiting { code: None } => v_flex()
            .gap_2()
            .child(div().font_medium().child("Finish signing in in your browser…"))
            .child(div().text_sm().text_color(theme.muted_foreground).child(
                "Baleya opened Microsoft's sign-in page. Come back here when it says you are signed in.",
            ))
            .into_any_element(),
        _ => {
            let browser = state.clone();
            let code = state.clone();
            v_flex()
                .gap_3()
                .child(
                    Button::new("sign-in")
                        .primary()
                        .large()
                        .w_full()
                        .label("Sign in with Microsoft")
                        .on_click(move |_, _, cx| browser.update(cx, |s, cx| s.sign_in(false, cx))),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    "Your browser opens Microsoft's sign-in page. Baleya asks for access to your \
                     OneDrive files, so it can open realms friends share with you.",
                ))
                .child(
                    Button::new("sign-in-code")
                        .ghost()
                        .small()
                        .label("No browser? Sign in with a code instead")
                        .on_click(move |_, _, cx| code.update(cx, |s, cx| s.sign_in(true, cx))),
                )
                .into_any_element()
        }
    };

    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.background)
        .child(
            v_flex()
                .w(px(420.))
                .gap_5()
                .p_8()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.35))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(crate::widgets::logo(px(40.), cx))
                        .child(div().text_lg().font_semibold().child("Baleya")),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_2xl()
                                .font_semibold()
                                .child("Play your worlds with friends"),
                        )
                        .child(div().text_sm().text_color(theme.muted_foreground).child(
                            "Each world is a realm, kept in your OneDrive. Anyone you invite can \
                             host it when nobody else is.",
                        )),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(point("Your Minecraft account already comes with OneDrive"))
                        .child(point("One host at a time, so the world never splits"))
                        .child(point("No port forwarding: friends join through Cloudflare")),
                )
                .child(body)
                .child(
                    div().flex().justify_center().child(
                        Button::new("open-guide")
                            .ghost()
                            .small()
                            .icon(Icon::new(Lucide::BookOpen))
                            .label("New here? Read how Baleya works")
                            .on_click({
                                let state = state.clone();
                                move |_, _, cx| {
                                    state.update(cx, |s, cx| s.navigate(Page::Guide, cx))
                                }
                            }),
                    ),
                ),
        )
}
