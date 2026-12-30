use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use reqwest::Client;

use crate::config::BackendConfig;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) backends: Arc<Vec<Arc<Backend>>>,
    pub(crate) client: Client,
    pub(crate) health_check_interval: std::time::Duration,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) next_backend: Arc<AtomicUsize>,
}

pub(crate) struct Backend {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) healthy: AtomicBool,
    pub(crate) request_count: AtomicUsize,
    pub(crate) failure_count: AtomicUsize,
}

pub(crate) struct Metrics {
    pub(crate) total_requests: AtomicUsize,
    pub(crate) successful_requests: AtomicUsize,
    pub(crate) failed_requests: AtomicUsize,
    pub(crate) retry_count: AtomicUsize,
}

impl Backend {
    pub(crate) fn new(config: &BackendConfig) -> Arc<Self> {
        Arc::new(Self {
            name: config.name.clone(),
            url: config.url.clone(),
            healthy: AtomicBool::new(true),
            request_count: AtomicUsize::new(0),
            failure_count: AtomicUsize::new(0),
        })
    }

    pub(crate) fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }

    pub(crate) fn set_healthy(&self, healthy: bool) {
        self.healthy.store(healthy, Ordering::Relaxed);
    }
}
