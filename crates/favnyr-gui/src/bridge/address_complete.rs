//! The address bar's offers, in the explorer window.
//!
//! What can be offered is decided by the core, and the folder behind it is
//! read by the bar's shared machinery, which the selection dialog uses too.
//! All that is left here is to say where those answers go in this window.
use super::*;
use crate::path_bar::{self, AddressBar};

/// The explorer's own bar. One view is edited at a time, so one line, one
/// list and one highlighted row for the whole window.
struct Bar<'a>(&'a MainWindow);

impl AddressBar for Bar<'_> {
    fn line(&self) -> String {
        self.0.get_url_edit_text().to_string()
    }

    fn rewrite_line(&self, text: &str) {
        self.0.set_url_edit_text(text.into());
        self.0
            .set_url_caret_serial(self.0.get_url_caret_serial() + 1);
    }

    fn show_offers(&self, rows: Vec<String>, ghost: &str, can_complete: bool) {
        let rows: Vec<SharedString> = rows.into_iter().map(SharedString::from).collect();
        self.0
            .set_url_suggestions(ModelRc::new(VecModel::from(rows)));
        self.0.set_url_suggestion_index(-1);
        self.show_tail(ghost, can_complete);
    }

    fn show_tail(&self, tail: &str, can_complete: bool) {
        self.0.set_url_suggestion_ghost(tail.into());
        self.0.set_url_can_complete(can_complete);
    }

    fn waker(&self) -> impl FnOnce() + Send + 'static {
        let weak = self.0.as_weak();
        move || {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.invoke_address_completion_drain();
                }
            });
        }
    }
}

pub(super) fn install(window: &MainWindow, state: &AppState) {
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_address_typed(move |text: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            path_bar::typed(&Bar(&w), &st.address_completion, text.as_str());
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_address_browse(move || {
            let Some(w) = weak.upgrade() else { return };
            path_bar::browse(&Bar(&w), &st.address_completion);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_address_complete(move || {
            let Some(w) = weak.upgrade() else { return };
            path_bar::complete(&Bar(&w), &st.address_completion);
        });
    }
    {
        let weak = window.as_weak();
        window.on_address_suggestions_dismissed(move || {
            if let Some(w) = weak.upgrade() {
                path_bar::dismissed(&Bar(&w));
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_address_hovered(move |entry: SharedString, over: bool| {
            let Some(w) = weak.upgrade() else { return };
            path_bar::pointed_at(&Bar(&w), &st.address_completion, entry.as_str(), over);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_address_completion_drain(move || {
            let Some(w) = weak.upgrade() else { return };
            path_bar::delivered(&Bar(&w), &st.address_completion);
        });
    }
}
