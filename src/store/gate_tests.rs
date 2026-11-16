//! Unit tests for `gate.rs`: how a failed `COMMIT` is read, and how long
//! Postgres lets a reservation sit idle.

use std::{borrow::Cow, error::Error as StdError, fmt};

use sqlx::error::{DatabaseError, ErrorKind};

use super::*;

/// A database error that carries only its SQLSTATE.
#[derive(Debug)]
struct Sqlstate(&'static str);

impl fmt::Display for Sqlstate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SQLSTATE {}", self.0)
    }
}

impl StdError for Sqlstate {}

impl DatabaseError for Sqlstate {
    fn message(&self) -> &str {
        "a database error"
    }

    fn code(&self) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(self.0))
    }

    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn StdError + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn StdError + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> ErrorKind {
        ErrorKind::Other
    }
}

fn database(code: &'static str) -> sqlx::Error {
    sqlx::Error::Database(Box::new(Sqlstate(code)))
}

#[test]
fn a_commit_postgres_refused_rolled_back_and_one_whose_connection_failed_is_unknown() {
    // Arrange: Postgres's answer about the transaction (a constraint, a
    // serialisation failure, a deadlock, a lock or statement timeout,
    // the session ended for sitting idle in it), against the
    // connection's end (the server shutting down, a connection failure,
    // a demoted primary) or no answer from Postgres at all.
    let refused = ["23505", "40001", "40P01", "55P03", "57014", "25P03"];
    let unknown = [
        database("57P01"),
        database("08006"),
        database("25006"),
        sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into()),
        sqlx::Error::Protocol("unexpected end of stream".into()),
        sqlx::Error::WorkerCrashed,
    ];

    // Act + Assert
    for code in refused {
        assert!(rolled_back(&database(code)), "{code}");
    }
    for error in &unknown {
        assert!(!rolled_back(error), "{error:?}");
    }
}

#[test]
fn postgres_ends_a_reservation_left_idle_only_after_the_gateway_has_given_up_on_it() {
    // Arrange: the default reservation timeout, and the longest allowed.
    for timeout in [Duration::from_millis(250), Duration::from_secs(10)] {
        // Act
        let idle = idle_limit(timeout);

        // Assert: past the wait for the commit's answer and the lookup.
        assert!(idle > commit_wait(timeout) + RESOLVE_WAIT, "{timeout:?}");
    }
}
