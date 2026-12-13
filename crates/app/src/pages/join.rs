//! The "Join a friend" dialog: paste a friend's share code, then join
//! `localhost:35565` in Minecraft.

use crate::state::AppState;
use baleya_core::join::PROXY_PORT;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub struct JoinFriendForm {
    state: Entity<AppState>,
    code: Entity<InputState>,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl JoinFriendForm {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let current = state
            .read(cx)
            .join_code
            .clone()
            .map(|c| c.to_string())
            .unwrap_or_default();
        let code = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("For example: big-red-fox-jumps")
                .default_value(current)
        });
        let on_enter = cx.subscribe_in(&code, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.join(cx);
            }
        });
        Self {
            state,
            code,
            error: None,
            _subscriptions: vec![on_enter],
        }
    }

    fn join(&mut self, cx: &mut Context<Self>) {
        let code = self.code.read(cx).value().to_string();
        let ok = self.state.update(cx, |s, cx| s.join_friend(&code, cx));
        self.error = (!ok).then(|| {
            "That is not a share code. It is a few words joined by dashes, shown on \
             your friend's server page in Baleya."
                .into()
        });
        cx.notify();
    }
}

impl Render for JoinFriendForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let state = self.state.read(cx);
        let joined = state.join_code.clone();
        let proxy_error = state.proxy_error.clone();
        let address = format!("localhost:{PROXY_PORT}");

        v_flex()
            .gap_4()
            .child(div().text_sm().text_color(theme.muted_foreground).child(
                "Your friend's server page in Baleya shows a share code. Paste it \
                         here, then join the address below in Minecraft. Keep Baleya open \
                         while you play.",
            ))
            .child(
                Form::new().child(
                    Field::new().label("Share code").child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.code)))
                            .child(
                                Button::new("join-friend")
                                    .primary()
                                    .label(if joined.is_some() { "Change" } else { "Join" })
                                    .on_click(cx.listener(|this, _, _, cx| this.join(cx))),
                            ),
                    ),
                ),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .when_some(proxy_error, |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .when_some(joined, |this, code| {
                let copy = address.clone();
                this.child(
                    v_flex()
                        .gap_1()
                        .p_4()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary.opacity(0.35))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("Joining {code}. In Minecraft, add a server:")),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(div().text_lg().font_semibold().child(address.clone()))
                                .child(
                                    Button::new("copy-join-address")
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(Lucide::Copy))
                                        .tooltip("Copy")
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy.clone(),
                                            ))
                                        }),
                                ),
                        )
                        .child(div().text_xs().text_color(theme.muted_foreground).child(
                            "If it does not work, Minecraft shows why. The code changes \
                             each time your friend's server starts.",
                        )),
                )
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("join-close")
                        .label("Close")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

pub fn open_join_dialog(state: &Entity<AppState>, window: &mut Window, cx: &mut App) {
    let state = state.clone();
    let form = cx.new(|cx| JoinFriendForm::new(state, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Join a friend")
            .w(px(480.))
            .child(form.clone())
    });
}
