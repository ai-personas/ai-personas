#![recursion_limit = "256"]
//! AI Personas runtime library: persona workspaces, providers, storage, and secret hygiene.
mod schema_diagnostics;
pub mod auth;
pub mod colab_cli;
pub mod computation;
pub mod document_print;
pub mod http_fetch;
pub mod host_command;
pub mod fabric;
pub mod files;
pub mod library_folders;
pub mod local_llm;
pub mod persona_model;
pub mod pdf_preview;
pub mod platform;
pub mod neural;
pub mod process_control;
pub mod protocol;
pub mod provider;
pub mod secret_hygiene;
pub mod store;
pub mod vector_preview;

