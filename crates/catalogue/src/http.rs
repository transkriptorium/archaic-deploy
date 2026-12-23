//! What every source asked over HTTP has in common.

/// The most that is read of one answer that is no file: lists and descriptions are some KiB.
const MAX_ANSWER: usize = 4 << 20;

/// A user and a password, never shown.
#[derive(Clone)]
pub struct Account {
    pub(crate) user: String,
    pub(crate) password: String,
}

impl Account {
    pub fn new(user: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            password: password.into(),
        }
    }
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Account(..)")
    }
}

/// What stands for an account in a header, never shown.
#[derive(Clone)]
pub struct Token(pub(crate) String);

impl Token {
    pub fn new(t: impl Into<String>) -> Self {
        Self(t.into())
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(..)")
    }
}

/// Why there is no whole answer.
pub(crate) enum Cut {
    TooBig,
    Gone(String),
}

/// An error's text without the address, whose query can hold more than should be shown.
pub(crate) fn text(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

/// The whole body, or none of one beyond `MAX_ANSWER`.
pub(crate) async fn body(mut r: reqwest::Response) -> Result<Vec<u8>, Cut> {
    let mut all = Vec::new();
    while let Some(c) = r.chunk().await.map_err(|e| Cut::Gone(text(e)))? {
        if all.len() + c.len() > MAX_ANSWER {
            return Err(Cut::TooBig);
        }
        all.extend_from_slice(&c);
    }
    Ok(all)
}
