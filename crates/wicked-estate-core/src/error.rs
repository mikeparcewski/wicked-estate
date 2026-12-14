//! The engine error type. Crates return [`Result`] so failures are typed, not stringly-panicked.
//!
//! # Structured error kind (#764)
//!
//! A caller that must decide what to do with a failed write (retry later, dead-letter the entry,
//! bound a repeatable timeout) asks [`Error::kind`] and [`Error::sqlstate`] instead of matching
//! message text. The kind is stable; the text is for humans and may change or be localized.
//!
//! To keep [`Error`] source-compatible (no new variant, no changed payload) a classified
//! [`Error::Storage`] message starts with a fixed, anchored tag, `[estate:kind=<kind> sqlstate=<XXXXX|->] `,
//! built by [`Error::storage_classified`]. The tag also survives the MCP, FFI and core-ts
//! boundaries, where only the string crosses: [`ErrorKind::from_message`] reads it there.
//! The tag never carries a password or connection spec: it holds a kind and a 5-character SQLSTATE.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Why an operation failed, stable across releases. Match with a wildcard arm: more kinds may come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    /// The server refused a write because the transaction or server is read-only
    /// (SQLSTATE 25006: a failover in progress, a replica). An outage; the entry is healthy.
    ReadOnly,
    /// Only a dead or restarting connection or server produces these, an explicit allowlist:
    /// connection exceptions (`08*` except `08P01`), admin shutdown, crash recovery and the like
    /// (`57P01`..`57P05`), too many connections (`53300`), an idle-in-transaction timeout
    /// (`25P03`), an unknown commit outcome (`40003`), a transport (`Io`) failure, or a pool
    /// acquire timeout (`PoolTimedOut`). An outage: hold the queue, retry later. A consumer should
    /// still bound a pool timeout that repeats. TLS, protocol and all of class `58` (including
    /// `58030` io_error, which can repeat for one page) are NOT here: they are `Other`.
    Connection,
    /// The server cancelled a statement at its `statement_timeout` (SQLSTATE 57014).
    /// Repeatable for the same statement: bound the retries.
    Timeout,
    /// A serialization failure or other transaction rollback (`40000`, `40001`), or a lock
    /// acquisition failure (`55P03` lock_not_available: transient, it clears when the holder
    /// ends). Nothing else in class `55` is here. Retry now.
    Serialization,
    /// A deadlock was detected (`40P01`). Retry now.
    Deadlock,
    /// The data was refused: integrity constraint (`23*`) or data exception (`22*`).
    /// A per-entry refusal: retrying the same entry cannot succeed.
    Constraint,
    /// A resource limit the statement itself hits again on retry (`53100` disk full and `53200`
    /// out of memory, which repeat for a write of the same size, `53400`
    /// configuration_limit_exceeded such as an operation over `temp_file_limit`, and any other
    /// `53*` except `53300`). NOT an outage and NOT retryable: the same
    /// statement hits it again, so a consumer must bound it like a [`ErrorKind::Timeout`]
    /// (count an attempt, then dead-letter), never hold a queue on it.
    ResourceLimit,
    /// The thing asked for does not exist.
    NotFound,
    /// Anything else, including a Postgres error this table does not name.
    Other,
}

