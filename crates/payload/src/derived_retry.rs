use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use futures::{FutureExt, future::BoxFuture};
use parking_lot::Mutex;
use reth_optimism_node::payload::OpPayloadAttrs;
use reth_payload_builder::{
    BuildNewPayload, KeepPayloadJobAlive, PayloadId, PayloadJob, PayloadJobGenerator,
};
use reth_payload_primitives::{PayloadAttributes, PayloadBuilderError, PayloadKind};
use reth_primitives_traits::NodePrimitives;
use reth_provider::CanonStateNotification;
use tokio::{
    sync::watch,
    time::{Instant, Sleep, sleep_until},
};

use crate::signing_deadline::payload_deadline;

/// Cancels deterministic jobs explicitly, even when a caller is not awaiting getPayload.
#[derive(Clone, Debug, Default)]
pub struct DerivedPayloadControls {
    jobs: Arc<Mutex<HashMap<PayloadId, watch::Sender<bool>>>>,
}

impl DerivedPayloadControls {
    /// Returns whether an active deterministic job matched the requested ID.
    pub fn discard(&self, id: PayloadId) -> bool {
        let jobs = self.jobs.lock();
        let Some(cancelled) = jobs.get(&id) else {
            return false;
        };
        cancelled.send_replace(true);
        true
    }

    fn register(&self, id: PayloadId) -> BuildRegistration {
        let cancelled = watch::Sender::new(false);
        self.jobs.lock().insert(id, cancelled.clone());
        BuildRegistration {
            controls: self.clone(),
            id,
            cancelled,
        }
    }

    fn discard_all(&self) {
        for cancelled in self.jobs.lock().values() {
            cancelled.send_replace(true);
        }
    }
}

struct BuildRegistration {
    controls: DerivedPayloadControls,
    id: PayloadId,
    cancelled: watch::Sender<bool>,
}

impl Drop for BuildRegistration {
    fn drop(&mut self) {
        let mut jobs = self.controls.jobs.lock();
        if jobs
            .get(&self.id)
            .is_some_and(|job| job.same_channel(&self.cancelled))
        {
            jobs.remove(&self.id);
        }
    }
}

/// Keeps deterministic OP resolution with the payload service across getPayload calls.
pub struct DerivedPayloadGenerator<G> {
    inner: G,
    deadline: Duration,
    retry_interval: Duration,
    controls: DerivedPayloadControls,
}

impl<G> DerivedPayloadGenerator<G> {
    pub fn new(
        inner: G,
        deadline: Duration,
        retry_interval: Duration,
        controls: DerivedPayloadControls,
    ) -> Self {
        Self {
            inner,
            deadline,
            retry_interval: retry_interval.max(Duration::from_millis(1)),
            controls,
        }
    }
}

impl<G> PayloadJobGenerator for DerivedPayloadGenerator<G>
where
    G: PayloadJobGenerator,
    G::Job: PayloadJob<PayloadAttributes = OpPayloadAttrs> + Unpin,
    <G::Job as PayloadJob>::BuiltPayload: 'static,
{
    type Job = DerivedPayloadJob<G::Job>;

    fn new_payload_job(
        &self,
        input: BuildNewPayload<OpPayloadAttrs>,
        id: PayloadId,
    ) -> Result<Self::Job, PayloadBuilderError> {
        let until = if input.attributes.no_tx_pool == Some(true) {
            Some(Instant::from_std(payload_deadline(
                input.attributes.timestamp(),
                self.deadline,
            )?))
        } else {
            None
        };
        let mut inner = self.inner.new_payload_job(input, id)?;
        let resolution = until.map(|until| {
            let (resolve, _) = inner.resolve_kind(PayloadKind::WaitForPending);
            let registration = self.controls.register(id);
            let mut cancelled = registration.cancelled.subscribe();
            DerivedResolution {
                pending: Some(Box::pin(resolve)),
                retry: None,
                retry_interval: self.retry_interval,
                result: watch::Sender::new(None),
                deadline: Box::pin(sleep_until(until)),
                registration,
                cancelled: async move {
                    let _ = cancelled.wait_for(|cancelled| *cancelled).await;
                }
                .boxed(),
            }
        });
        Ok(DerivedPayloadJob { inner, resolution })
    }

    fn on_new_state<N: NodePrimitives>(&mut self, state: CanonStateNotification<N>) {
        if matches!(state, CanonStateNotification::Reorg { .. }) {
            self.controls.discard_all();
        }
        // A pure revert has no new tip for the inner generator to cache.
        if state.tip_checked().is_some() {
            self.inner.on_new_state(state);
        }
    }
}

type SharedResult<P> = Result<P, Arc<PayloadBuilderError>>;

