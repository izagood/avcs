//! The client of an AVCS hub: signed requests, and getting objects from a hub and sending them to
//! it.
//!
//! What a hub sends is checked before it is stored, and how much of it is read has a limit. The
//! reference is `src/hub/hubClient.ts`; `test/cross/hub.test.ts` compares the two.

mod answer;
mod auth;
mod client;
mod error;
mod events;
mod heads;
mod integrate;
mod oids;
mod origin;
mod pull;
mod push;
mod said;

pub use auth::{Signer, token_from_env};
pub use client::{Address, Hub, Retry, Withheld};
pub use error::HubError;
pub use events::News;
pub use integrate::{Submission, lacking};
pub use origin::{Origin, token_origin_from_env};
pub use pull::{Copied, PullOptions, Pulled, apply_due, pull_from_store};
pub use push::{PushOptions, Pushed, Refused};
pub use said::HubText;
