//! API keys for `/query` (`HttpConfig::query_keys_file`).
//!
//! The file lists keys by SHA-256 hash, so it holds nothing a caller could
//! use:
//!
//! ```toml
//! required = false   # true: /query without a key gets 401
//!
//! [keys]
//! sentinel = "<sha256 hex of the key>"
//! ```
//!
//! It is read again on every request and parsed when its contents change, so
//! keys are added, revoked and required without a restart.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, header};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// Who sent a `/query` request that got past the key check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    Anonymous,
    Key(Arc<str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// An `Authorization` header without a listed key.
    Invalid,
    /// No `Authorization` header, and the list requires one.
    Required,
    /// No list has ever been read successfully.
    Unavailable,
}

pub struct QueryKeys {
    path: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The contents last read, parsed or not, so each version is parsed and
    /// reported once.
    seen: Option<Vec<u8>>,
    read_failed: bool,
    /// The last list that parsed; a broken edit leaves it in force.
    list: Option<Arc<List>>,
}

struct List {
    required: bool,
    keys: HashMap<[u8; 32], Arc<str>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListFile {
    required: bool,
    #[serde(default)]
    keys: HashMap<String, String>,
}

impl QueryKeys {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            state: Mutex::default(),
        }
    }

    pub fn check(&self, headers: &HeaderMap) -> Result<Caller, KeyError> {
        let list = self.current().ok_or(KeyError::Unavailable)?;
        let Some(value) = headers.get(header::AUTHORIZATION) else {
            return if list.required {
                Err(KeyError::Required)
            } else {
                Ok(Caller::Anonymous)
            };
        };
        let key = value
            .to_str()
            .ok()
            .and_then(|v| v.trim().split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, key)| key.trim())
            .filter(|key| !key.is_empty())
            .ok_or(KeyError::Invalid)?;
        let digest: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        list.keys
            .get(&digest)
            .cloned()
            .map(Caller::Key)
            .ok_or(KeyError::Invalid)
    }

    fn current(&self) -> Option<Arc<List>> {
        let read = std::fs::read(&self.path);
        let mut state = self.state.lock().unwrap();
        match read {
            Ok(bytes) => {
                if state.seen.as_deref() != Some(bytes.as_slice()) {
                    match parse(&bytes) {
                        Ok(list) => {
                            tracing::info!(
                                path = %self.path.display(),
                                keys = list.keys.len(),
                                required = list.required,
                                "loaded the /query API key list"
                            );
                            state.list = Some(Arc::new(list));
                        }
                        Err(error) => tracing::error!(
                            path = %self.path.display(),
                            %error,
                            previous_list_kept = state.list.is_some(),
                            "the /query API key list has a mistake; it was not loaded"
                        ),
                    }
                    state.seen = Some(bytes);
                }
                state.read_failed = false;
            }
            Err(error) => {
                if !state.read_failed {
                    tracing::error!(
                        path = %self.path.display(),
                        %error,
                        previous_list_kept = state.list.is_some(),
                        "cannot read the /query API key list"
                    );
                    state.read_failed = true;
                    state.seen = None;
                }
            }
        }
        state.list.clone()
    }
}

/// Error texts give a line number and the kind of mistake, never a name or a
/// value: a key pasted into the wrong place must not end up in the logs,
/// which more people can read than the file.
fn parse(bytes: &[u8]) -> Result<List, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
    let file: ListFile = toml::from_str(text).map_err(|e| {
        let at = match e.span() {
            Some(span) => {
                let before = &text.as_bytes()[..span.start.min(text.len())];
                format!("line {}: ", before.split(|&b| b == b'\n').count())
            }
            None => String::new(),
        };
        format!(
            "{at}not a valid list (syntax, unknown field or wrong type); expected \
             `required = true|false` and a [keys] table of name = \"<sha256 hex>\""
        )
    })?;
    let mut keys = HashMap::with_capacity(file.keys.len());
    let mut lines = HashMap::with_capacity(file.keys.len());
    for (name, hash) in file.keys {
        let at = entry_line(text, &name)
            .map_or_else(|| "an entry in [keys]".to_string(), |n| format!("line {n}"));
        if !valid_name(&name) {
            return Err(format!(
                "{at}: a name must be 1-64 letters, digits, '_', '-' or '.'"
            ));
        }
        let digest = decode_hash(&hash).ok_or_else(|| {
            format!("{at}: the value must be the key's SHA-256 hash, 64 hex characters")
        })?;
        if let Some(other) = lines.insert(digest, at.clone()) {
            return Err(format!("{other} and {at} have the same hash"));
        }
        keys.insert(digest, Arc::<str>::from(name.as_str()));
    }
    Ok(List {
        required: file.required,
        keys,
    })
}

/// The line that defines `name` (bare or quoted), for error messages.
fn entry_line(text: &str, name: &str) -> Option<usize> {
    let quoted = [format!("\"{name}\""), format!("'{name}'")];
    text.lines()
        .position(|line| {
            let line = line.trim_start();
            [name, quoted[0].as_str(), quoted[1].as_str()]
                .iter()
                .any(|form| {
                    line.strip_prefix(form)
                        .is_some_and(|rest| rest.trim_start().starts_with('='))
                })
        })
        .map(|i| i + 1)
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn decode_hash(hash: &str) -> Option<[u8; 32]> {
    let mut digest = [0u8; 32];
    hex::decode_to_slice(hash, &mut digest).ok()?;
    Some(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_errors_do_not_echo_values() {
        let secret = "tidx_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let hash = "ab".repeat(32);
        for text in [
            format!("required = false\n[keys]\nsentinel = \"{secret}\"\n"),
            format!("required = false\n[keys]\nsentinel = {secret}\n"),
            format!("required = false\n[keys]\nsentinel = \"{secret}\n"),
            format!("{secret}\n"),
            // The key pasted as a name, at top level, or as `required`.
            format!("required = false\n[keys]\n{secret} = \"{hash}\"\n"),
            format!("required = false\n{secret} = \"{hash}\"\n[keys]\n"),
            format!("required = \"{secret}\"\n[keys]\n"),
            format!("required = false\n[keys]\n\"{secret}\" = \"{hash}\"\n"),
            format!("required = false\n[keys]\nsentinel = \"{hash}\"\n{secret} = \"{hash}\"\n"),
        ] {
            let error = parse(text.as_bytes()).err().expect("refused");
            assert!(!error.contains("0123456789"), "{text:?}: {error}");
        }
    }

    #[test]
    fn parse_errors_name_the_line() {
        let hash = "ab".repeat(32);
        let cases = [
            (
                "required = false\n[keys]\nsentinel = nope\n".to_string(),
                "line 3",
            ),
            (
                format!("required = false\n[keys]\n\nbad! = \"{hash}\"\n"),
                "line 4",
            ),
            (
                format!("required = false\n[keys]\nok = \"{hash}\"\nshort = \"abc\"\n"),
                "line 4",
            ),
            (
                format!("required = false\n[keys]\na = \"{hash}\"\n\"b\" = \"{hash}\"\n"),
                "same hash",
            ),
        ];
        for (text, want) in cases {
            let error = parse(text.as_bytes()).err().unwrap();
            assert!(error.contains(want), "{text:?}: {error}");
        }
    }
}