struct DerivedResolution<J: PayloadJob> {
    pending: Option<Pin<Box<J::ResolvePayloadFuture>>>,
    retry: Option<Pin<Box<Sleep>>>,
    retry_interval: Duration,
    result: watch::Sender<Option<SharedResult<J::BuiltPayload>>>,
    deadline: Pin<Box<Sleep>>,
    registration: BuildRegistration,
    cancelled: BoxFuture<'static, ()>,
}

impl<J: PayloadJob> DerivedResolution<J> {
    fn best(&self) -> Result<J::BuiltPayload, PayloadBuilderError> {
        if *self.registration.cancelled.borrow() || self.deadline.is_elapsed() {
            return Err(PayloadBuilderError::MissingPayload);
        }
        self.result
            .borrow()
            .clone()
            .ok_or(PayloadBuilderError::MissingPayload)?
            .map_err(PayloadBuilderError::other)
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<J::BuiltPayload, PayloadBuilderError>>
    where
        J::BuiltPayload: 'static,
    {
        let mut result = self.result.subscribe();
        let mut cancelled = self.registration.cancelled.subscribe();
        let deadline = self.deadline.deadline();

        async move {
            let result = tokio::select! {
                biased;
                Ok(_) = cancelled.wait_for(|cancelled| *cancelled) => return Err(PayloadBuilderError::MissingPayload),
                result = result.wait_for(Option::is_some) => result.map_err(|_| PayloadBuilderError::MissingPayload)?,
            };
            if *cancelled.borrow() || Instant::now() >= deadline {
                return Err(PayloadBuilderError::MissingPayload);
            }
            result
                .clone()
                .ok_or(PayloadBuilderError::MissingPayload)?
                .map_err(PayloadBuilderError::other)
        }
        .boxed()
    }

    fn poll(
        &mut self,
        inner: &mut J,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), PayloadBuilderError>> {
        if self.cancelled.as_mut().poll(cx).is_ready() || self.deadline.as_mut().poll(cx).is_ready()
        {
            return Poll::Ready(Ok(()));
        }

        if let Some(retry) = &mut self.retry {
            std::task::ready!(retry.as_mut().poll(cx));
            self.retry = None;
            let (resolve, _) = inner.resolve_kind(PayloadKind::WaitForPending);
            self.pending = Some(Box::pin(resolve));
        }

        if let Some(pending) = &mut self.pending
            && let Poll::Ready(result) = pending.as_mut().poll(cx)
        {
            self.pending = None;
            let retry_at = Instant::now() + self.retry_interval;
            if matches!(result, Err(PayloadBuilderError::MissingPayload))
                && retry_at < self.deadline.deadline()
            {
                // Reth reports a completed attempt without a payload as MissingPayload.
                let mut retry = Box::pin(sleep_until(retry_at));
                if retry.as_mut().poll(cx).is_ready() {
                    cx.waker().wake_by_ref();
                }
                self.retry = Some(retry);
                return Poll::Pending;
            }
            let result = result.map_err(Arc::new);
            let error = result.as_ref().err().cloned();
            self.result.send_replace(Some(result));
            if let Some(error) = error {
                return Poll::Ready(Err(PayloadBuilderError::other(error)));
            }
        }

        Poll::Pending
    }
}

pub struct DerivedPayloadJob<J: PayloadJob> {
    inner: J,
    resolution: Option<DerivedResolution<J>>,
}

impl<J: PayloadJob + Unpin> Future for DerivedPayloadJob<J> {
    type Output = Result<(), PayloadBuilderError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let job = self.get_mut();
        match &mut job.resolution {
            Some(resolution) => resolution.poll(&mut job.inner, cx),
            None => job.inner.poll_unpin(cx),
        }
    }
}

impl<J: PayloadJob + Unpin> PayloadJob for DerivedPayloadJob<J>
where
    J::BuiltPayload: 'static,
{
    type PayloadAttributes = J::PayloadAttributes;
    type ResolvePayloadFuture = BoxFuture<'static, Result<J::BuiltPayload, PayloadBuilderError>>;
    type BuiltPayload = J::BuiltPayload;

    fn best_payload(&self) -> Result<Self::BuiltPayload, PayloadBuilderError> {
        match &self.resolution {
            Some(resolution) => resolution.best(),
            None => self.inner.best_payload(),
        }
    }

    fn payload_attributes(&self) -> Result<Self::PayloadAttributes, PayloadBuilderError> {
        self.inner.payload_attributes()
    }

    fn payload_timestamp(&self) -> Result<u64, PayloadBuilderError> {
        self.inner.payload_timestamp()
    }

    fn resolve_kind(
        &mut self,
        kind: PayloadKind,
    ) -> (Self::ResolvePayloadFuture, KeepPayloadJobAlive) {
        match &self.resolution {
            Some(resolution) => (resolution.subscribe(), KeepPayloadJobAlive::Yes),
            None => {
                let (future, keep) = self.inner.resolve_kind(kind);
                (future.boxed(), keep)
            }
        }
    }
}

#[cfg(test)]
mod tests;
