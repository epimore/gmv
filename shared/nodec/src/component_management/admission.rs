use super::*;
use base::futures::future::BoxFuture;
use std::{
    future::Future,
    task::{Context, Poll},
};
use tonic::codegen::http;
use tower::{Layer, Service};

/// HTTP/RPC admission is shared, while resource ownership stays with each component.
#[derive(Clone)]
pub struct RequestDrain {
    gate: AdmissionBarrier,
    health: ComponentRuntimeHealth,
    idle: Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
}

impl RequestDrain {
    pub fn new<F: Future<Output = bool> + Send + 'static>(
        idle: impl Fn() -> F + Send + Sync + 'static,
    ) -> Self {
        Self {
            gate: AdmissionBarrier::default(),
            health: ComponentRuntimeHealth::default(),
            idle: Arc::new(move || Box::pin(idle())),
        }
    }
    pub fn register_critical(&self) -> CriticalRuntimeGuard {
        self.health.register_critical()
    }
    pub fn mark_ready(&self) {
        self.health.mark_ready();
    }
}

#[async_trait]
impl ComponentDrainBehavior for RequestDrain {
    fn supported(&self) -> bool {
        true
    }
    fn probe_snapshot(&self) -> ComponentProbeSnapshot {
        self.health.snapshot(self.gate.is_accepting())
    }
    fn close_admission(&self) {
        self.gate.close();
    }
    async fn reopen_admission(&self) -> Result<(), &'static str> {
        self.gate.reopen();
        Ok(())
    }
    fn in_flight_admissions(&self) -> usize {
        self.gate.in_flight()
    }
    async fn wait_for_admissions(&self) {
        self.gate.wait_for_zero().await;
    }
    async fn is_drained(&self) -> bool {
        !self.gate.is_accepting() && self.gate.in_flight() == 0 && (self.idle)().await
    }
    async fn drain_owned_resources(&self, cancel: CancellationToken) -> Result<(), &'static str> {
        base::tokio::select! {
            _=cancel.cancelled()=>Err("component_drain_cancelled"),
            idle=(self.idle)()=>if idle{Ok(())}else{Err("component_resources_busy")}
        }
    }
}

#[derive(Clone)]
pub struct Admitted<S> {
    inner: S,
    gate: AdmissionBarrier,
}
impl<S> Layer<S> for RequestDrain {
    type Service = Admitted<S>;
    fn layer(&self, inner: S) -> Self::Service {
        Admitted {
            inner,
            gate: self.gate.clone(),
        }
    }
}
impl<S, R, B> Service<R> for Admitted<S>
where
    S: Service<R, Response = http::Response<B>>,
    S::Future: Send + 'static,
    B: Default + 'static,
    S::Error: 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, req: R) -> Self::Future {
        let Some(permit) = self.gate.acquire() else {
            return Box::pin(async {
                let mut response = http::Response::default();
                *response.status_mut() = http::StatusCode::SERVICE_UNAVAILABLE;
                Ok(response)
            });
        };
        let future = self.inner.call(req);
        Box::pin(async move {
            let _permit = permit;
            future.await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;
    #[base::tokio::test]
    async fn draining_blocks_new_requests_until_owner_resumes() {
        let idle = Arc::new(AtomicBool::new(false));
        let observed = idle.clone();
        let gate = RequestDrain::new(move || std::future::ready(observed.load(Ordering::Acquire)));
        let runtime = gate.register_critical();
        gate.mark_ready();
        assert_eq!(
            gate.probe_snapshot().readiness,
            ComponentReadinessState::Ready
        );
        let mut service = gate.layer(tower::service_fn(|()| async {
            Ok::<_, std::convert::Infallible>(http::Response::new(()))
        }));
        let pending = service.call(());
        gate.close_admission();
        assert_eq!(gate.in_flight_admissions(), 1);
        assert_eq!(
            service.clone().oneshot(()).await.unwrap().status(),
            http::StatusCode::SERVICE_UNAVAILABLE
        );
        pending.await.unwrap();
        gate.wait_for_admissions().await;
        assert!(!gate.is_drained().await);
        idle.store(true, Ordering::Release);
        assert!(gate.is_drained().await);
        gate.reopen_admission().await.unwrap();
        assert!(service.oneshot(()).await.unwrap().status().is_success());
        drop(runtime);
        assert_ne!(
            gate.probe_snapshot().readiness,
            ComponentReadinessState::Ready
        );
    }
}
