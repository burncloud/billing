#![forbid(unsafe_code)]
//! 计费钱包的内存参考实现与契约测试套件，仅用于测试，不作生产存储。

mod contract;
mod wallet;

pub use contract::{run_wallet_contract, sample_basis, DriveWallet, PollReady, WalletContract};
pub use wallet::{ManualClock, MemoryWallet};
