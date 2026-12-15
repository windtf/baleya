//! The Members dialog: the owner invites friends by email and removes them.

use crate::runtime;
use crate::state::AppState;
use baleya_core::realm::{self, Members, Realm};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub struct MembersForm {
    state: Entity<AppState>,
    confirm_delete: bool,
    drive: baleya_core::onedrive::Drive,
    realm: Realm,
    email: Entity<InputState>,
    members: Option<Members>,
    busy: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl MembersForm {
    fn new(
        state: Entity<AppState>,
        drive: baleya_core::onedrive::Drive,
        realm: Realm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let email = cx.new(|cx| InputState::new(window, cx).placeholder("friend@example.com"));
        let on_enter = cx.subscribe_in(&email, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.invite(cx);
            }
        });
        let mut this = Self {
            state,
            confirm_delete: false,
            drive,
            realm,
            email,
            members: None,
            busy: false,
            error: None,
            _subscriptions: vec![on_enter],
        };
        this.reload(cx);
        this
    }

    /// Runs a change, then reloads the list.
    fn run(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(
            baleya_core::onedrive::Drive,
            Realm,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
        >,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let done = runtime::run(change(self.drive.clone(), self.realm.clone()));
        cx.spawn(async move |this, cx| {
            let result = done.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                if let Err(error) = result {
                    this.error = Some(format!("{error:#}").into());
                }
                this.reload(cx);
            });
        })
        .detach();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let (drive, realm) = (self.drive.clone(), self.realm.clone());
        let loaded = runtime::run(async move { realm::members(&drive, &realm).await });
        cx.spawn(async move |this, cx| {
            let result = loaded.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(members) => this.members = Some(members),
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn invite(&mut self, cx: &mut Context<Self>) {
        let email = self.email.read(cx).value().trim().to_string();
        if email.is_empty() {
            return;
        }
        self.run(cx, move |drive, realm| {
            Box::pin(async move { realm::invite(&drive, &realm, &email.parse()?).await })
        });
    }
}

impl Render for MembersForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let busy = self.busy;
        let code = realm::RealmCode::of(&self.realm)
            .ok()
            .map(|code| code.to_string());
        let list: AnyElement = match &self.members {
            None => div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Loading…")
                .into_any_element(),
            Some(members) => {
                let mut rows: Vec<AnyElement> = Vec::new();
                for member in &members.members {
                    let email = member.email.clone();
                    rows.push(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .child(div().truncate().child(member.email.to_string()))
                            .child(
                                Button::new(SharedString::from(format!("remove-{email}")))
                                    .ghost()
                                    .xsmall()
                                    .label("Remove")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let email = email.clone();
                                        this.run(cx, move |drive, realm| {
                                            Box::pin(async move {
                                                realm::remove_member(&drive, &realm, &email).await
                                            })
                                        });
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                if rows.is_empty() {
                    rows.push(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Nobody yet. Invite friends by the email of their Microsoft account.")
                            .into_any_element(),
                    );
                }
                if !members.foreign.is_empty() {
                    rows.push(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .p_2()
                            .rounded(theme.radius)
                            .bg(theme.warning.opacity(0.12))
                            .child(div().text_xs().child(format!(
                                "{} other sharing link(s) or invite(s) were made outside Baleya, for example by a member in OneDrive.",
                                members.foreign.len()
                            )))
                            .child(
                                Button::new("remove-foreign")
                                    .small()
                                    .outline()
                                    .label("Remove them")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.run(cx, |drive, realm| {
                                            Box::pin(async move {
                                                realm::remove_foreign(&drive, &realm).await.map(|_| ())
                                            })
                                        });
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                v_flex().gap_2().children(rows).into_any_element()
            }
        };
        v_flex()
            .gap_4()
            .child(div().text_sm().text_color(theme.muted_foreground).child(
                "Members can play this realm and host it when nobody else is. OneDrive \
                 emails them an invite with the realm's code, which they paste into Join a \
                 realm in Baleya.",
            ))
            .when_some(code, |this, code| {
                let copy = code.clone();
                this.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .p_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .truncate()
                                .child(code),
                        )
                        .child(
                            Button::new("copy-code")
                                .small()
                                .ghost()
                                .icon(Icon::new(Lucide::Copy))
                                .label("Copy code")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                                }),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.email)))
                    .child(
                        Button::new("invite")
                            .primary()
                            .icon(Icon::new(Lucide::Mail))
                            .label("Invite")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.invite(cx))),
                    ),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(list)
            .child(
                h_flex().justify_between().child(
                    Button::new("delete-realm")
                        .ghost()
                        .danger()
                        .small()
                        .label(if self.confirm_delete { "Click again to delete it for everyone" } else { "Delete realm" })
                        .tooltip("Deletes the realm and its saves from your OneDrive. Copies on computers stay.")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if !this.confirm_delete {
                                this.confirm_delete = true;
                                cx.notify();
                                return;
                            }
                            let key = this.realm.key.clone();
                            this.state.update(cx, |s, cx| s.delete_realm(&key, cx));
                            window.close_dialog(cx);
                        })),
                ).child(
                    Button::new("members-close")
                        .label("Close")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

pub fn open(state: &Entity<AppState>, key: &str, window: &mut Window, cx: &mut App) {
    let s = state.read(cx);
    let (Some(drive), Some(view)) = (s.drive().cloned(), s.realm(key).cloned()) else {
        return;
    };
    let title = format!("Members of {}", view.realm.name);
    let state = state.clone();
    let form = cx.new(|cx| MembersForm::new(state, drive, view.realm, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title(title.clone()).w(px(480.)).child(form.clone())
    });
}
