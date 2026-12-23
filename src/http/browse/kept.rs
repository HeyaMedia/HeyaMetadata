//! A few lists rank whole tables. They are computed once an hour, and a
//! visitor is served the last one while the next is computed.
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const FRESH: Duration = Duration::from_secs(3600);

pub(in crate::http) struct Kept<T>(Mutex<Option<(Instant, Arc<T>)>>);

impl<T: Send + Sync + 'static> Kept<T> {
    pub(in crate::http) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn put(&self, value: T) -> Arc<T> {
        let value = Arc::new(value);
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), value.clone()));
        value
    }

    pub(in crate::http) async fn get<E>(
        &'static self,
        compute: impl Future<Output = Result<T, E>> + Send + 'static,
    ) -> Result<Arc<T>, E>
    where
        E: std::fmt::Display + Send + 'static,
    {
        let old = {
            let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
            match slot.as_mut() {
                Some((at, value)) if at.elapsed() < FRESH => return Ok(value.clone()),
                // Only one request starts the next one.
                Some((at, value)) => {
                    *at = Instant::now();
                    Some(value.clone())
                }
                None => None,
            }
        };
        let Some(old) = old else {
            return Ok(self.put(compute.await?));
        };
        tokio::spawn(async move {
            match compute.await {
                Ok(value) => {
                    self.put(value);
                }
                Err(error) => tracing::warn!(%error, "could not refresh a list"),
            }
        });
        Ok(old)
    }
}
