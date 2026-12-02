/// Hides a value so that only this application can read it, bound to a purpose:
/// a token made for one purpose does not open as another.
pub trait Cipher: Send + Sync {
    fn seal(&self, value: &str, purpose: &str) -> crate::Result<String>;

    /// `None` for anything wrong with the token.
    fn open(&self, token: &str, purpose: &str) -> Option<String>;
}
