pub mod app;
pub mod auth;
pub mod author;
pub mod config;
pub mod discord;
pub mod official;
pub mod package;
pub mod policy;
pub mod registry;
pub mod resources;
pub mod runtime;
pub mod services;
pub mod settings;
pub mod storage;
mod wav;
pub mod web;

pub use app::App;
pub use runtime::{Argument, Command};

use twilight_model::channel::message::Embed;

/// Text preview used by local command runners.
pub fn embed_text(embed: &Embed) -> String {
    let mut lines = Vec::new();
    lines.extend(embed.title.iter().cloned());
    lines.extend(embed.description.iter().cloned());
    lines.extend(
        embed
            .fields
            .iter()
            .map(|f| format!("{}　{}", f.name, f.value)),
    );
    lines.join("\n")
}

pub enum Reply {
    Embed {
        embed: Box<Embed>,
        buttons: Vec<app::Control>,
    },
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
