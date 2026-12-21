use crossbeam_channel::Sender;
use evm2::evm::DynDatabase;
use op_evm2::OpEvm;
use reth_evm::BlockExecutorFactory;
use reth_optimism_evm::{
    OpBlockExecutionCtx, OpBlockExecutorFactory, OpEvmEnv, OpRethEvmTypes, OpTxEnv,
};
use reth_optimism_primitives::{OpReceipt, OpTransactionSigned};

use crate::{BlockExecutionWitness, execution::WorldChainBlockExecutor};

/// Adds optional witness capture to the upstream OP executor.
#[derive(Debug, Clone)]
pub struct WorldChainBlockExecutorFactory {
    pub(crate) inner: OpBlockExecutorFactory,
    pub(crate) sender: Option<Sender<BlockExecutionWitness>>,
}

impl BlockExecutorFactory for WorldChainBlockExecutorFactory {
    type EvmFactory = ();
    type EvmTypes = OpRethEvmTypes;
    type Transaction = OpTransactionSigned;
    type Receipt = OpReceipt;
    type Evm<'a> = OpEvm<'a, OpTxEnv>;
    type EvmEnv = OpEvmEnv;
    type ExecutionCtx<'a> = OpBlockExecutionCtx;
    type Executor<'a> = WorldChainBlockExecutor<'a>;

    fn create_executor<'a>(
        &'a self,
        evm: Self::Evm<'a>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::Executor<'a>
    where
        Self: 'a,
    {
        WorldChainBlockExecutor {
            inner: self.inner.create_executor(evm, ctx),
            sender: self.sender.clone(),
        }
    }

    fn evm_factory(&self) -> &Self::EvmFactory {
        self.inner.evm_factory()
    }

    fn evm_with_env<'a, DB>(&self, db: DB, evm_env: Self::EvmEnv) -> Self::Evm<'a>
    where
        DB: DynDatabase + 'a,
    {
        self.inner.evm_with_env(db, evm_env)
    }
}
