//! A bridge between Wyvrn communities and Discord servers: a bot member of each
//! community it is in (bot-commands/1.0, with an admin page) and a Discord bot,
//! posting what is said in a paired channel on either side in the other.

pub mod bridge;
pub mod config;
pub mod discord;
pub mod events;
pub mod files;
pub mod gateway;
pub mod pages;
pub mod server;
pub mod store;
