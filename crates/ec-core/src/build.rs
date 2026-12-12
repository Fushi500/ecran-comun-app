//! Which build this binary is. A release build carries its build number N (the count of
//! first-parent commits on main) and its commit, set at compile time through `EC_BUILD`
//! and `EC_COMMIT` (see `build.rs`); a developer build carries neither and says `dev`.
//!
//! Devices tell each other their build in `Hello.software`:
//! `ecran-comun 0.1.0+b412.abc1234`, or `ecran-comun 0.1.0+dev`. Older versions sent
//! `ecran-comun 0.1.0`, which has no build.

/// `0.1.0 (build 412, abc1234)` or `0.1.0 (dev build)`: what `--version` and `info` print
/// after the program name.
pub const VERSION_TEXT: &str = env!("EC_VERSION_TEXT");

/// What this binary sends in `Hello.software`.
pub const SOFTWARE: &str = env!("EC_SOFTWARE");

/// The commit of a release build (7 characters); `None` for a developer build.
pub const COMMIT: Option<&str> = option_env!("EC_BUILD_COMMIT");

/// The build number of this binary; `None` for a developer build.
pub fn number() -> Option<u32> {
    option_env!("EC_BUILD_NUMBER").and_then(|n| n.parse().ok())
}

/// The build number in a `Hello.software` string, if it has one: `412` from
/// `ecran-comun 0.1.0+b412.abc1234`; `None` for a developer build, an older version that
/// sent no build, or anything else.
pub fn build_of(software: &str) -> Option<u32> {
    let (_, metadata) = software.split_once('+')?;
    let rest = metadata.strip_prefix('b')?;
    let digits = rest.split_once('.').map_or(rest, |(digits, _)| digits);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_of_reads_the_number_after_plus_b() {
        assert_eq!(build_of("ecran-comun 0.1.0+b412.abc1234"), Some(412));
        assert_eq!(build_of("ecran-comun 0.2.0+b7"), Some(7));
        assert_eq!(build_of("ecran-comun 0.1.0+b0.0000000"), Some(0));
    }

    #[test]
    fn build_of_is_none_without_a_build() {
        for software in [
            "ecran-comun 0.1.0",
            "ecran-comun 0.1.0+dev",
            "ecran-comun 0.1.0+b",
            "ecran-comun 0.1.0+b.abc1234",
            "ecran-comun 0.1.0+b-1.abc1234",
            "ecran-comun 0.1.0+b12x.abc1234",
            "ecran-comun 0.1.0+b99999999999.abc1234",
            "",
            "test",
        ] {
            assert_eq!(build_of(software), None, "{software:?}");
        }
    }

    #[test]
    fn this_binary_reads_its_own_build() {
        assert_eq!(build_of(SOFTWARE), number());
    }
}
