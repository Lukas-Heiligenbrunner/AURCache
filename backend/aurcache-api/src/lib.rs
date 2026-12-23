#![recursion_limit = "256"]

mod aur;
mod auth;
pub mod backend;
mod build;
pub mod custom_file_server;
mod dump;
#[cfg(feature = "static")]
pub mod embed;
mod health;
pub mod init;
pub mod listen;
mod log;
mod package;
mod repo;
mod settings;
pub mod spa;
mod ssh;
mod stats;
pub mod tls;
pub mod ui_cache;
mod upload;
mod utils;
mod worker;
