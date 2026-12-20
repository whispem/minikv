//! Checks keys and tokens sent by clients: neither check may panic, a token
//! must authorize its own header, and nothing else.
#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use minikv::common::{MAX_KEY_BYTES, Token, validate_key};

#[derive(Arbitrary, Debug)]
struct Input {
    key: String,
    token: String,
    header: Option<String>,
}

fuzz_target!(|input: Input| {
    if validate_key(&input.key).is_ok() {
        assert!(!input.key.is_empty() && input.key.len() <= MAX_KEY_BYTES);
        assert!(!input.key.chars().any(char::is_control));
    }

    let Ok(token) = Token::new(input.token) else {
        return;
    };
    let own = token.header_value();
    assert!(token.authorizes(Some(&own)));
    if token.authorizes(input.header.as_deref()) {
        assert_eq!(input.header.as_deref(), Some(own.as_str()));
    }
});
