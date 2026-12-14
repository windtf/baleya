//! The New realm dialog.

use crate::pages::create::CreateServerForm;
use crate::state::AppState;
use gpui_kit::component::WindowExt as _;
use gpui_kit::*;

pub fn open_create_dialog(state: &Entity<AppState>, window: &mut Window, cx: &mut App) {
    let state = state.clone();
    let form = cx.new(|cx| CreateServerForm::new(state, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title("New realm").w(px(520.)).child(form.clone())
    });
}
