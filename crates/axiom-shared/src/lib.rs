pub mod dtos;
pub mod mermaid;
pub mod models;
pub mod outbound_format;
pub mod projects;
pub mod prompts;
pub mod text;

pub use dtos::*;
pub use models::*;
pub use outbound_format::*;
pub use projects::*;
pub use prompts::*;
pub use text::*;

pub const APP_NAME: &str = "Axiom";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const APP_LICENSE: &str = "Apache-2.0";
pub const APP_LICENSE_NAME: &str = "Apache License 2.0";
pub const APP_LICENSE_URL: &str = "https://www.apache.org/licenses/LICENSE-2.0";
pub const APP_COPYRIGHT: &str = "Copyright © 2026 Yigit Erzin";
pub const APP_REPOSITORY_URL: &str = "https://github.com/ygeRR/axiom";

pub fn app_version_tag() -> String {
    format!("v{}", APP_VERSION.trim_start_matches('v'))
}
