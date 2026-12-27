pub mod app;
pub mod auth;
pub mod author;
pub mod config;
pub mod discord;
pub mod official;
pub mod package;
pub mod policy;
pub mod registry;
pub mod runtime;
pub mod services;
pub mod settings;
pub mod storage;
mod wav;
pub mod web;

pub use app::App;
pub use runtime::{Argument, Command};

pub enum Reply {
    Text(String),
    Attachments(Vec<services::Attachment>),
    Buttons {
        content: String,
        buttons: Vec<app::Control>,
    },
    Form {
        custom_id: String,
        title: String,
        fields: Vec<Argument>,
    },
}
