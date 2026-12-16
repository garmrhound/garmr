//! Callouts (milestone 5c): operator code run as an HTTP service, called
//! once per request in the `garmr-callout/v1` format
//! (`docs/callouts.md`, ADR 0005). Task 3 builds the client in parts;
//! nothing here is wired into requests yet.
//!
//! - [`projection`]: the request body Garmr sends, built field by field
//!   from what Garmr already holds and filtered by the entry's grants.
//! - [`answer`]: how an answer is read (allow, deny, a malformed denial,
//!   or a failure), held to the published fixtures.
//! - [`client`]: one entry's HTTP client: the call, its timeout and the
//!   bounded read.
//! - [`signing`]: the `garmr-signature` header.
//! - [`messages`]: the message text a `read_prompt` entry receives, read
//!   from the client's body in either format.
//! - [`policy`]: the `policy` slot's run over its entries, in order, the
//!   first denial ending it; it decides, the kernel acts.

pub mod answer;
pub mod client;
pub mod messages;
pub mod policy;
pub mod projection;
pub mod signing;

pub use projection::{
    Endpoint, Grants, MAX_PROJECTION_BYTES, MessageText, Messages, Projection, ProjectionTooLarge,
    RequestView, Role, Target,
};
