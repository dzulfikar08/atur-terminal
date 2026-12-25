//! The single GPUI shortcut registration interface used by app and UI modules.

use gpui::{Action, App, KeyBinding};
use muxy_core::shortcuts::{ShortcutId, ShortcutSettings};

pub struct Registry<'a> {
    cx: &'a App,
    settings: &'a dyn ShortcutSettings,
    bindings: Vec<KeyBinding>,
}

impl std::fmt::Debug for Registry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("bindings", &self.bindings)
            .finish_non_exhaustive()
    }
}

impl<'a> Registry<'a> {
    pub fn new(settings: &'a dyn ShortcutSettings, cx: &'a App) -> Self {
        Self {
            cx,
            settings,
            bindings: Vec::new(),
        }
    }

    pub fn register(&mut self, id: ShortcutId, action: &(impl Action + Clone)) {
        let shortcut = id.definition();
        for context in shortcut.contexts {
            for key in self.settings.keys(shortcut.id, *context) {
                self.register_dynamic(&key, action.clone(), *context);
            }
        }
    }

    /// Register a dynamic command after app settings have resolved conflicts.
    pub fn register_dynamic(&mut self, key: &str, action: impl Action, context: Option<&str>) {
        // GPUI 0.3 parses keys with the host's keyboard mapper, so it needs the app.
        let predicate = context
            .map(gpui::KeyBindingContextPredicate::parse)
            .transpose();
        let binding = predicate.and_then(|predicate| {
            KeyBinding::load(
                key,
                Box::new(action),
                predicate.map(Into::into),
                false,
                None,
                self.cx,
            )
            .map_err(Into::into)
        });
        match binding {
            Ok(binding) => self.bindings.push(binding),
            Err(error) => {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "atur-terminal: could not bind {key:?} in {context:?}: {error}"
                );
            }
        }
    }

    pub fn into_bindings(self) -> Vec<KeyBinding> {
        self.bindings
    }
}

/// The OS whose key conventions apply, for parsing and labels where no `App` is at hand.
pub fn host_os() -> gpui::OperatingSystem {
    if cfg!(target_os = "macos") {
        gpui::OperatingSystem::Mac
    } else if cfg!(target_os = "windows") {
        gpui::OperatingSystem::Windows
    } else {
        gpui::OperatingSystem::Linux
    }
}

/// Parses a keystroke typed by the user or read from settings.
pub fn parse_keystroke(source: &str) -> Result<gpui::Keystroke, gpui::InvalidKeystrokeError> {
    gpui::Keystroke::parse_with_os(source, host_os())
}
