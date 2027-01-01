use std::env;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};

use serde::Serialize;

/// Default local listen port when `SHOP_PORT` is unset.
pub const DEFAULT_PORT: u16 = 4100;
/// Default PostgreSQL libpq connection string when `SHOP_DB` is unset.
pub const DEFAULT_DB: &str = "host=127.0.0.1 port=55432 user=shop dbname=shop";

/// Spending-limit query mode selected by `SHOP_QUERY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QueryMode {
    Slow,
    Fixed,
}

impl QueryMode {
    fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw {
            "slow" => Ok(Self::Slow),
            "fixed" => Ok(Self::Fixed),
            other => Err(ConfigError::InvalidQueryMode(other.to_owned())),
        }
    }
}

/// Validated runtime settings for the demo shop server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub port: u16,
    pub db: String,
    pub query_mode: QueryMode,
}

impl Config {
    /// Reads and validates configuration from process environment variables.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    /// Reads and validates configuration using the supplied lookup function.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let query_raw = lookup("SHOP_QUERY").ok_or(ConfigError::MissingQueryMode)?;
        let query_mode = QueryMode::parse(&query_raw)?;

        let port = match lookup("SHOP_PORT") {
            Some(raw) => {
                let parsed: u16 = raw
                    .parse()
                    .map_err(|_| ConfigError::InvalidPort(raw.clone()))?;
                if parsed == 0 {
                    return Err(ConfigError::InvalidPort(raw));
                }
                parsed
            }
            None => DEFAULT_PORT,
        };

        let db = lookup("SHOP_DB").unwrap_or_else(|| DEFAULT_DB.to_owned());

        Ok(Self {
            port,
            db,
            query_mode,
        })
    }

    /// Returns the loopback-only socket address to bind.
    pub fn bind_addr(&self) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, self.port))
    }
}

/// Configuration validation failures reported before the server starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    MissingQueryMode,
    InvalidQueryMode(String),
    InvalidPort(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingQueryMode => {
                write!(f, "SHOP_QUERY must be set to \"slow\" or \"fixed\"")
            }
            Self::InvalidQueryMode(value) => {
                write!(
                    f,
                    "invalid SHOP_QUERY value \"{value}\": expected \"slow\" or \"fixed\""
                )
            }
            Self::InvalidPort(value) => {
                write!(f, "invalid SHOP_PORT value \"{value}\": expected 1..=65535")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn accepts_slow_and_fixed_with_defaults() {
        let slow = Config::from_lookup(lookup_from(&[("SHOP_QUERY", "slow")])).unwrap();
        assert_eq!(slow.query_mode, QueryMode::Slow);
        assert_eq!(slow.port, DEFAULT_PORT);
        assert_eq!(slow.db, DEFAULT_DB);
        assert_eq!(slow.bind_addr(), SocketAddr::from(([127, 0, 0, 1], 4100)));

        let fixed = Config::from_lookup(lookup_from(&[
            ("SHOP_QUERY", "fixed"),
            ("SHOP_PORT", "4205"),
            ("SHOP_DB", "host=127.0.0.1 port=55555 user=shop dbname=shop"),
        ]))
        .unwrap();
        assert_eq!(fixed.query_mode, QueryMode::Fixed);
        assert_eq!(fixed.port, 4205);
        assert_eq!(fixed.db, "host=127.0.0.1 port=55555 user=shop dbname=shop");
    }

    #[test]
    fn rejects_missing_or_unknown_query_mode() {
        assert_eq!(
            Config::from_lookup(lookup_from(&[])),
            Err(ConfigError::MissingQueryMode)
        );
        assert_eq!(
            Config::from_lookup(lookup_from(&[("SHOP_QUERY", "fast")])),
            Err(ConfigError::InvalidQueryMode("fast".to_owned()))
        );
        assert_eq!(
            Config::from_lookup(lookup_from(&[("SHOP_QUERY", "")])),
            Err(ConfigError::InvalidQueryMode(String::new()))
        );
    }

    #[test]
    fn rejects_invalid_port() {
        assert_eq!(
            Config::from_lookup(lookup_from(&[("SHOP_QUERY", "slow"), ("SHOP_PORT", "0")])),
            Err(ConfigError::InvalidPort("0".to_owned()))
        );
        assert_eq!(
            Config::from_lookup(lookup_from(&[("SHOP_QUERY", "slow"), ("SHOP_PORT", "abc")])),
            Err(ConfigError::InvalidPort("abc".to_owned()))
        );
    }
}
