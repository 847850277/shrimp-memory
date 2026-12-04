use anyhow::{anyhow, Result};
use std::sync::Arc;

use async_trait::async_trait;
use salvo::{Depot, FlowCtrl, Handler, Request, Response};

use crate::{config::AppConfig, service::MemoryService, storage::TimelineReadStore};

#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub memory_service: Arc<MemoryService>,
    pub timeline_reader: Arc<dyn TimelineReadStore>,
}

#[derive(Clone)]
pub(crate) struct StateInjector {
    pub(crate) state: Arc<AppState>,
}

#[async_trait]
impl Handler for StateInjector {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        depot.inject(self.state.clone());
        ctrl.call_next(req, depot, res).await;
    }
}

pub(crate) fn app_state(depot: &Depot) -> Result<Arc<AppState>> {
    depot
        .obtain::<Arc<AppState>>()
        .map(Clone::clone)
        .map_err(|_| anyhow!("app state is missing from request context"))
}
