//! An in-process agent hub with replayable protocol state.
//!
//! `send` appends and delivers an envelope. Calling an agent is explicit
//! (`ask`, `exchange`, `step`, or bounded `run`), so broadcasting a message
//! cannot accidentally start a chain of model calls.
//!
//! ```
//! # use ag2_network::*;
//! # #[tokio::main]
//! # async fn main() -> Result<()> {
//! let hub = Hub::new();
//! hub.register_passive("customer").await?;
//! hub.register("expert", |turn| async move {
//!     Ok(Reply::text(format!("Reviewed {}", turn.input)))
//! }).await?;
//! let channel: Channel<Consulting> = hub.open(Consulting, ["customer", "expert"]).await?;
//! assert_eq!(channel.ask("spec").await?, "Reviewed spec");
//! assert_eq!(channel.info().await.state, ChannelState::Closed);
//! # Ok(())
//! # }
//! ```
//!
//! Hub and channel handles are trusted application capabilities. They can act
//! for any participant and inspect the full audit log. Give handlers their
//! filtered [Turn], not a hub handle, when isolating participant views.

mod channel;
mod hub;
mod model;
mod protocol;
mod wal;
mod workflow;

pub use channel::{Channel, DynChannel};
pub use hub::Hub;
pub use model::*;
pub use protocol::*;
pub use wal::{FileWal, MemoryWal, Wal};
pub use workflow::*;
