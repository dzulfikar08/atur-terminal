//! How full the agent's context is, and the notices of a usage limit.

use muxy_protocol::{Usage, UsageLimitEvent};
use muxy_ui::tr;

/// From this share of the context on, the meter warns.
const WARNING_PERCENT: u8 = 80;
/// From this share of the context on, the meter shows an error.
const ERROR_PERCENT: u8 = 95;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Level {
    Normal,
    Warning,
    Error,
}

/// The context a thread's agent uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Meter {
    pub(super) used: u64,
    pub(super) window: u64,
}

impl Meter {
    /// `None` while the agent has not said how big its context is.
    pub(super) fn of(usage: &Usage) -> Option<Self> {
        (usage.context_window > 0).then_some(Self {
            used: usage.context_tokens,
            window: usage.context_window,
        })
    }

    /// The share used, rounded, up to 100.
    pub(super) fn percent(&self) -> u8 {
        let percent = (u128::from(self.used) * 100 + u128::from(self.window) / 2)
            / u128::from(self.window.max(1));
        u8::try_from(percent.min(100)).unwrap_or(100)
    }

    pub(super) fn level(&self) -> Level {
        match self.percent() {
            ERROR_PERCENT.. => Level::Error,
            WARNING_PERCENT.. => Level::Warning,
            _ => Level::Normal,
        }
    }

    /// The hover text: `Context: 45,000 / 200,000 tokens (23%)`.
    pub(super) fn tooltip(&self) -> String {
        tr!(
            "Context: %@ / %@ tokens (%lld%%)",
            grouped(self.used).as_str(),
            grouped(self.window).as_str(),
            i64::from(self.percent())
        )
        .to_string()
    }
}

/// A number with its thousands separated by commas.
fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// How long until `seconds` from now, in its two largest units: `2h 15m`.
fn duration(seconds: u64) -> String {
    let minutes = seconds.div_ceil(60).max(1);
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours, minutes) {
        (0, 0, minutes) => format!("{minutes}m"),
        (0, hours, 0) => format!("{hours}h"),
        (0, hours, minutes) => format!("{hours}h {minutes}m"),
        (days, 0, _) => format!("{days}d"),
        (days, hours, _) => format!("{days}d {hours}h"),
    }
}

/// The notice of a usage limit, with when it resets as far as the agent
/// said and it is still ahead of `now` (Unix seconds).
pub(super) fn limit_text(limit: &UsageLimitEvent, now: u64) -> String {
    /// A reset further off than a year is a misread, not a time to show.
    const FURTHEST: u64 = 366 * 86_400;
    let used_percent = limit.used_percent.min(100);
    let resets_at = if limit.resets_at > 100_000_000_000 {
        limit.resets_at / 1000
    } else {
        limit.resets_at
    };
    let wait = resets_at
        .checked_sub(now)
        .filter(|wait| resets_at > 0 && (1..=FURTHEST).contains(wait))
        .map(duration);
    match (limit.reached, wait) {
        (true, Some(wait)) => tr!("Usage limit reached. Resets in %@.", wait.as_str()),
        (true, None) => tr!("Usage limit reached."),
        (false, Some(wait)) if used_percent > 0 => tr!(
            "Approaching usage limit (%lld%%). Resets in %@.",
            i64::from(used_percent),
            wait.as_str()
        ),
        (false, None) if used_percent > 0 => {
            tr!("Approaching usage limit (%lld%%).", i64::from(used_percent))
        }
        (false, Some(wait)) => tr!("Approaching usage limit. Resets in %@.", wait.as_str()),
        (false, None) => tr!("Approaching usage limit."),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(tokens: u64, window: u64) -> Usage {
        Usage {
            context_tokens: tokens,
            context_window: window,
            ..Usage::default()
        }
    }

    #[test]
    fn the_meter_needs_a_window() {
        assert_eq!(Meter::of(&usage(5000, 0)), None);
        assert!(Meter::of(&usage(0, 200_000)).is_some());
    }

    #[test]
    fn the_meter_warns_at_80_and_fails_at_95() {
        let level = |tokens| Meter::of(&usage(tokens, 200_000)).map(|meter| meter.level());
        assert_eq!(level(0), Some(Level::Normal));
        assert_eq!(level(158_000), Some(Level::Normal));
        assert_eq!(level(160_000), Some(Level::Warning));
        assert_eq!(level(188_000), Some(Level::Warning));
        assert_eq!(level(190_000), Some(Level::Error));
        // Past the window is still 100%, not more.
        let over = Meter::of(&usage(250_000, 200_000));
        assert_eq!(over.map(|meter| meter.percent()), Some(100));
    }

    #[test]
    fn the_tooltip_names_tokens_and_share() {
        let meter = Meter::of(&usage(45_000, 200_000));
        assert_eq!(
            meter.map(|meter| meter.tooltip()).as_deref(),
            Some("Context: 45,000 / 200,000 tokens (23%)")
        );
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000_000), "1,000,000");
    }

    #[test]
    fn a_limit_says_when_it_resets() {
        let limit = |reached, used_percent, resets_at| UsageLimitEvent {
            reached,
            used_percent,
            resets_at,
        };
        let now = 1_000_000;
        assert_eq!(
            limit_text(&limit(true, 100, now + 8_100), now),
            "Usage limit reached. Resets in 2h 15m."
        );
        assert_eq!(
            limit_text(&limit(false, 85, now + 2_700), now),
            "Approaching usage limit (85%). Resets in 45m."
        );
        assert_eq!(
            limit_text(&limit(true, 0, now + 3 * 86_400), now),
            "Usage limit reached. Resets in 3d."
        );
        assert_eq!(
            limit_text(&limit(false, 250, now + 2_700), now),
            "Approaching usage limit (100%). Resets in 45m."
        );
        // Milliseconds are read as such; absurd times say nothing.
        assert_eq!(
            limit_text(&limit(true, 100, 1_800_008_100_000), 1_800_000_000),
            "Usage limit reached. Resets in 2h 15m."
        );
        assert_eq!(
            limit_text(&limit(true, 100, now + 900 * 86_400), now),
            "Usage limit reached."
        );
        // Unknown or past resets say nothing of a time.
        assert_eq!(limit_text(&limit(true, 0, 0), now), "Usage limit reached.");
        assert_eq!(
            limit_text(&limit(false, 0, now - 5), now),
            "Approaching usage limit."
        );
    }
}
