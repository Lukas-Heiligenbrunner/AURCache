//! The warning for an environment variable whose value does not parse.

use aurcache_common::server_env::Var;
use std::fmt;

/// A variable whose value does not parse, so the server uses a default
/// instead. Shown, it says what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unparsed<'a> {
    pub var: Var,
    pub value: &'a str,
    /// What would parse, such as `expected a whole number`.
    pub expected: &'a str,
    /// The value used instead, as it is written.
    pub default: &'a str,
}

impl fmt::Display for Unparsed<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            var,
            value,
            expected,
            default,
        } = self;
        write!(
            f,
            "{var} is {value:?}: {expected}. The server uses the built-in default, {default}. \
             Set {var} to a valid value, or unset it."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Unparsed;
    use aurcache_common::server_env::MAX_ATTEMPTS;

    #[test]
    fn says_what_was_expected_and_how_to_fix_it() {
        let warning = Unparsed {
            var: MAX_ATTEMPTS,
            value: "lots",
            expected: "expected a whole number",
            default: "3",
        };
        assert_eq!(
            warning.to_string(),
            "MAX_ATTEMPTS is \"lots\": expected a whole number. The server uses the built-in \
             default, 3. Set MAX_ATTEMPTS to a valid value, or unset it."
        );
    }
}
