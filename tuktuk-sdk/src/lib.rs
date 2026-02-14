pub mod client;
pub mod clock;
pub mod compiled_transaction;
pub mod error;
pub mod instruction;
pub mod pubsub_client;
pub mod tuktuk;
pub mod watcher;

pub use tuktuk_program;

pub mod prelude {
    pub use anchor_lang::{AccountDeserialize, InstructionData, ToAccountMetas};
    pub use solana_sdk::pubkey::Pubkey;

    pub use crate::{
        client::{GetAccount, GetAnchorAccount},
        clock, tuktuk, watcher,
    };
}
