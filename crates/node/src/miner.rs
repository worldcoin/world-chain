use std::{sync::Arc, time::Duration};

use alloy_consensus::Transaction;
use alloy_primitives::U64;
use jsonrpsee::core::{RpcResult, async_trait};
use reth_optimism_payload_builder::config::{OpDAConfig, OpGasLimitConfig};
use reth_optimism_rpc::miner::{MinerApiExtServer, OpMinerExtApi};
use reth_tasks::TaskExecutor;
use reth_transaction_pool::{PoolTransaction, TransactionPool};
use tokio::{
    sync::Mutex,
    time::{Instant, MissedTickBehavior, interval_at},
};
use tracing::info;

const GAS_LIMIT_RECHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Keep the miner API and the local pool in agreement when an operator lowers the block gas cap.
#[derive(Clone)]
pub(crate) struct WorldChainMinerApi<P> {
    inner: OpMinerExtApi,
    gas_limit: OpGasLimitConfig,
    local_pool: Option<P>,
    recheck_started: Arc<Mutex<bool>>,
    executor: TaskExecutor,
}

impl<P: TransactionPool + 'static> WorldChainMinerApi<P> {
    pub(crate) fn new(
        da_config: OpDAConfig,
        gas_limit: OpGasLimitConfig,
        local_pool: Option<P>,
        executor: TaskExecutor,
    ) -> Self {
        Self {
            inner: OpMinerExtApi::new(da_config, gas_limit.clone()),
            gas_limit,
            local_pool,
            recheck_started: Arc::default(),
            executor,
        }
    }

    fn remove_over_budget(pool: &P, gas_limit: u64) {
        let oversized = pool
            .all_transactions()
            .into_iter()
            .filter(|tx| tx.transaction.gas_limit() > gas_limit)
            .map(|tx| *tx.transaction.hash())
            .collect();
        let removed = pool.remove_transactions(oversized).len();
        if removed > 0 {
            info!(target: "txpool", removed, gas_limit, "Removed transactions over the local gas budget");
        }
    }

    fn start_recheck(&self, pool: P) {
        let gas_limit = self.gas_limit.clone();
        let gate = self.recheck_started.clone();
        // A validation started before the update can finish insertion after the initial sweep.
        self.executor
            .spawn_critical_task("recheck local pool gas limit", async move {
                let mut tick = interval_at(
                    Instant::now() + GAS_LIMIT_RECHECK_INTERVAL,
                    GAS_LIMIT_RECHECK_INTERVAL,
                );
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let _guard = gate.lock().await;
                    if let Some(gas_limit) = gas_limit.local_transaction_gas_limit() {
                        Self::remove_over_budget(&pool, gas_limit);
                    }
                }
            });
    }
}

#[async_trait]
impl<P: TransactionPool + 'static> MinerApiExtServer for WorldChainMinerApi<P> {
    async fn set_max_da_size(&self, max_tx_size: U64, max_block_size: U64) -> RpcResult<bool> {
        self.inner
            .set_max_da_size(max_tx_size, max_block_size)
            .await
    }

    async fn set_gas_limit(&self, gas_limit: U64) -> RpcResult<bool> {
        let Some(pool) = &self.local_pool else {
            return self.inner.set_gas_limit(gas_limit).await;
        };
        let mut recheck_started = self.recheck_started.lock().await;
        let previous = self.gas_limit.local_transaction_gas_limit();
        let updated = self.inner.set_gas_limit(gas_limit).await?;
        if updated
            && let Some(limit) = self.gas_limit.local_transaction_gas_limit()
            && previous.is_none_or(|previous| limit < previous)
        {
            Self::remove_over_budget(pool, limit);
            if !*recheck_started {
                *recheck_started = true;
                self.start_recheck(pool.clone());
            }
        }
        Ok(updated)
    }
}
