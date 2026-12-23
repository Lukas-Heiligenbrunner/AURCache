use std::str::FromStr;

pub trait ParseSetting: Sized + Clone {
    /// The value `s` stands for.
    ///
    /// # Errors
    /// What a value must be, such as `expected a whole number`, without the
    /// value itself: the warning that shows it names the value already.
    fn parse_setting(s: &str) -> Result<Self, String>;
}
/// A span of time above zero, written as a duration (`1h`, `90m`, `1h30m`, or
/// plain seconds) and held as seconds.
///
/// Its own type for the reason [`ByteSize`] is: a plain number parse would
/// read `1h` as garbage and quietly fall back to the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seconds(pub u64);

impl ParseSetting for Seconds {
    fn parse_setting(s: &str) -> Result<Self, String> {
        aurcache_common::settings::parse_positive_duration(s)
            .map(Seconds)
            .ok_or_else(|| "expected a duration above zero such as 1h".to_string())
    }
}

/// A byte count above zero, written as a size (`20G`, `512M`, `1024`).
///
/// Its own type rather than `u64`, whose plain number parse would read `20G`
/// as garbage and quietly fall back to the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl ParseSetting for ByteSize {
    fn parse_setting(s: &str) -> Result<Self, String> {
        aurcache_common::settings::parse_positive_size(s)
            .map(ByteSize)
            .ok_or_else(|| "expected a size above zero such as 20G".to_string())
    }
}

/// The name of a worker-held SSH key, as
/// [`aurcache_common::ssh_key::validate_name`] accepts it.
///
/// Its own type so that a name is checked wherever it is read from, and not
/// only when the API stores one: `BUILD_SSH_KEY=Default` in the environment is
/// no name, and reads as the default, `default`, with a warning, as any value
/// that does not parse does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshKeyName(pub String);

impl ParseSetting for SshKeyName {
    fn parse_setting(s: &str) -> Result<Self, String> {
        aurcache_common::ssh_key::validate_name(s)
            .map(|()| Self(s.to_string()))
            .map_err(|_| {
                format!(
                    "expected an SSH key name, made of {}",
                    aurcache_common::ssh_key::rule()
                )
            })
    }
}

impl ParseSetting for aurcache_common::settings::LocalNetworkMode {
    fn parse_setting(s: &str) -> Result<Self, String> {
        s.parse()
            .map_err(|_| "expected auto, on or off".to_string())
    }
}

impl ParseSetting for String {
    fn parse_setting(s: &str) -> Result<Self, String> {
        Ok(s.to_string())
    }
}

impl ParseSetting for bool {
    /// Accepts the spellings that turn up in environment variables, not just
    /// Rust's `true`/`false` — `BUILD_ON_NEW_VERSION=1` should work.
    fn parse_setting(s: &str) -> Result<Self, String> {
        aurcache_common::settings::parse_boolean(s)
            .map_err(|_| "expected true or false (or yes/no, on/off, 1/0)".to_string())
    }
}

impl<T> ParseSetting for Option<T>
where
    T: FromStr + Clone,
    <T as FromStr>::Err: std::fmt::Display,
{
    fn parse_setting(s: &str) -> Result<Self, String> {
        if s.trim().is_empty() {
            Ok(None)
        } else {
            s.parse::<T>().map(Some).map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ByteSize, ParseSetting, Seconds, SshKeyName};
    use aurcache_common::settings::Setting;

    /// A duration setting reads what the worker's do: units, or plain seconds
    /// as it always took.
    #[test]
    fn durations_take_units_and_plain_seconds() {
        assert_eq!(Seconds::parse_setting("1h"), Ok(Seconds(3600)));
        assert_eq!(Seconds::parse_setting("90m"), Ok(Seconds(5400)));
        assert_eq!(Seconds::parse_setting("3600"), Ok(Seconds(3600)));
        assert!(Seconds::parse_setting("an hour").is_err());
        assert!(Seconds::parse_setting("0").is_err());
    }

    /// Zero is refused as the API refuses it, so `MAX_ARTIFACT_SIZE=0` reads
    /// as the default.
    #[test]
    fn sizes_take_units_but_not_zero() {
        assert_eq!(ByteSize::parse_setting("1024"), Ok(ByteSize(1024)));
        assert!(ByteSize::parse_setting("0").is_err());
    }

    /// Settings can come from environment variables, where `1` and `yes` are
    /// as idiomatic as `true`. Rejecting them would silently disable a feature
    /// someone believes they turned on.
    #[test]
    fn booleans_accept_the_spellings_people_actually_write() {
        for on in ["true", "TRUE", "1", "yes", "on", " true "] {
            assert_eq!(bool::parse_setting(on), Ok(true), "{on:?}");
        }
        for off in ["false", "0", "no", "off", ""] {
            assert_eq!(bool::parse_setting(off), Ok(false), "{off:?}");
        }
    }

    /// A key name is read as the API checks one before storing it, so a value
    /// from the environment that is no name does not parse, and reads as the
    /// default.
    #[test]
    fn an_ssh_key_name_is_checked_wherever_it_is_read() {
        let read = SshKeyName::parse_setting;
        assert_eq!(read("default"), Ok(SshKeyName("default".to_string())));
        assert_eq!(read("gitlab"), Ok(SshKeyName("gitlab".to_string())));
        for bad in [
            "Default",
            " default",
            "default\n",
            "/run/secrets/key",
            "../id",
        ] {
            assert!(read(bad).is_err(), "{bad:?}");
            assert!(Setting::BuildSshKey.validate(bad).is_err(), "{bad:?}");
        }
    }

    /// A typo must not quietly read as `false` — that is the failure mode
    /// where someone thinks a feature is on and it never runs.
    #[test]
    fn an_unrecognised_boolean_is_an_error() {
        assert!(bool::parse_setting("ture").is_err());
        assert!(bool::parse_setting("enabled").is_err());
    }
}
