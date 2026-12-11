//! What a job is, and the code a module gives to run it.

use std::any::TypeId;
use std::sync::Arc;

use lynx_core::{Binder, Bound, Error, Inject, Result, binder};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Work that can be put off. The value is the data, which is what gets stored,
/// so keep it small: an id rather than the row, which may have changed by the
/// time the job runs. A module says what to do with it with `m.job(handler)`.
///
/// ```ignore
/// #[derive(Serialize, Deserialize)]
/// struct Welcome { customer: i64 }
///
/// impl Job for Welcome {
///     const NAME: &'static str = "shop.welcome";
/// }
///
/// m.job(|job: Welcome, customers: Arc<Customers>| async move { customers.welcome(job.customer).await });
/// queue.push(&request.ctx, &Welcome { customer: 7 }).await?;
/// ```
///
/// A job may run twice, if a worker dies part way: make that harmless.
pub trait Job: Serialize + DeserializeOwned + Send + 'static {
    /// How it is stored. Unique in the application, and renaming it strands the
    /// jobs already waiting.
    const NAME: &'static str;
    /// Which queue it waits on. A worker takes from one.
    const QUEUE: &'static str = "default";

    /// Refuses a job that could never run, where it is pushed.
    fn check(&self) -> Result<()> {
        Ok(())
    }
}

// The stored data in, the handler's outcome out.
pub(crate) type Run = Bound<String, Result<()>>;

/// A job's handler, waiting for its services. Made by `ModuleContext::job`.
pub struct Handler {
    pub(crate) name: &'static str,
    pub(crate) queue: &'static str,
    pub(crate) module: &'static str,
    pub(crate) kind: TypeId,
    pub(crate) tries: Option<u32>,
    pub(crate) bind: Binder<String, Result<()>>,
}

impl Handler {
    /// How many times this job is tried, in place of `queue.tries`: 1 to 1000.
    #[must_use]
    pub fn tries(mut self, tries: u32) -> Self {
        self.tries = Some(tries.clamp(1, 1000));
        self
    }

    pub fn new<J: Job, Args>(module: &'static str, handler: impl Inject<J, Result<()>, Args>) -> Self {
        let typed = binder::<J, _, _, _>(handler);
        Self {
            name: J::NAME,
            queue: J::QUEUE,
            module,
            kind: TypeId::of::<J>(),
            tries: None,
            bind: Box::new(move |services| {
                let run = typed(services)?;
                let from_text: Run = Arc::new(move |data: String| match serde_json::from_str::<J>(&data) {
                    Ok(job) => run(job),
                    // What serde says can quote the data, which may be private.
                    Err(_) => Box::pin(async { Err(Error::internal("its data does not fit the job any more")) }),
                });
                Ok(from_text)
            }),
        }
    }
}