impl ErrorKind {
    /// The stable wire name: `read_only`, `connection`, `timeout`, `resource_limit`,
    /// `serialization`, `deadlock`, `constraint`, `not_found`, `other`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Connection => "connection",
            Self::Timeout => "timeout",
            Self::ResourceLimit => "resource_limit",
            Self::Serialization => "serialization",
            Self::Deadlock => "deadlock",
            Self::Constraint => "constraint",
            Self::NotFound => "not_found",
            Self::Other => "other",
        }
    }

    /// The inverse of [`ErrorKind::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "read_only" => Self::ReadOnly,
            "connection" => Self::Connection,
            "timeout" => Self::Timeout,
            "resource_limit" => Self::ResourceLimit,
            "serialization" => Self::Serialization,
            "deadlock" => Self::Deadlock,
            "constraint" => Self::Constraint,
            "not_found" => Self::NotFound,
            "other" => Self::Other,
            _ => return None,
        })
    }

    /// The server (or the path to it) is down or read-only: the entry is healthy, hold the queue.
    pub const fn is_outage(self) -> bool {
        matches!(self, Self::ReadOnly | Self::Connection)
    }

    /// The same operation may succeed if tried again soon, with no change to the entry.
    /// `Timeout` and `ResourceLimit` are not here: a repeatable statement fails again, so the
    /// caller bounds it.
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::ReadOnly | Self::Connection | Self::Serialization | Self::Deadlock
        )
    }

    /// Classify a Postgres SQLSTATE. `statement_timeout` says a `57014` was the statement
    /// timeout (a user cancel is also `57014` and is not a timeout).
    ///
    /// `Connection` is an explicit ALLOWLIST of states only a dead or restarting connection or
    /// server produces. Every SQLSTATE not named here, all of class `58` (`58030` included) and
    /// all of `55*` except `55P03` (`Serialization`), is [`ErrorKind::Other`] (or its specific kind): never an outage, so a
    /// consumer spends an attempt on it and one entry that fails repeatably can never hold a queue.
    pub fn from_sqlstate(code: &str, statement_timeout: bool) -> Self {
        match code {
            "25006" => Self::ReadOnly,
            "57014" if statement_timeout => Self::Timeout,
            "40000" | "40001" | "55P03" => Self::Serialization,
            "40002" => Self::Constraint,
            "40P01" => Self::Deadlock,
            // The Connection allowlist.
            "40003" | "25P03" | "53300" => Self::Connection,
            "57P01" | "57P02" | "57P03" | "57P04" | "57P05" => Self::Connection,
            "08P01" => Self::Other,
            c if c.starts_with("08") => Self::Connection,
            c if c.starts_with("53") => Self::ResourceLimit,
            c if c.starts_with("23") || c.starts_with("22") => Self::Constraint,
            _ => Self::Other,
        }
    }

    /// Read the tag [`Error::storage_classified`] puts at the start of a message, for a consumer
    /// that only has the string (MCP, FFI, core-ts). Anchored at the start; `None` when absent.
    /// The SQLSTATE is `None` when the tag says `sqlstate=-`.
    pub fn from_message(msg: &str) -> Option<(Self, Option<&str>)> {
        // A `storage error: ` prefix (the Display form) is allowed.
        let msg = msg.strip_prefix("storage error: ").unwrap_or(msg);
        let rest = msg.strip_prefix("[estate:kind=")?;
        let (inner, _) = rest.split_once("] ")?;
        let (kind, state) = inner.split_once(" sqlstate=")?;
        let kind = Self::parse(kind)?;
        if state == "-" {
            return Some((kind, None));
        }
        Some((kind, Some(valid_sqlstate(state)?)))
    }
}

