mod console;
mod health;
pub(crate) use console::admin_authorized;
mod router;
mod state;

pub use router::run_http;
pub(crate) use state::app_state;
pub use state::AppState;

#[cfg(test)]
pub(crate) use router::build_router;
