//! Reads typed settings through one lookup and collects every value it cannot
//! read, so a deployment learns of all of them from one failed start.

use std::cell::RefCell;
use std::str::FromStr;

use crate::config::ConfigError;

type Lookup = Box<dyn Fn(&str) -> Option<String>>;

/// A blank value reads as unset, which is how Compose passes an unset variable
/// and Helm a missing key. A reading that fails returns the default and is
/// reported by [`EnvReader::finish`].
pub struct EnvReader {
    lookup: Lookup,
    rejected: RefCell<Vec<String>>,
}

impl EnvReader {
    pub fn new(lookup: impl Fn(&str) -> Option<String> + 'static) -> Self {
        Self {
            lookup: Box::new(lookup),
            rejected: RefCell::default(),
        }
    }

    /// `key`, trimmed; `None` when unset or blank.
    pub fn text(&self, key: &str) -> Option<String> {
        (self.lookup)(key)
            .map(|raw| raw.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    /// `key` read by `parse`, which returns `None` for a value it rejects.
    /// `expected` completes "`key` must be …".
    pub fn parsed<T>(
        &self,
        key: &str,
        expected: &str,
        parse: impl FnOnce(&str) -> Option<T>,
    ) -> Option<T> {
        let raw = self.text(key)?;
        let value = parse(&raw);
        if value.is_none() {
            self.reject(format!("{key} must be {expected}, not `{raw}`"));
        }
        value
    }

    pub fn number<T: FromStr>(&self, key: &str) -> Option<T> {
        self.parsed(key, "a number in range", |raw| {
            raw.parse().ok().or_else(|| plain_digits(raw)?.parse().ok())
        })
    }

    pub fn number_or<T: FromStr>(&self, key: &str, default: T) -> T {
        self.number(key).unwrap_or(default)
    }

    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.parsed(key, "true or false", parse_flag)
            .unwrap_or(default)
    }

    /// `key` decoded as JSON. The error names the position only: the value or
    /// serde's quote of it can hold a secret.
    pub fn json<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let raw = self.text(key)?;
        serde_json::from_str(&raw)
            .inspect_err(|e| {
                self.reject(format!(
                    "{key} is not the expected JSON (line {}, column {})",
                    e.line(),
                    e.column()
                ));
            })
            .ok()
    }

    /// The value of a parser that reports its own failure, else the default.
    pub fn accept<T: Default>(&self, result: Result<T, ConfigError>) -> T {
        result.unwrap_or_else(|ConfigError::Invalid(reason)| {
            self.reject(reason);
            T::default()
        })
    }

    /// Fails naming every rejected value.
    pub fn finish(&self) -> Result<(), ConfigError> {
        let rejected = self.rejected.borrow();
        if rejected.is_empty() {
            return Ok(());
        }
        Err(ConfigError::Invalid(rejected.join("; ")))
    }

    fn reject(&self, reason: String) {
        self.rejected.borrow_mut().push(reason);
    }
}

/// `1.048576e+06` as `1048576`: Helm renders a values integer of a million or
/// more in scientific notation.
fn plain_digits(raw: &str) -> Option<String> {
    let value: f64 = raw.contains(['e', 'E']).then(|| raw.parse().ok())??;
    (value.is_finite() && value.fract() == 0.0).then(|| format!("{value:.0}"))
}

fn parse_flag(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(vars: &[(&str, &str)]) -> EnvReader {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        EnvReader::new(move |key: &str| {
            vars.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        })
    }

    #[test]
    fn an_unset_or_blank_variable_keeps_its_default() {
        let env = reader(&[("BLANK", "  ")]);

        for key in ["UNSET", "BLANK"] {
            assert_eq!(env.number_or(key, 365), 365);
            assert!(env.flag(key, true));
            assert!(!env.flag(key, false));
            assert_eq!(env.json::<Vec<String>>(key), None);
        }
        env.finish().unwrap();
    }

    #[test]
    fn a_flag_reads_the_same_spellings_whatever_its_default() {
        for default in [true, false] {
            for value in ["1", "true", "TRUE", "yes", "on", " on "] {
                assert!(reader(&[("FLAG", value)]).flag("FLAG", default), "{value}");
            }
            for value in ["0", "false", "False", "no", "off"] {
                assert!(!reader(&[("FLAG", value)]).flag("FLAG", default), "{value}");
            }
        }
    }

    #[test]
    fn an_integer_in_helms_scientific_notation_is_read() {
        let env = reader(&[("BYTES", "1.048576e+06"), ("HALF", "1.5e+00")]);

        assert_eq!(env.number::<usize>("BYTES"), Some(1_048_576));
        assert_eq!(env.number::<u32>("HALF"), None);
        assert!(env.finish().unwrap_err().to_string().contains("HALF"));
    }

    #[test]
    fn every_unreadable_value_is_named_in_one_error() {
        let env = reader(&[
            ("PORT", "80x"),
            ("DAYS", "-1"),
            ("FLAG", "sometimes"),
            ("ENTRIES", "[{\"name\":\"sk-secret\"}"),
            ("GOOD", "7"),
        ]);

        assert_eq!(env.number_or::<u16>("PORT", 8080), 8080);
        assert_eq!(env.number_or::<u32>("DAYS", 365), 365);
        assert!(env.flag("FLAG", true));
        assert_eq!(env.json::<Vec<String>>("ENTRIES"), None);
        assert_eq!(
            env.accept::<u8>(Err(ConfigError::Invalid("MODE: typo".into()))),
            0
        );
        assert_eq!(env.number_or("GOOD", 1), 7);

        let error = env.finish().unwrap_err().to_string();
        for named in ["PORT", "80x", "DAYS", "FLAG", "ENTRIES", "MODE: typo"] {
            assert!(error.contains(named), "{named} missing from {error}");
        }
        assert!(!error.contains("GOOD"));
        assert!(!error.contains("sk-secret"));
    }
}
