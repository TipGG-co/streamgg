//! App components on top of gpui-component, shared by the screens.
//! Add a component here when a second screen needs it, and reuse it after.

pub mod confirm;
mod engine;
pub mod error_text;
pub mod format;
mod icon;
pub mod keyboard;
mod mono_tag;
mod platform_mark;
pub mod platform_rows;
mod reorder;
pub mod settings_mirror;
pub mod states;
#[cfg(test)]
pub mod testing;
pub mod tipgg;
mod title;
mod wordmark;

pub use engine::{ErrorLine, error_text, plugin_problem, unique_name};
pub use icon::icon;
pub use keyboard::{is_press, keyboard_stop};
pub use mono_tag::MonoTag;
pub use platform_mark::platform_mark;
pub use reorder::{DragLabel, drop_line, drop_line_x, reorder_step};
pub use states::EmptyState;
pub use title::screen_title;
pub use wordmark::Wordmark;
