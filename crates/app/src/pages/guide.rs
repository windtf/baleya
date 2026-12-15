//! The user guide: GUIDE.md from the repository, built into the app.

use crate::state::{AppState, Page};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub const GUIDE: &str = include_str!("../../../../GUIDE.md");

/// The guide, scrolling, in a readable column. `back` adds a button that
/// returns to the sign-in screen, for people who are not signed in yet.
pub fn render(state: &Entity<AppState>, back: bool, cx: &mut App) -> impl IntoElement {
    let theme = cx.theme().clone();
    div()
        .id("guide")
        .size_full()
        .overflow_y_scroll()
        .bg(theme.background)
        .child(
            v_flex()
                .mx_auto()
                .max_w(px(720.))
                .px_8()
                .py_8()
                .gap_4()
                .when(back, |this| {
                    let state = state.clone();
                    this.child(
                        div().flex().child(
                            Button::new("guide-back")
                                .small()
                                .ghost()
                                .icon(Icon::new(Lucide::ArrowLeft))
                                .label("Back to sign-in")
                                .on_click(move |_, _, cx| {
                                    state.update(cx, |s, cx| s.navigate(Page::Servers, cx))
                                }),
                        ),
                    )
                })
                .child({
                    // Something went wrong? The log says what Baleya did.
                    let logs = state.read(cx).launcher().dirs().logs();
                    div().flex().child(
                        Button::new("open-logs")
                            .small()
                            .outline()
                            .icon(Icon::new(Lucide::FolderOpen))
                            .label("Open logs folder")
                            .tooltip("Baleya's log of what it did, kept for seven days")
                            .on_click(move |_, _, cx| cx.open_with_system(&logs)),
                    )
                })
                .child(
                    TextView::markdown("guide-text", GUIDE)
                        .selectable(true)
                        .on_link_click(|url, _, _, cx| cx.open_url(url)),
                ),
        )
}