fn valid_sqlstate(s: &str) -> Option<&str> {
    (s.len() == 5
        && s.bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()))
    .then_some(s)
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("storage error: {0}")]
    Storage(String),
    #[error("extraction error: {0}")]
    Extraction(String),
    #[error("resolution error: {0}")]
    Resolution(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid argument: {0}")]
    Invalid(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    /// A storage error with a structured kind and, when the database gave one, its SQLSTATE.
    /// `message` is the human text; it is kept after the tag. A malformed `sqlstate` is dropped.
    pub fn storage_classified(
        kind: ErrorKind,
        sqlstate: Option<&str>,
        message: impl std::fmt::Display,
    ) -> Self {
        let state = sqlstate.and_then(valid_sqlstate).unwrap_or("-");
        Self::Storage(format!(
            "[estate:kind={} sqlstate={state}] {message}",
            kind.as_str()
        ))
    }

    /// What kind of failure this is. An untagged storage error is [`ErrorKind::Other`].
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Storage(m) => ErrorKind::from_message(m).map_or(ErrorKind::Other, |(k, _)| k),
            Self::NotFound(_) => ErrorKind::NotFound,
            _ => ErrorKind::Other,
        }
    }

    /// The 5-character Postgres SQLSTATE, when the server gave one.
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Self::Storage(m) => ErrorKind::from_message(m).and_then(|(_, s)| s),
            _ => None,
        }
    }

    /// Wrap a storage error with a note after its text, keeping its kind and SQLSTATE.
    /// Other variants become a plain [`Error::Storage`] carrying both texts.
    pub fn with_note(self, note: impl std::fmt::Display) -> Self {
        match self {
            Self::Storage(m) => Self::Storage(format!("{m}; {note}")),
            other => Self::Storage(format!("{other}; {note}")),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_round_trips_and_untagged_is_other() {
        let e = Error::storage_classified(ErrorKind::ReadOnly, Some("25006"), "read-only");
        assert_eq!(e.kind(), ErrorKind::ReadOnly);
        assert_eq!(e.sqlstate(), Some("25006"));
        assert_eq!(
            ErrorKind::from_message(&e.to_string()),
            Some((ErrorKind::ReadOnly, Some("25006")))
        );
        let none = Error::storage_classified(ErrorKind::Connection, None, "gone");
        assert_eq!(
            (none.kind(), none.sqlstate()),
            (ErrorKind::Connection, None)
        );
        let plain = Error::Storage("boom [estate:kind=timeout sqlstate=57014] ".into());
        assert_eq!((plain.kind(), plain.sqlstate()), (ErrorKind::Other, None));
        assert_eq!(Error::NotFound("x".into()).kind(), ErrorKind::NotFound);
    }

    #[test]
    fn bad_tags_are_not_trusted() {
        for m in [
            "[estate:kind=bogus sqlstate=25006] x",
            "[estate:kind=timeout sqlstate=5701] x",
            "[estate:kind=timeout sqlstate=57p14] x",
        ] {
            assert_eq!(ErrorKind::from_message(m), None, "{m}");
        }
    }

    #[test]
    fn all_of_class_58_and_55_is_other() {
        for c in [
            "58000", "58030", "58P01", "58P02", "55000", "55006", "55P02", "55P04",
        ] {
            assert_eq!(ErrorKind::from_sqlstate(c, false), ErrorKind::Other, "{c}");
        }
    }

    #[test]
    fn resource_limit_is_neither_outage_nor_retryable() {
        let k = ErrorKind::ResourceLimit;
        assert!(!k.is_outage() && !k.is_retryable());
        assert_eq!(ErrorKind::parse(k.as_str()), Some(k));
    }

    #[test]
    fn with_note_keeps_kind() {
        let e = Error::storage_classified(ErrorKind::Deadlock, Some("40P01"), "dead")
            .with_note("rollback also failed");
        assert_eq!(
            (e.kind(), e.sqlstate()),
            (ErrorKind::Deadlock, Some("40P01"))
        );
    }

    #[test]
    fn sqlstate_table() {
        use ErrorKind::*;
        for (c, t, k) in [
            ("25006", false, ReadOnly),
            ("08006", false, Connection),
            ("57P01", false, Connection),
            ("53300", false, Connection),
            ("53100", false, ResourceLimit),
            ("53200", false, ResourceLimit),
            ("08P01", false, Other),
            ("58P01", false, Other),
            ("58P02", false, Other),
            ("53400", false, ResourceLimit),
            ("53000", false, ResourceLimit),
            ("40000", false, Serialization),
            ("40002", false, Constraint),
            ("40003", false, Connection),
            ("57P04", false, Connection),
            ("57P05", false, Connection),
            ("25P03", false, Connection),
            ("25P02", false, Other),
            ("58030", false, Other),
            ("58000", false, Other),
            ("58P01", false, Other),
            ("55P03", false, Serialization),
            ("55000", false, Other),
            ("40004", false, Other),
            ("57014", true, Timeout),
            ("57014", false, Other),
            ("40001", false, Serialization),
            ("40P01", false, Deadlock),
            ("23505", false, Constraint),
            ("22001", false, Constraint),
            ("42601", false, Other),
        ] {
            assert_eq!(ErrorKind::from_sqlstate(c, t), k, "{c}");
        }
    }
}
