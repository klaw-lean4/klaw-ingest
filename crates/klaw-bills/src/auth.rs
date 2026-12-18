use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const ENV_ASSEMBLY_KEY: &str = "KLAW_ASSEMBLY_KEY";
pub const ENV_ASSEMBLY_KEY_FILE: &str = "KLAW_ASSEMBLY_KEY_FILE";
const REDACTED_DISPLAY: &str = "AssemblyApiKey([REDACTED])";

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("Open Assembly API key not found: set {ENV_ASSEMBLY_KEY}, pass --key-file <PATH>, or set {ENV_ASSEMBLY_KEY_FILE}")]
    MissingKey,
    #[error("Open Assembly API key is empty after trimming whitespace")]
    EmptyKey,
    #[error("failed to read Open Assembly API key file at {path}: {source}")]
    ReadKeyFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Redacted wrapper for the Open Assembly API key.
///
/// Never exposes the raw secret in `Debug` or `Display` output.
#[derive(Clone, PartialEq, Eq)]
pub struct AssemblyApiKey(String);

impl fmt::Debug for AssemblyApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_DISPLAY)
    }
}

impl fmt::Display for AssemblyApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_DISPLAY)
    }
}

impl AssemblyApiKey {
    /// Constructs a validated key from a raw string, trimming trailing `\r\n` and whitespace.
    pub fn from_raw(raw: impl AsRef<str>) -> Result<Self, AuthError> {
        let trimmed = raw.as_ref().trim_matches(|c| c == '\r' || c == '\n' || c == ' ' || c == '\t');
        if trimmed.is_empty() {
            return Err(AuthError::EmptyKey);
        }
        Ok(Self(trimmed.to_string()))
    }

    /// Loads the API key following the documented precedence:
    /// 1. `KLAW_ASSEMBLY_KEY` environment variable
    /// 2. `--key-file <PATH>` argument
    /// 3. `KLAW_ASSEMBLY_KEY_FILE` environment variable
    pub fn load(key_file: Option<&Path>) -> Result<Self, AuthError> {
        Self::load_with_env(
            key_file,
            std::env::var(ENV_ASSEMBLY_KEY).ok().as_deref(),
            std::env::var(ENV_ASSEMBLY_KEY_FILE).ok().as_deref(),
        )
    }

    /// Deterministic loader accepting explicit env values for testing without mutating process env.
    pub fn load_with_env(
        key_file: Option<&Path>,
        env_key: Option<&str>,
        env_key_file: Option<&str>,
    ) -> Result<Self, AuthError> {
        if let Some(raw) = env_key {
            return Self::from_raw(raw);
        }

        let resolved_path: Option<PathBuf> = key_file
            .map(Path::to_path_buf)
            .or_else(|| env_key_file.filter(|s| !s.trim().is_empty()).map(PathBuf::from));

        if let Some(path) = resolved_path {
            let content = fs::read_to_string(&path).map_err(|source| AuthError::ReadKeyFile {
                path: path.clone(),
                source,
            })?;
            return Self::from_raw(content);
        }

        Err(AuthError::MissingKey)
    }

    /// Exposes the raw key strictly for outbound HTTP query construction inside this crate.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// Replaces any literal occurrence of the secret key in `text` with `[REDACTED]`.
    pub fn redact_text(&self, text: &str) -> String {
        if self.0.is_empty() {
            text.to_string()
        } else {
            text.replace(&self.0, "[REDACTED]")
        }
    }
}
