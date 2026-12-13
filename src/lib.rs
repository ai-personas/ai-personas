#![recursion_limit = "256"]
//! AI Personas Rust implementation. See deployment limitations before use.
mod phase_timing;
mod schema_diagnostics;
mod shared_values;
pub mod auth;
pub mod colab_cli;
pub mod computation;
pub mod document_print;
pub mod http_fetch;
pub mod host_command;
pub mod files;
pub mod library_folders;
pub mod local_llm;
pub mod persona_model;
pub mod pdf_preview;
pub mod platform;
pub mod neural;
pub mod process_control;
pub mod provider;
pub mod store;
pub mod vector_preview;

