pub const APP_NAME: &str = "Agent Neo";
pub const CODE_NAME: &str = "agent-neo";
pub const ALIAS_NAME: &str = "neo";
pub const VERSION: &str = "0.11.0";

pub fn version_string() -> String {
    format!("{APP_NAME} ({CODE_NAME}) {VERSION}")
}
