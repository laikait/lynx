//! Functions that name the services they need as parameters:
//! `async fn show(request: Request, notes: Arc<Notes>)`.
//!
//! The services are looked up when the function is bound. The engine binds every
//! handler at boot, so a service nobody registered stops the application.

use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::{Result, Services};

/// A function with its services filled in.
pub type Bound<I, O> = Arc<dyn Fn(I) -> BoxFuture<'static, O> + Send + Sync>;

/// A function still waiting for the services. Binding it twice is harmless.
pub type Binder<I, O> = Box<dyn Fn(&Services) -> Result<Bound<I, O>> + Send + Sync>;

/// Implemented for async functions of one input followed by up to six `Arc<Service>`.
/// A closure has to write the input's type: `|_: Request| ...`.
pub trait Inject<I, O, Args>: Send + Sync + 'static {
    fn bind(function: Arc<Self>, services: &Services) -> Result<Bound<I, O>>;
}

pub fn binder<I: 'static, O: 'static, Args, F: Inject<I, O, Args>>(function: F) -> Binder<I, O> {
    let function = Arc::new(function);
    Box::new(move |services| F::bind(function.clone(), services))
}

macro_rules! inject {
    ($($service:ident),*) => {
        impl<I, O, F, Fut, $($service),*> Inject<I, O, ($($service,)*)> for F
        where
            I: 'static,
            O: 'static,
            F: Fn(I, $(Arc<$service>),*) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = O> + Send + 'static,
            $($service: Send + Sync + 'static,)*
        {
            #[allow(non_snake_case, unused_variables)]
            fn bind(function: Arc<Self>, services: &Services) -> Result<Bound<I, O>> {
                $(let $service = services.get::<$service>()?;)*
                Ok(Arc::new(move |input| Box::pin((*function)(input, $($service.clone()),*))))
            }
        }
    };
}

inject!();
inject!(A);
inject!(A, B);
inject!(A, B, C);
inject!(A, B, C, D);
inject!(A, B, C, D, E);
inject!(A, B, C, D, E, G);
