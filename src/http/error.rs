use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
pub use heya_metadata_api::Problem;

pub struct ApiError(StatusCode, Problem);

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str) -> Self {
        Self(status, Problem { code: code.into() })
    }

    /// The status and code, for an answer that holds several.
    pub fn parts(&self) -> (StatusCode, &str) {
        (self.0, &self.1.code)
    }

    pub fn unavailable(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "service unavailable");
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.0, Json(self.1)).into_response();
        if self.0 == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                "www-authenticate",
                axum::http::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

// Routes declare the status codes they can return.
impl aide::OperationOutput for ApiError {
    type Inner = Problem;
}
