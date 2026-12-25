//! On Linux the package manager keeps Ledge up to date.

pub enum Outcome {
    Current,
    Installed(String),
}

pub fn finish() {}

pub fn automatic(_: bool) -> Option<Result<Outcome, String>> {
    None
}

pub fn check_now() -> Result<Outcome, String> {
    Err("Your system's package manager keeps Ledge up to date.".into())
}
