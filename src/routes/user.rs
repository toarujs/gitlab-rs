use axum::{
    body::Body,
    extract::{Request, State},
    http::Method,
    response::{IntoResponse, Response},
};
use crate::proxy;

pub async fn handle_current_user(
    State(state): State<crate::state::AppState>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::GET {
        match crate::hotpath::user::accelerate(&state, &req).await {
            crate::hotpath::projects::AccelResult::Hit(resp) => {
                return crate::hotpath::finalize_response(&state, req, resp).await
            }
            crate::hotpath::projects::AccelResult::Fallback { reason, error } => {
                tracing::warn!(
                    path_template = %crate::hotpath::CURRENT_USER_PATH_TEMPLATE,
                    reason = %reason,
                    error = error,
                    "Current user accelerate fallback to Puma"
                );
            }
        }
    }
    match proxy::proxy_handler(State(state), req).await {
        Ok(resp) => resp,
        Err(status) => (status, "").into_response(),
    }
}
