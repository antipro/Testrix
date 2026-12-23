//! GPUI Kit desktop application shell and workbench UI for Testrix.

mod actions;
mod app_view;
mod auth_section;
pub mod cli_api;
mod container_editor;
mod editable_combobox;
mod env_editor;
mod explorer;
mod history_panel;
mod i18n;
pub mod ipc;
mod kv_editor;
mod package_editor;
mod post_script;
mod proxy_tab;
mod request_editor;
mod sets_panel;
mod sidebar_pane;
mod theme_helpers;
mod tray;

pub use actions::{OpenAbout, OpenPreferences, set_macos_process_name};
pub use app_view::{TestrixApp, init_app, open_main_window};
pub use tray::{SingleInstanceGuard, acquire_single_instance_or_activate_existing, init_system_tray};

/// Opens a modal dialog that locks the app window and does not dismiss on backdrop clicks.
pub(crate) fn open_modal_dialog<F>(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App, build: F)
where
    F: Fn(
            gpui_kit::component::dialog::Dialog,
            &mut gpui_kit::Window,
            &mut gpui_kit::App,
        ) -> gpui_kit::component::dialog::Dialog
        + 'static,
{
    use gpui_kit::component::WindowExt as _;
    window.open_dialog(cx, move |dialog, window, cx| {
        build(dialog.overlay_closable(false), window, cx)
    });
}
