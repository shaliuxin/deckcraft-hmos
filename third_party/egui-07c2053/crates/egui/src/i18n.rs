//! Host-installed UI text translator (HarmonyOS DeckCraft port).
//!
//! The shared translator state lives in `epaint` so that text drawn directly via
//! `Painter::text` (which never builds a `WidgetText`) is translated too.
//! `egui::i18n` re-exports it for the host and for `widget_text.rs`.

pub use epaint::i18n::{Translator, install_translator, translate};
