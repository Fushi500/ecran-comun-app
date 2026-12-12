//! Which of a host's virtual displays an extender shows. Shared by every extender (the
//! Linux station, the Android viewer): a host can serve several extenders at once, one
//! virtual display each, so an extender starts with the first virtual display and, when
//! the host says another device already streams it, moves on to the next one advertised.

use ec_core::host::REFUSED_TAKEN;
use ec_core::proto::msg::DisplayInfo;

/// Whether a subscription was refused only because another device has that display.
pub fn is_taken(reason: &str) -> bool {
    reason == REFUSED_TAKEN
}

/// The virtual display to subscribe to: the first one `advertised` (in the host's order)
/// that is not in `refused`. `None` when every one is taken, or the host has none.
pub fn choose_display(advertised: &[DisplayInfo], refused: &[u8]) -> Option<u8> {
    preferred_virtual(advertised, refused, 2)
}

/// The virtual display to subscribe to for `place` (2nd, 3rd... screen): prefers the
/// `(place - 2)`-th virtual display in `advertised` and falls back to the next virtual
/// display not in `refused` (wrapping to the start). `None` when every virtual display is
/// refused or the host advertises none.
pub fn preferred_virtual(advertised: &[DisplayInfo], refused: &[u8], place: u8) -> Option<u8> {
    let virtuals: Vec<u8> = advertised.iter().filter(|d| d.is_virtual).map(|d| d.id).collect();
    if virtuals.is_empty() {
        return None;
    }
    let start = usize::from(place.saturating_sub(2));
    let start = if start < virtuals.len() { start } else { 0 };
    virtuals[start..].iter().chain(&virtuals[..start]).copied().find(|id| !refused.contains(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: u8, is_virtual: bool) -> DisplayInfo {
        DisplayInfo { id, name: format!("d{id}"), width: 1920, height: 1080, refresh_hz: 60, is_virtual }
    }

    #[test]
    fn first_virtual_display_then_the_next_after_a_refusal() {
        let host = [display(0, false), display(16, true), display(17, true)];
        assert_eq!(choose_display(&host, &[]), Some(16));
        assert_eq!(choose_display(&host, &[16]), Some(17));
        assert_eq!(choose_display(&host, &[16, 17]), None);
        // A refused id that is not advertised changes nothing; real displays are never chosen.
        assert_eq!(choose_display(&host, &[3]), Some(16));
        assert_eq!(choose_display(&[display(0, false)], &[]), None);
        assert_eq!(choose_display(&[], &[]), None);
    }

    #[test]
    fn preferred_virtual_picks_by_place_and_falls_back_to_next_free() {
        let host = [display(0, false), display(16, true), display(17, true), display(18, true)];
        // Place 2 -> 0th virtual (16), place 3 -> 1st (17), place 4 -> 2nd (18).
        assert_eq!(preferred_virtual(&host, &[], 2), Some(16));
        assert_eq!(preferred_virtual(&host, &[], 3), Some(17));
        assert_eq!(preferred_virtual(&host, &[], 4), Some(18));
        // Preferred taken -> falls back to the next free virtual, wrapping around.
        assert_eq!(preferred_virtual(&host, &[17], 3), Some(18));
        assert_eq!(preferred_virtual(&host, &[17, 18], 3), Some(16));
        assert_eq!(preferred_virtual(&host, &[18], 4), Some(16));
        assert_eq!(preferred_virtual(&host, &[16, 17, 18], 3), None);
        // Place past the virtual count falls back to the first free one; place < 2 acts like 2.
        assert_eq!(preferred_virtual(&host, &[], 5), Some(16));
        assert_eq!(preferred_virtual(&host, &[16], 5), Some(17));
        assert_eq!(preferred_virtual(&host, &[], 0), Some(16));
        assert_eq!(preferred_virtual(&host, &[], 1), Some(16));
        assert_eq!(preferred_virtual(&[display(0, false)], &[], 2), None);
    }

    #[test]
    fn only_the_taken_refusal_moves_on() {
        assert!(is_taken(REFUSED_TAKEN));
        assert!(!is_taken("no such display"));
        assert!(!is_taken("codec not available on this host"));
    }
}
