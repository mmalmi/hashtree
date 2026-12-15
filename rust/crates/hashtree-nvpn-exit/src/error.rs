use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExitError {
    #[error("invalid argument or format: {0}")]
    Invalid(String),
    #[error("mint error: {0}")]
    Mint(String),
    #[error("funding error: {0}")]
    Funding(String),
    #[error("FIPS transport error: {0}")]
    Fips(String),
    #[error("control protocol error: {0}")]
    Control(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("operation timed out: {0}")]
    Timeout(String),
    #[error("tunnel or transport closed")]
    Closed,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ExitError>;
