use color_eyre::eyre::eyre;
use std::borrow::Borrow;
use std::fmt::Display;

#[derive(Debug, Clone)]
pub struct GitLog {
    pub message: String,
    pub sha: String,
}

impl Display for GitLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.sha, self.message)
    }
}

impl TryFrom<&str> for GitLog {
    type Error = color_eyre::Report;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        let (_, sha) = value
            .rsplit_once(' ')
            .ok_or_else(|| eyre!("Invalid git log format"))?;
        Ok(Self {
            message: value.to_string(),
            sha: sha.to_string(),
        })
    }
}

impl Borrow<str> for GitLog {
    fn borrow(&self) -> &str {
        &self.message
    }
}
