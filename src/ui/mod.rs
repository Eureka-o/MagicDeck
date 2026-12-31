#[cfg(feature = "ui-winui")]
pub mod auto_theme_page;
#[cfg(feature = "ui-winui")]
pub mod cleaner_page;
#[cfg(feature = "ui-winui")]
pub mod components;
pub mod d2d;
pub mod game_hud;
#[cfg(feature = "ui-winui")]
pub mod game_mode_page;
#[cfg(feature = "ui-winui")]
pub mod home_page;
#[cfg(feature = "ui-winui")]
pub mod main_window;
pub mod osd_window;
#[cfg(feature = "ui-winui")]
pub mod popup_blocker_page;
#[cfg(feature = "ui-winui")]
pub mod security_page;
#[cfg(feature = "ui-winui")]
pub mod setup_window;
pub mod theme;
pub mod tray_menu;
pub mod tray_tooltip;

#[cfg(feature = "ui-winui")]
mod snapshot_policy;
