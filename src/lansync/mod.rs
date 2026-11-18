//! Anki 局域网同步 v2（docs/lan-sync/SPEC-v2.md）的 Rust 实现，与 anki-qt 的
//! `lansync*`、anki-desktop 的 `lan_sync`（Python）和安卓端互通。
//! 协议核心由 tests/lansync_vectors.rs 拿 vectors.json 逐字节对账；
//! 网络层与节点调度对齐 anki-qt B20/B21/B22 的事件驱动语义。

pub mod client;
pub mod crypto;
pub mod discovery;
pub mod node;
pub mod pairing;
pub mod paircodes;
pub mod server;
pub mod store;
