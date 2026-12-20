//! The token that every HTTP request to a coordinator carries, except the
//! health checks: `Authorization: Bearer <token>`. The clients and the volume
//! heartbeats share it.

use crate::common::{Error, Result};

/// Shortest token accepted, so that a token cannot be guessed by trying.
pub const MIN_TOKEN_LEN: usize = 16;

#[derive(Clone)]
pub struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(..)")
    }
}

impl Token {
    pub fn new(token: impl Into<String>) -> Result<Self> {
        let token = token.into();
        if token.len() < MIN_TOKEN_LEN {
            return Err(Error::InvalidConfig(format!(
                "the token has {} characters; it needs at least {}",
                token.len(),
                MIN_TOKEN_LEN
            )));
        }
        if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Error::InvalidConfig(
                "the token contains a space or a control character".into(),
            ));
        }
        Ok(Self(token))
    }

    /// The value of the `Authorization` header that carries this token.
    pub fn header_value(&self) -> String {
        format!("Bearer {}", self.0)
    }

    /// Whether an `Authorization` header carries this token. The comparison
    /// takes the same time wherever the first difference is, so that the
    /// answer time does not reveal how much of a guess was right.
    pub fn authorizes(&self, authorization: Option<&str>) -> bool {
        let Some(given) = authorization.and_then(|value| value.strip_prefix("Bearer ")) else {
            return false;
        };
        let (given, expected) = (given.as_bytes(), self.0.as_bytes());
        if given.len() != expected.len() {
            return false;
        }
        given
            .iter()
            .zip(expected)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_bearer_token_authorizes() {
        let token = Token::new("0123456789abcdef").unwrap();
        assert!(token.authorizes(Some("Bearer 0123456789abcdef")));
        assert!(!token.authorizes(Some("Bearer 0123456789abcdeF")));
        assert!(!token.authorizes(Some("Bearer 0123456789abcde")));
        assert!(!token.authorizes(Some("0123456789abcdef")));
        assert!(!token.authorizes(Some("Basic 0123456789abcdef")));
        assert!(!token.authorizes(None));
    }

    #[test]
    fn short_or_blank_tokens_are_refused() {
        assert!(Token::new("short").is_err());
        assert!(Token::new("0123456789 abcdef").is_err());
    }
}
