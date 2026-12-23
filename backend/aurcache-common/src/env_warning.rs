//! The warning for an environment variable whose value does not parse.

use std::fmt;

/// The program that reads a variable, as a warning names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    Server,
    Worker,
}

impl fmt::Display for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Server => "server",
            Self::Worker => "worker",
        })
    }
}

/// A variable whose value does not parse, so `reader` uses a default
/// instead. Shown, it says what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unparsed<'a> {
    pub reader: Reader,
    pub var: &'a str,
    pub value: &'a str,
    /// What would parse, such as `expected a whole number`.
    pub expected: &'a str,
    /// The value used instead, as it is written.
    pub default: &'a str,
}

impl fmt::Display for Unparsed<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            reader,
            var,
            value,
            expected,
            default,
        } = self;
        write!(
            f,
            "{var} is {value:?}: {expected}. The {reader} uses the built-in default, {default}. \
             Set {var} to a valid value, or unset it."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Reader, Unparsed};

    #[test]
    fn says_what_was_expected_and_how_to_fix_it() {
        let warning = Unparsed {
            reader: Reader::Server,
            var: "MAX_ATTEMPTS",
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

    #[test]
    fn names_the_program_that_reads_the_variable() {
        let warning = Unparsed {
            reader: Reader::Worker,
            var: "DEMO_BUILD_SECS",
            value: "soon",
            expected: "expected seconds, or a duration such as 90s",
            default: "3s",
        };
        assert_eq!(
            warning.to_string(),
            "DEMO_BUILD_SECS is \"soon\": expected seconds, or a duration such as 90s. The \
             worker uses the built-in default, 3s. Set DEMO_BUILD_SECS to a valid value, or unset \
             it."
        );
    }
}
