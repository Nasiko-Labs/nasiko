pub mod agent_secrets;
pub mod discovered;
pub mod external;
pub mod external_auth;
pub mod external_connect;
pub mod external_sync;
pub mod import;
pub mod models;
pub mod routes;
pub mod skills;

use axum::Router;

use crate::state::AppState;

pub fn router() -> Router<AppState> {
    routes::router()
        .merge(agent_secrets::router())
        .merge(discovered::router())
        .merge(external::router())
        .merge(external_connect::router())
        .merge(external_sync::router())
        .merge(external_auth::router())
        .nest("/import", import::router())
}
