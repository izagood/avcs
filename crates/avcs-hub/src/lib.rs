//! The client of an AVCS hub: signed requests, and getting objects from a hub and sending them to
//! it.
//!
//! What a hub sends is checked before it is stored, and how much of it is read has a limit. The
//! reference is `src/hub/hubClient.ts`; `test/cross/hub.test.ts` compares the two.

mod auth;
mod client;
mod error;
mod oids;
mod pull;
mod push;

pub use auth::{Signer, token_from_env};
pub use client::{Address, Hub, Retry};
pub use error::HubError;
pub use pull::{PullOptions, Pulled};
pub use push::{PushOptions, Pushed, Refused};
