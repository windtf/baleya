//! Small pieces of UI shared by several pages.

use crate::icons;
use crate::state::RunStatus;
use baleya_core::Launcher;
use gpui_kit::component::{ActiveTheme as _, StyledExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// A square project or server icon: the image when there is one, otherwise
/// the name's first letter on a tinted tile.
pub fn project_icon(
    launcher: &Launcher,
    url: Option<&str>,
    name: &str,
    size: Pixels,
    cx: &mut App,
) -> AnyElement {
    let radius = size * 0.22;
    let path = url.and_then(|url| icons::get(launcher, url, cx));
    let theme = cx.theme();
    match path {
        Some(path) => img(path)
            .size(size)
            .flex_none()
            .rounded(radius)
            .object_fit(ObjectFit::Cover)
            .into_any_element(),
        None => div()
            .size(size)
            .flex_none()
            .rounded(radius)
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme.muted_foreground)
            .font_semibold()
            .text_size(size * 0.42)
            .child(crate::format::initial(name))
            .into_any_element(),
    }
}

/// A small colored dot with the status name next to it.
pub fn status_badge(status: RunStatus, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let color = match status {
        RunStatus::Running => theme.success,
        RunStatus::Starting | RunStatus::Stopping => theme.warning,
        RunStatus::Crashed => theme.danger,
        RunStatus::Stopped => theme.muted_foreground,
    };
    h_flex()
        .gap_1p5()
        .items_center()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(div().size_2().rounded_full().bg(color))
        .child(status.label())
}

/// A page title with an optional line under it and actions on the right.
pub fn page_header(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    actions: impl IntoElement,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            v_flex()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_xl()
                        .font_semibold()
                        .truncate()
                        .child(title.into()),
                )
                .when_some(subtitle, |this, subtitle| {
                    this.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(subtitle),
                    )
                }),
        )
        .child(h_flex().gap_2().flex_none().child(actions))
        .into_any_element()
}

/// A centered message for empty lists.
pub fn empty_state(
    icon: gpui_kit::component::IconName,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    action: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .p_8()
        .child(
            gpui_kit::component::Icon::new(icon)
                .size_8()
                .text_color(theme.muted_foreground),
        )
        .child(div().text_lg().font_semibold().child(title.into()))
        .child(
            div()
                .max_w(px(420.))
                .text_sm()
                .text_center()
                .text_color(theme.muted_foreground)
                .child(body.into()),
        )
        .when_some(action, |this, action| {
            this.child(div().pt_2().child(action))
        })
        .into_any_element()
}
