//! Host-installed UI text translator (HarmonyOS DeckCraft port).
//!
//! Upstream DeckCraft 0.15.0 has no string catalog: every interface string is an
//! English literal. The host installs a translator here, and every text layout
//! passes through it. `Fonts::layout_job` is the single choke point for both
//! `Painter::text` (Ribbon tabs, status bar, canvas placeholders) and widget
//! text, so translating here also fixes width measurement of Chinese labels.
//!
//! The translator is installed exactly once. Runtime language switching is done
//! inside the host translator (an atomic flag), so no re-registration is needed.

use std::sync::OnceLock;

use crate::text::{ByteRange, ByteRangeExt, LayoutJob};

/// A translator returns `Some(translated)` when it wants to replace `text`,
/// or `None` to leave the original text alone (the common, zero-allocation path).
pub type Translator = fn(&str) -> Option<String>;

static TRANSLATOR: OnceLock<Translator> = OnceLock::new();

/// Install the host translator. The first install wins; later calls are ignored.
pub fn install_translator(translator: Translator) {
    let _ = TRANSLATOR.set(translator);
}

#[inline]
pub fn translate(text: &str) -> Option<String> {
    TRANSLATOR.get().and_then(|f| f(text))
}

/// Translate a layout job in place, before it is cached or rasterized.
///
/// Only single-section jobs covering the whole text are rewritten; rich
/// multi-section jobs keep their byte ranges intact (their pieces were already
/// translated by `egui::WidgetText`/`RichText`).
pub fn translate_job(job: &mut LayoutJob) {
    let Some(translated) = translate(&job.text) else {
        return;
    };
    if job.sections.len() != 1 {
        return;
    }
    job.text = translated;
    job.sections[0].byte_range = <ByteRange as ByteRangeExt>::full(&job.text);
}
