pub mod admin;
pub mod github_api;
mod jwt;
mod middleware;
pub mod oauth;
mod oauth_state;
pub mod profile;
pub mod requests;
pub mod types;

pub use github_api::GitHubApiClient;
pub use jwt::JwtService;
pub use middleware::{AdminUser, AuthError, AuthUser, authenticate_request};
pub use oauth::{OAuthConfig, handle_callback, handle_login, handle_me};
pub use requests::RequestHandlerState;
pub use types::{AddMaintainerRequest, RequestMaintainerRequest, UpdateProfileRequest};
