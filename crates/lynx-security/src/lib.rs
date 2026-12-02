//! Protections applied to requests. So far: CSRF.

mod csrf;

pub use csrf::{CSRF_FIELD, Csrf, CsrfExempt, generate_key};
