use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("time: {0}")]
    Time(#[from] time::error::Format),
    #[error("schema: {0}")]
    Schema(String),
    #[error("state: {0}")]
    State(String),
    #[error("runner: {0}")]
    Runner(String),
}

pub type Result<T> = std::result::Result<T, Error>;
