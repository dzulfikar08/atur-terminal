use serde::{Deserialize, Serialize};

use super::{Error, Result};

/// How far apart the lines of a thread's text are.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineSpacing {
    Compact,
    #[default]
    Normal,
    Relaxed,
}

impl LineSpacing {
    /// The line height as a multiple of the font size.
    pub fn factor(self) -> f32 {
        match self {
            Self::Compact => 1.5,
            Self::Normal => 1.7,
            Self::Relaxed => 1.9,
        }
    }
}

/// How agent threads read: the size of their text, the space between its
/// lines, and how wide the column of the conversation and message box gets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThreadReadingSettings {
    /// Points of the transcript's body text; its other text and the message
    /// box follow in proportion.
    pub font_size: f32,
    pub line_spacing: LineSpacing,
    /// The widest the centred column gets, in points; 0 uses the pane's
    /// whole width.
    pub max_width: f32,
}

impl ThreadReadingSettings {
    pub const MIN_FONT_SIZE: f32 = 10.0;
    pub const MAX_FONT_SIZE: f32 = 28.0;
    pub const MIN_WIDTH: f32 = 400.0;
    pub const MAX_WIDTH: f32 = 2400.0;
    pub const DEFAULT_FONT_SIZE: f32 = 14.0;
    pub const DEFAULT_WIDTH: f32 = 760.0;

    /// The text size moved by `delta` points, kept in range.
    #[must_use]
    pub fn zoomed(&self, delta: f32) -> Self {
        Self {
            font_size: (self.font_size + delta).clamp(Self::MIN_FONT_SIZE, Self::MAX_FONT_SIZE),
            ..self.clone()
        }
    }

    /// The `[thread]` table of a file that failed to load, with every value
    /// that is wrong (out of range, of another type, an unknown line spacing)
    /// or unknown left at its default, so a hand-edit slip does not keep the
    /// app from starting.
    pub(super) fn lenient(table: &toml::Value) -> Self {
        let mut settings = Self::default();
        let Some(table) = table.as_table() else {
            log::warn!("settings: [thread] is not a table, using the defaults");
            return settings;
        };
        for (key, value) in table {
            let mut next = settings.clone();
            let read = match key.as_str() {
                "font_size" => value.clone().try_into().map(|size| next.font_size = size),
                "line_spacing" => value.clone().try_into().map(|gap| next.line_spacing = gap),
                "max_width" => value.clone().try_into().map(|width| next.max_width = width),
                _ => {
                    log::warn!("settings: unknown key thread.{key} ignored");
                    continue;
                }
            };
            match read {
                Ok(()) => match next.validate() {
                    Ok(()) => settings = next,
                    Err(error) => log::warn!("settings: {error}, using the default"),
                },
                Err(error) => log::warn!("settings: thread.{key}: {error}, using the default"),
            }
        }
        settings
    }

    pub fn validate(&self) -> Result<()> {
        if !self.font_size.is_finite()
            || !(Self::MIN_FONT_SIZE..=Self::MAX_FONT_SIZE).contains(&self.font_size)
        {
            return Err(Error::new(
                "thread.font_size",
                format!(
                    "must be between {} and {}",
                    Self::MIN_FONT_SIZE,
                    Self::MAX_FONT_SIZE
                ),
            ));
        }
        if !self.max_width.is_finite()
            || (self.max_width != 0.0
                && !(Self::MIN_WIDTH..=Self::MAX_WIDTH).contains(&self.max_width))
        {
            return Err(Error::new(
                "thread.max_width",
                format!(
                    "must be 0 (full width) or between {} and {}",
                    Self::MIN_WIDTH,
                    Self::MAX_WIDTH
                ),
            ));
        }
        Ok(())
    }
}

impl Default for ThreadReadingSettings {
    fn default() -> Self {
        Self {
            font_size: Self::DEFAULT_FONT_SIZE,
            line_spacing: LineSpacing::Normal,
            max_width: Self::DEFAULT_WIDTH,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zooming_stays_in_range_and_resets_by_default() {
        let settings = ThreadReadingSettings::default();
        let size = |delta: f32| settings.zoomed(delta).font_size;
        assert!((size(1.0) - 15.0).abs() < 1e-3);
        assert!((size(100.0) - 28.0).abs() < 1e-3);
        assert!((size(-100.0) - 10.0).abs() < 1e-3);
        assert!(settings.zoomed(100.0).validate().is_ok());
        // A hand-edited half point steps from where it is.
        let half = ThreadReadingSettings {
            font_size: 14.5,
            ..settings
        };
        assert!((half.zoomed(1.0).font_size - 15.5).abs() < 1e-3);
        assert!((half.zoomed(-1.0).font_size - 13.5).abs() < 1e-3);
    }

    #[test]
    fn out_of_range_values_are_refused_but_full_width_is_fine() {
        let ok = ThreadReadingSettings::default();
        assert!(ok.validate().is_ok());
        let full = ThreadReadingSettings {
            max_width: 0.0,
            ..ok.clone()
        };
        assert!(full.validate().is_ok());
        for bad in [
            ThreadReadingSettings {
                font_size: 6.0,
                ..ok.clone()
            },
            ThreadReadingSettings {
                font_size: f32::NAN,
                ..ok.clone()
            },
            ThreadReadingSettings {
                max_width: 100.0,
                ..ok.clone()
            },
            ThreadReadingSettings {
                max_width: f32::INFINITY,
                ..ok
            },
        ] {
            assert!(bad.validate().is_err());
        }
    }
}
