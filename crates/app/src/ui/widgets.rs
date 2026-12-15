//! Small pieces of UI shared by several pages.

use crate::state::RunStatus;
use crate::ui::icons;
use baleya_core::Launcher;
use baleya_core::server::eula::EULA_URL;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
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
        Some(path) => picture(path, size),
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
            .child(crate::ui::format::initial(name))
            .into_any_element(),
    }
}

/// A server's picture: its own `server-icon.png`, the one Minecraft shows in
/// the server list; otherwise its modpack's icon; otherwise Minecraft's
/// default server icon. `None` is a server not on this computer.
pub fn server_icon(
    launcher: &Launcher,
    config: Option<&baleya_core::ServerConfig>,
    size: Pixels,
    cx: &mut App,
) -> AnyElement {
    if let Some(config) = config {
        let own = config.dir(launcher).join("server-icon.png");
        if own.is_file() {
            return picture(std::sync::Arc::<std::path::Path>::from(own), size);
        }
        let pack = config.icon_url.as_deref();
        if let Some(path) = pack.and_then(|url| icons::get(launcher, url, cx)) {
            return picture(path, size);
        }
    }
    picture(crate::ui::assets::SERVER_DEFAULT, size)
}

/// An image as a square tile with rounded corners.
fn picture(source: impl Into<ImageSource>, size: Pixels) -> AnyElement {
    img(source)
        .size(size)
        .flex_none()
        .rounded(size * 0.22)
        .object_fit(ObjectFit::Cover)
        .into_any_element()
}

/// A small colored dot with the status name next to it.
pub fn status_badge(status: RunStatus, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let color = match status {
        RunStatus::Running => theme.success,
        RunStatus::Starting | RunStatus::Opening | RunStatus::Stopping | RunStatus::Saving => {
            theme.warning
        }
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

/// The EULA line of a "create a server" dialog: a checkbox the first time,
/// and a plain note once the user has agreed in Baleya before.
pub fn eula_row(
    id: &'static str,
    agreed_before: bool,
    checked: bool,
    on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let read = Button::new(SharedString::from(format!("{id}-link")))
        .link()
        .label("Read it")
        .on_click(|_, _, cx| cx.open_url(EULA_URL));
    let row = h_flex().gap_2().items_center();
    if agreed_before {
        row.text_sm()
            .text_color(theme.muted_foreground)
            .child("You agreed to the Minecraft EULA.")
            .child(read)
            .into_any_element()
    } else {
        row.child(
            Checkbox::new(id)
                .label("I agree to the Minecraft EULA")
                .checked(checked)
                .on_change(on_change),
        )
        .child(read)
        .into_any_element()
    }
}

/// Baleya's logo. Its two colors are two drawings, one on top of the
/// other, so each stays sharp at any size and the lines follow the theme.
pub fn logo(size: gpui_kit::Pixels, cx: &gpui_kit::App) -> gpui_kit::Div {
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::{ParentElement as _, Styled as _};
    let layer = |path: &'static str, color: gpui_kit::Hsla| {
        gpui_kit::svg()
            .path(path)
            .absolute()
            .size(size)
            .text_color(color)
    };
    gpui_kit::div()
        .relative()
        .flex_none()
        .size(size)
        .child(layer(crate::ui::assets::LOGO_LINES, cx.theme().foreground))
        .child(layer(
            crate::ui::assets::LOGO_ACCENT,
            gpui_kit::rgb(crate::ui::assets::LOGO_TEAL).into(),
        ))
}

/// Where a dialog's last action is: none running, one under way, or one
/// that failed. A dialog is never busy and failed at once.
#[derive(Clone, Default)]
pub enum Submit {
    #[default]
    Idle,
    Busy,
    Failed(SharedString),
}

impl Submit {
    pub fn is_busy(&self) -> bool {
        matches!(self, Submit::Busy)
    }

    pub fn error(&self) -> Option<SharedString> {
        match self {
            Submit::Failed(error) => Some(error.clone()),
            Submit::Idle | Submit::Busy => None,
        }
    }

    /// Ends the action, failed or not.
    pub fn done(error: Option<SharedString>) -> Self {
        error.map_or(Submit::Idle, Submit::Failed)
    }
}
