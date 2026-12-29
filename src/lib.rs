pub mod apps;
pub mod audio;
pub mod brain;
pub mod config;
pub mod core;
pub mod llm;
pub mod runtime;
pub mod server;
pub mod stt;
pub mod update;
pub mod voice;

pub use apps::{
    AppMatch, InstalledApp, find_best_app, find_matching_apps, find_matching_apps_with_confidence,
    launch_installed_app, list_installed_apps,
};
pub use brain::{ActionSummary, AgentAction, Brain, BrainError, TurnResult};
pub use llm::{LlmClient, LlmError};
pub use server::{LOCAL_MODEL_ID, LlamaServer, ServerError, llama_server_available};
