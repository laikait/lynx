//! Argon2id password hashes, computed off the async workers.

use std::sync::Arc;

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use lynx_core::{Error, Result};
use tokio::sync::Semaphore;

/// The password service. The only place a password is hashed or compared.
pub struct Passwords {
    // One hash takes about 19 MiB and a whole core, so only so many run at once.
    slots: Arc<Semaphore>,
}

impl Default for Passwords {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            slots: Arc::new(Semaphore::new(cores)),
        }
    }
}

impl Passwords {
    /// A new hash, as a PHC string that records how it was made.
    pub async fn hash(&self, password: &str) -> Result<String> {
        let password = password.to_owned();
        self.blocking(move || hash(&password)).await?
    }

    /// With no hash the answer is no, after as much work as a real comparison,
    /// so that timing does not tell which accounts exist.
    pub async fn verify(&self, password: &str, stored: Option<&str>) -> Result<bool> {
        let password = password.to_owned();
        let stored = stored.filter(|s| !s.is_empty()).map(str::to_owned);
        self.blocking(move || match stored {
            Some(stored) => Ok(PasswordHash::new(&stored)
                .is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())),
            None => hash(&password).map(|_| false),
        })
        .await?
    }

    /// Whether `stored` was made in a way other than `hash` now uses.
    pub fn needs_rehash(&self, stored: &str) -> bool {
        let Ok(parsed) = PasswordHash::new(stored) else {
            return true;
        };
        let wanted = Params::default();
        parsed.algorithm != Algorithm::default().ident()
            || parsed.version != Some(Version::default().into())
            || !Params::try_from(&parsed).is_ok_and(|p| {
                (p.m_cost(), p.t_cost(), p.p_cost()) == (wanted.m_cost(), wanted.t_cost(), wanted.p_cost())
            })
    }

    async fn blocking<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
        let permit = self.slots.clone().acquire_owned().await.map_err(Error::internal)?;
        let task = tokio::task::spawn_blocking(move || {
            // Held by the work, so a cancelled request does not free it early.
            let _permit = permit;
            work()
        });
        task.await.map_err(Error::internal)
    }
}

fn hash(password: &str) -> Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(Error::internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hashes_are_salted_argon2id_and_old_settings_are_noticed() {
        let passwords = Passwords::default();
        let first = passwords.hash("correct horse").await.unwrap();
        let second = passwords.hash("correct horse").await.unwrap();

        assert!(first.starts_with("$argon2id$v=19$"), "{first}");
        assert_ne!(first, second);
        assert!(passwords.verify("correct horse", Some(&first)).await.unwrap());
        assert!(!passwords.verify("wrong horse", Some(&first)).await.unwrap());
        assert!(!passwords.verify("correct horse", None).await.unwrap());
        assert!(!passwords.verify("correct horse", Some("not a hash")).await.unwrap());
        assert!(!passwords.needs_rehash(&first));

        let weaker = Params::new(1024, 1, 1, None).unwrap();
        let old = Argon2::new(Algorithm::Argon2id, Version::V0x13, weaker)
            .hash_password(b"correct horse")
            .unwrap()
            .to_string();
        assert!(passwords.verify("correct horse", Some(&old)).await.unwrap());
        assert!(passwords.needs_rehash(&old));
    }
}
