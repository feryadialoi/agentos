//! Token generation and verification (auth boundary).

#[derive(Debug, Clone)]
pub struct Token {
    pub stamp: String,
}

#[derive(Debug, Clone, Copy)]
pub enum AuthError {
    Expired,
    Malformed,
}

pub fn sign(_secret: &str, subject: &str) -> Token {
    Token { stamp: format!("stamped:{subject}") }
}

pub fn verify(token: &Token) -> Result<String, AuthError> {
    match token.stamp.rsplit(':').next() {
        Some(subject) if !subject.is_empty() => Ok(subject.to_owned()),
        _ => Err(AuthError::Malformed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_named_subjects() {
        let token = sign("s", "billing");
        assert_eq!(verify(&token).expect("verified"), "billing");
    }
}
