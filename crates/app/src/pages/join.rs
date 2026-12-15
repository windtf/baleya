//! The Join a realm dialog: paste the code a friend sent to add their realm.

use crate::state::AppState;
use crate::ui::widgets::Submit;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub struct JoinForm {
    state: Entity<AppState>,
    code: Entity<InputState>,
    submit: Submit,
    _subscriptions: Vec<Subscription>,
}

impl JoinForm {
    fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let code = cx.new(|cx| InputState::new(window, cx).placeholder("baleya-realm:…"));
        let on_enter = cx.subscribe_in(&code, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.join(window, cx);
            }
        });
        Self {
            state,
            code,
            submit: Submit::Idle,
            _subscriptions: vec![on_enter],
        }
    }

    fn join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.code.read(cx).value().trim().to_string();
        if text.is_empty() || self.submit.is_busy() {
            return;
        }
        let code = match text.parse::<baleya_core::realm::RealmCode>() {
            Ok(code) => code,
            Err(error) => {
                self.submit =
                    Submit::Failed(crate::ui::format::sentence(&error.to_string()).into());
                cx.notify();
                return;
            }
        };
        self.submit = Submit::Busy;
        cx.notify();
        let this = cx.entity().downgrade();
        let window_handle = window.window_handle();
        self.state.update(cx, |s, cx| {
            s.join_realm(code, cx, move |error, cx| {
                let joined = error.is_none();
                let _ = this.update(cx, |this, cx| {
                    this.submit = Submit::done(error);
                    cx.notify();
                });
                if joined {
                    let _ = window_handle.update(cx, |_, window, cx| window.close_dialog(cx));
                }
            });
        });
    }
}

impl Render for JoinForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .gap_4()
            .child(div().text_sm().text_color(theme.muted_foreground).child(
                "A friend who invited you sends a code with the invite. Paste it here, and \
                 their realm joins your list on every computer you sign in on.",
            ))
            .child(Input::new(&self.code))
            .when_some(self.submit.error(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("join-cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("join-submit")
                            .primary()
                            .icon(Icon::new(Lucide::Users))
                            .label(if self.submit.is_busy() {
                                "Joining…"
                            } else {
                                "Join"
                            })
                            .disabled(self.submit.is_busy())
                            .on_click(cx.listener(|this, _, window, cx| this.join(window, cx))),
                    ),
            )
    }
}

pub fn open(state: &Entity<AppState>, window: &mut Window, cx: &mut App) {
    let state = state.clone();
    let form = cx.new(|cx| JoinForm::new(state, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title("Join a realm").w(px(480.)).child(form.clone())
    });
}
