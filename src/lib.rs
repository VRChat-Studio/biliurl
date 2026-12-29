pub mod assets;
pub mod auth;
pub mod bili;
pub mod config;
pub mod danmaku;
pub mod db;
pub mod lyrics;
pub mod ncm;
pub mod routes;
pub mod state;
pub mod video;
pub mod vrc_room;

use std::sync::Arc;

use axum::Router;

use crate::state::AppState;

/// Build the full Axum application router for production or integration tests.
pub fn build_app(state: Arc<AppState>) -> Router {
    routes::build_router(state)
}
